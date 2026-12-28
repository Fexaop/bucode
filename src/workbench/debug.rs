//! Workbench side of the debugger: launch configuration selection, DAP
//! session lifecycle, breakpoints, call stack/variables, debug toolbar and
//! Debug Console output.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use blenderui::prelude::*;
use serde_json::{Value, json};

use crate::model::debug::{
    BreakpointStore, WatchEntry, normalize_debug_path, parse_evaluate_result, strip_ansi,
};
use crate::model::document::Position;
use crate::model::launch::{
    LaunchConfig, LaunchInput, config_input_refs, infer_adapter_command, launch_arguments,
    load_launch_workspace, parse_configuration_value, resolve_launch_config,
    resolve_launch_value, substitute_launch_vars, substitute_launch_vars_with_inputs,
};
use crate::model::task::{TaskDefinition, TaskPlan, resolve_task_plan_tree};
use crate::services::dap::{DapCallback, DapClient, DapEvent, DapReverseRequest, DapSpec};
use crate::services::exthost::{ExtDebugSession, ExtHostMessage};

use super::{
    FocusArea, InputPurpose, Overlay, PaletteMode, PalettePayload, PanelTab, SidebarView,
    Workbench,
};

const MAX_DEBUG_OUTPUT: usize = 2000;
pub const VARIABLE_PAGE_SIZE: usize = 100;
const COMPOUND_GENERATION_BIT: u64 = 1 << 63;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugStatus {
    Idle,
    Starting,
    Running,
    Paused,
    Terminated,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DapThread {
    pub id: i64,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DapStackFrame {
    pub id: i64,
    pub name: String,
    pub source: Option<PathBuf>,
    /// 0-based line.
    pub line: usize,
    pub column: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DapScope {
    pub name: String,
    pub variables_reference: i64,
    pub expensive: bool,
    pub indexed_variables: Option<usize>,
    pub named_variables: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DapVariable {
    pub name: String,
    pub value: String,
    pub kind: Option<String>,
    pub variables_reference: i64,
    pub indexed_variables: Option<usize>,
    pub named_variables: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VariableFilter {
    Named,
    Indexed,
}

#[derive(Clone, Debug, Default)]
pub struct VariablePaging {
    pub indexed_total: Option<usize>,
    pub named_total: Option<usize>,
    pub indexed_loaded: usize,
    pub named_loaded: usize,
    pub loading: bool,
}

fn parse_dap_variables(body: &Value) -> Vec<DapVariable> {
    let mut vars = Vec::new();
    if let Some(items) = body.get("variables").and_then(Value::as_array) {
        for var in items {
            let name = var
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let value = var
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let kind = var
                .get("type")
                .and_then(Value::as_str)
                .map(str::to_string);
            let variables_reference = var
                .get("variablesReference")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let indexed_variables = var
                .get("indexedVariables")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let named_variables = var
                .get("namedVariables")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            vars.push(DapVariable {
                name,
                value,
                kind,
                variables_reference,
                indexed_variables,
                named_variables,
            });
        }
    }
    vars
}

fn parse_dap_stack_frames(body: &Value) -> Vec<DapStackFrame> {
    let mut frames = Vec::new();
    if let Some(items) = body.get("stackFrames").and_then(Value::as_array) {
        for frame in items {
            let id = frame.get("id").and_then(Value::as_i64).unwrap_or(0);
            let name = frame
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("frame")
                .to_string();
            let source_path = frame
                .get("source")
                .and_then(|s| s.get("path"))
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty())
                .map(PathBuf::from);
            let line = frame
                .get("line")
                .and_then(Value::as_i64)
                .unwrap_or(1)
                .max(1) as usize
                - 1;
            let column = frame
                .get("column")
                .and_then(Value::as_i64)
                .unwrap_or(1)
                .max(1) as usize
                - 1;
            frames.push(DapStackFrame {
                id,
                name,
                source: source_path,
                line,
                column,
            });
        }
    }
    frames
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsoleCompletionItem {
    pub label: String,
    pub text: String,
    pub kind: String,
    pub detail: String,
    /// 0-based character offset into the text sent with the completions
    /// request, when supplied by the adapter.
    pub start: Option<usize>,
    pub length: usize,
    pub selection_start: Option<usize>,
    pub selection_length: usize,
}

#[derive(Clone, Debug, Default)]
pub struct ConsoleCompletionState {
    pub items: Vec<ConsoleCompletionItem>,
    /// Indices into `items` after local filtering by `query`.
    pub filtered: Vec<usize>,
    pub selected: usize,
    /// Portion typed after the completion request was issued.
    pub query: String,
    pub request_text: String,
}

fn parse_console_completions(body: &Value) -> Vec<ConsoleCompletionItem> {
    let mut items = Vec::new();
    if let Some(targets) = body.get("targets").and_then(Value::as_array) {
        for target in targets {
            let Some(label) = target.get("label").and_then(Value::as_str) else {
                continue;
            };
            let text = target
                .get("text")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .unwrap_or(label)
                .to_string();
            let kind = target
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let detail = target
                .get("detail")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let start = target
                .get("start")
                .and_then(Value::as_u64)
                .map(|value| value as usize);
            let length = target
                .get("length")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let selection_start = target
                .get("selectionStart")
                .and_then(Value::as_u64)
                .map(|value| value as usize);
            let selection_length = target
                .get("selectionLength")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            items.push(ConsoleCompletionItem {
                label: label.to_string(),
                text,
                kind,
                detail,
                start,
                length,
                selection_start,
                selection_length,
            });
        }
    }
    items
}

#[derive(Clone, Debug)]
enum BpLogPart {
    Literal(String),
    Expr(String),
}

#[derive(Clone, Debug)]
struct PendingBreakpointCheck {
    frame_id: i64,
    thread_id: i64,
    condition: Option<String>,
    hit_condition: Option<String>,
    log_message: Option<String>,
    log_parts: Vec<BpLogPart>,
    log_index: usize,
    log_output: String,
    hits: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DapPending {
    Ignore,
    Initialize,
    Launch,
    ConfigurationDone,
    StackTrace,
    Scopes,
    Variables(i64),
    VariablesPage(i64, usize, VariableFilter),
    Threads,
    Evaluate,
    EvaluateConsole,
    Completions(u64),
    EvaluateWatch(usize),
    EvaluateBpCondition,
    EvaluateBpLog,
    SetVariable,
    SetFunctionBreakpoints,
    SetDataBreakpoints,
    DataBreakpointInfo,
    Continue,
    Next,
    StepIn,
    StepOut,
    Pause,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FunctionBreakpoint {
    pub name: String,
    pub condition: Option<String>,
    pub hit_condition: Option<String>,
    pub enabled: bool,
    pub verified: bool,
    pub dap_id: Option<i64>,
    pub message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataBreakpoint {
    pub data_id: String,
    pub description: String,
    pub access_type: Option<String>,
    pub enabled: bool,
    pub verified: bool,
    pub dap_id: Option<i64>,
    pub message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExceptionFilter {
    pub id: String,
    pub label: String,
    pub default: bool,
    pub selected: bool,
    pub supports_condition: bool,
    pub condition_description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskNodeState {
    Pending,
    Running(String),
    Done,
}

#[derive(Clone, Debug)]
pub enum TaskPlanState {
    Task {
        task: TaskDefinition,
        state: TaskNodeState,
    },
    Sequence {
        children: Vec<TaskPlanState>,
        next: usize,
    },
    Parallel {
        children: Vec<TaskPlanState>,
    },
}

impl TaskPlanState {
    fn from_plan(plan: TaskPlan) -> Self {
        match plan {
            TaskPlan::Task(task) => TaskPlanState::Task {
                task,
                state: TaskNodeState::Pending,
            },
            TaskPlan::Sequence(children) => TaskPlanState::Sequence {
                children: children.into_iter().map(Self::from_plan).collect(),
                next: 0,
            },
            TaskPlan::Parallel(children) => TaskPlanState::Parallel {
                children: children.into_iter().map(Self::from_plan).collect(),
            },
        }
    }

    fn is_done(&self) -> bool {
        match self {
            TaskPlanState::Task { state, .. } => *state == TaskNodeState::Done,
            TaskPlanState::Sequence { children, next } => *next >= children.len(),
            TaskPlanState::Parallel { children } => children.iter().all(Self::is_done),
        }
    }

    fn advance(&mut self, next_id: &mut i64, ready: &mut Vec<(String, TaskDefinition)>) {
        match self {
            TaskPlanState::Task { task, state } => {
                if *state == TaskNodeState::Pending {
                    *next_id += 1;
                    let execution_id = format!("prelaunch-local-{}", *next_id);
                    *state = TaskNodeState::Running(execution_id.clone());
                    ready.push((execution_id, task.clone()));
                }
            }
            TaskPlanState::Sequence { children, next } => {
                while *next < children.len() {
                    children[*next].advance(next_id, ready);
                    if children[*next].is_done() {
                        *next += 1;
                    } else {
                        break;
                    }
                }
            }
            TaskPlanState::Parallel { children } => {
                for child in children {
                    child.advance(next_id, ready);
                }
            }
        }
    }

    fn mark_exit(&mut self, execution_id: &str) -> Option<String> {
        match self {
            TaskPlanState::Task { task, state } => {
                if matches!(state, TaskNodeState::Running(id) if id == execution_id) {
                    *state = TaskNodeState::Done;
                    Some(task.label.clone())
                } else {
                    None
                }
            }
            TaskPlanState::Sequence { children, .. }
            | TaskPlanState::Parallel { children } => {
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
            TaskPlanState::Task { state, .. } => {
                if let TaskNodeState::Running(id) = state {
                    out.push(id.clone());
                }
            }
            TaskPlanState::Sequence { children, .. }
            | TaskPlanState::Parallel { children } => {
                for child in children {
                    child.collect_running_ids(out);
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct PendingPreLaunch {
    pub config: LaunchConfig,
    pub resolved_inputs: BTreeMap<String, String>,
    pub no_debug: bool,
    pub task_name: String,
    pub waiting_exit: bool,
    /// Local task plan with `dependsOrder` sequencing/parallel semantics.
    pub plan: Option<TaskPlanState>,
    /// Execution id for an extension-provider prelaunch task.
    pub provider_execution_id: Option<String>,
    /// The local task currently running (or the root/provider task name).
    pub active_task_name: String,
}

#[derive(Clone, Debug)]
pub struct PendingReverseResponse {
    pub client: DapClient,
    pub request_seq: i64,
    pub command: String,
}

#[derive(Clone, Debug)]
pub struct PendingLaunch {
    pub config: LaunchConfig,
    pub no_debug: bool,
    pub queue: Vec<LaunchInput>,
    pub resolved: BTreeMap<String, String>,
    /// When set, this launch came from a reverse DAP `startDebugging` request
    /// and the adapter response is sent after inputs resolve and child
    /// sessions start (or fail/cancel).
    pub reverse: Option<PendingReverseResponse>,
    /// Extension `vscode.debug.startDebugging` already ran the debug
    /// configuration provider hooks in the extension host, so the workbench
    /// must not invoke them again.
    pub skip_provider_hooks: bool,
}

#[derive(Clone, Debug)]
pub enum ProviderResolveStage {
    Raw {
        config: LaunchConfig,
        no_debug: bool,
    },
    Substituted {
        resolved_inputs: BTreeMap<String, String>,
        no_debug: bool,
    },
}

#[derive(Clone, Debug)]
pub struct PendingProviderResolve {
    pub request_id: i64,
    pub stage: ProviderResolveStage,
}

#[derive(Clone, Debug)]
pub struct PendingDescriptorLaunch {
    pub request_id: i64,
    pub config: LaunchConfig,
    pub no_debug: bool,
    pub display_name: Option<String>,
    pub is_primary: bool,
    pub remaining: Vec<LaunchConfig>,
    pub stop_all: bool,
    /// Extension `startDebugging` request id whose acknowledgement is deferred
    /// until the descriptor resolves and the primary session starts.
    pub ext_start_request: Option<i64>,
}

enum ReverseStartResult {
    Started,
    Pending,
}

pub struct CompoundChild {
    pub name: String,
    pub kind: String,
    pub status: DebugStatus,
    pub config: LaunchConfig,
    pub no_debug: bool,
    pub threads: Vec<DapThread>,
    pub stack: Vec<DapStackFrame>,
    pub selected_frame: Option<i64>,
    pub scopes: Vec<DapScope>,
    pub variables: HashMap<i64, Vec<DapVariable>>,
    pub stop_reason: Option<String>,
    pub active_thread: Option<i64>,
    pub expanded_vars: HashSet<i64>,
    pub variable_paging: HashMap<i64, VariablePaging>,
    client: DapClient,
    generation: u64,
    pending: HashMap<i64, DapPending>,
    pending_set_variables: HashMap<i64, (i64, String)>,
    pending_data_breakpoint_requests: HashMap<i64, String>,
    initialized_sent: bool,
    launch_sent: bool,
    config_done_sent: bool,
    supports_config_done: bool,
}

impl CompoundChild {
    fn clear_frames(&mut self) {
        self.stack.clear();
        self.selected_frame = None;
        self.scopes.clear();
        self.variables.clear();
        self.expanded_vars.clear();
        self.variable_paging.clear();
    }

    fn child_counts(&self, reference: i64) -> (Option<usize>, Option<usize>) {
        if let Some(scope) = self
            .scopes
            .iter()
            .find(|scope| scope.variables_reference == reference)
        {
            return (scope.indexed_variables, scope.named_variables);
        }
        for vars in self.variables.values() {
            if let Some(var) = vars.iter().find(|var| var.variables_reference == reference) {
                return (var.indexed_variables, var.named_variables);
            }
        }
        (None, None)
    }

    pub fn has_more_variables(&self, reference: i64) -> Option<(usize, usize)> {
        let paging = self.variable_paging.get(&reference)?;
        let named_total = paging.named_total.unwrap_or(0);
        let indexed_total = paging.indexed_total.unwrap_or(0);
        let total = named_total + indexed_total;
        let loaded = self.variables.get(&reference).map(Vec::len).unwrap_or(0);
        (loaded < total && (named_total > 0 || indexed_total > 0)).then_some((loaded, total))
    }
}

pub struct DebugState {
    pub configs: Vec<LaunchConfig>,
    pub inputs: Vec<LaunchInput>,
    pub active_config: Option<LaunchConfig>,
    pub pending_launch: Option<PendingLaunch>,
    pub pending_launch_command: Option<(i64, String)>,
    pub pending_prelaunch: Option<PendingPreLaunch>,
    pub pending_prelaunch_task_request: Option<(i64, String)>,
    pub pending_provider: Option<PendingProviderResolve>,
    pub pending_descriptor: Option<PendingDescriptorLaunch>,
    pub compound_children: Vec<CompoundChild>,
    pub compound_stop_all: bool,
    /// Selected compound child for Variables/Call Stack/toolbar actions;
    /// `None` selects the primary session.
    pub selected_session: Option<usize>,
    next_child_generation: u64,
    pub config_error: Option<String>,
    pub selected: usize,
    pub status: DebugStatus,
    pub session_name: Option<String>,
    pub session_type: Option<String>,
    pub no_debug: bool,
    pub stop_reason: Option<String>,
    pub active_thread: Option<i64>,
    pub threads: Vec<DapThread>,
    pub stack: Vec<DapStackFrame>,
    pub selected_frame: Option<i64>,
    pub scopes: Vec<DapScope>,
    pub variables: HashMap<i64, Vec<DapVariable>>,
    /// Variable references currently expanded in the sidebar tree.
    pub expanded_vars: HashSet<i64>,
    /// Indexed-variable paging state keyed by variablesReference.
    pub variable_paging: HashMap<i64, VariablePaging>,
    /// Prompt target for a pending "Set Value" input.
    pub(crate) set_variable_target: Option<(i64, String)>,
    /// Watch index for a pending "Edit Watch" input.
    pub(crate) edit_watch_target: Option<usize>,
    pending_set_variables: HashMap<i64, (i64, String)>,
    pub output: Vec<String>,
    /// True when the last debug output line was extended by `DebugConsole.append`
    /// and has not yet been terminated by a newline.
    console_partial: bool,
    /// Breakpoints with enabled/verified state, kept across sessions.
    pub breakpoints: BreakpointStore,
    pub function_breakpoints: Vec<FunctionBreakpoint>,
    pub data_breakpoints: Vec<DataBreakpoint>,
    pub exception_filters: Vec<ExceptionFilter>,
    pub supports_function_breakpoints: bool,
    pub supports_data_breakpoints: bool,
    pending_function_breakpoints: HashMap<i64, Vec<usize>>,
    pending_data_breakpoints: HashMap<i64, Vec<usize>>,
    pending_data_breakpoint_requests: HashMap<i64, String>,
    pub(crate) function_condition_target: Option<usize>,
    /// Watch expressions and their last evaluated values.
    pub watch: Vec<WatchEntry>,
    /// Debug Console REPL input buffer.
    pub console_input: String,
    /// Submitted Debug Console expressions, oldest first; kept across sessions.
    pub console_history: Vec<String>,
    /// Index into `console_history` while browsing with Up/Down.
    pub console_history_index: Option<usize>,
    console_draft: String,
    /// Active Debug Console completion popup.
    pub console_completions: Option<ConsoleCompletionState>,
    pub supports_completions_request: bool,
    pub console_completion_triggers: Vec<String>,
    console_completion_token: u64,
    pub show_watch: bool,
    /// Last active-session snapshot sent to the extension host (sync cache).
    pub exthost_session_sent: Option<Value>,
    /// Last breakpoint snapshot sent to the extension host (sync cache).
    pub exthost_breakpoints_sent: Option<Value>,
    client: Option<DapClient>,
    generation: u64,
    pending: HashMap<i64, DapPending>,
    pending_breakpoints: HashMap<i64, PathBuf>,
    pending_bp_check: Option<PendingBreakpointCheck>,
    stop_hit_ids: Vec<i64>,
    initialized_sent: bool,
    launch_sent: bool,
    config_done_sent: bool,
    pub supports_config_done: bool,
}

impl Default for DebugState {
    fn default() -> Self {
        Self {
            configs: Vec::new(),
            inputs: Vec::new(),
            active_config: None,
            pending_launch: None,
            pending_launch_command: None,
            pending_prelaunch: None,
            pending_prelaunch_task_request: None,
            pending_provider: None,
            pending_descriptor: None,
            compound_children: Vec::new(),
            compound_stop_all: false,
            selected_session: None,
            next_child_generation: 1,
            config_error: None,
            selected: 0,
            status: DebugStatus::Idle,
            session_name: None,
            session_type: None,
            no_debug: false,
            stop_reason: None,
            active_thread: None,
            threads: Vec::new(),
            stack: Vec::new(),
            selected_frame: None,
            scopes: Vec::new(),
            variables: HashMap::new(),
            expanded_vars: HashSet::new(),
            variable_paging: HashMap::new(),
            set_variable_target: None,
            edit_watch_target: None,
            pending_set_variables: HashMap::new(),
            output: Vec::new(),
            console_partial: false,
            breakpoints: BreakpointStore::default(),
            function_breakpoints: Vec::new(),
            data_breakpoints: Vec::new(),
            exception_filters: Vec::new(),
            supports_function_breakpoints: false,
            supports_data_breakpoints: false,
            pending_function_breakpoints: HashMap::new(),
            pending_data_breakpoints: HashMap::new(),
            pending_data_breakpoint_requests: HashMap::new(),
            function_condition_target: None,
            watch: Vec::new(),
            console_input: String::new(),
            console_history: Vec::new(),
            console_history_index: None,
            console_draft: String::new(),
            console_completions: None,
            supports_completions_request: false,
            console_completion_triggers: vec![".".to_string()],
            console_completion_token: 0,
            show_watch: true,
            client: None,
            generation: 0,
            pending: HashMap::new(),
            pending_breakpoints: HashMap::new(),
            pending_bp_check: None,
            stop_hit_ids: Vec::new(),
            initialized_sent: false,
            launch_sent: false,
            config_done_sent: false,
            supports_config_done: false,
            exthost_session_sent: None,
            exthost_breakpoints_sent: None,
        }
    }
}

impl DebugState {
    pub(crate) fn shutdown(&mut self) {
        if let Some(client) = self.client.take() {
            client.shutdown();
        }
        self.shutdown_compound_children();
    }

    pub(crate) fn shutdown_compound_children(&mut self) {
        for child in self.compound_children.drain(..) {
            child.client.shutdown();
        }
        self.compound_stop_all = false;
    }

    pub(crate) fn child_active(&self, index: usize) -> bool {
        self.compound_children.get(index).is_some_and(|child| {
            matches!(
                child.status,
                DebugStatus::Starting | DebugStatus::Running | DebugStatus::Paused
            )
        })
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.status,
            DebugStatus::Starting | DebugStatus::Running | DebugStatus::Paused
        ) || self.compound_children.iter().any(|child| {
            matches!(
                child.status,
                DebugStatus::Starting | DebugStatus::Running | DebugStatus::Paused
            )
        })
    }

    /// Monotonic counter for the current/last debug session; stable while a
    /// session is active and used as the extension-host session id.
    pub(crate) fn session_generation(&self) -> u64 {
        self.generation
    }

    /// True once the adapter was configured and accepts live breakpoint
    /// updates (`setBreakpoints`).
    pub(crate) fn breakpoints_ready(&self) -> bool {
        self.config_done_sent
    }

    pub fn is_paused(&self) -> bool {
        self.status == DebugStatus::Paused
    }

    pub fn is_stopped(&self) -> bool {
        self.status == DebugStatus::Paused
    }

    pub fn selected_child(&self) -> Option<&CompoundChild> {
        self.selected_session
            .and_then(|index| self.compound_children.get(index))
    }

    pub fn selected_child_mut(&mut self) -> Option<&mut CompoundChild> {
        let index = self.selected_session?;
        self.compound_children.get_mut(index)
    }

    pub fn selected_is_paused(&self) -> bool {
        self.selected_child()
            .map(|child| child.status == DebugStatus::Paused)
            .unwrap_or_else(|| self.is_paused())
    }

    pub fn selected_variables(&self, reference: i64) -> Option<&Vec<DapVariable>> {
        if let Some(child) = self.selected_child() {
            child.variables.get(&reference)
        } else {
            self.variables.get(&reference)
        }
    }

    pub fn selected_is_expanded(&self, reference: i64) -> bool {
        if let Some(child) = self.selected_child() {
            child.expanded_vars.contains(&reference)
        } else {
            self.expanded_vars.contains(&reference)
        }
    }

    pub fn selected_has_more_variables(&self, reference: i64) -> Option<(usize, usize)> {
        if let Some(child) = self.selected_child() {
            child.has_more_variables(reference)
        } else {
            self.has_more_variables(reference)
        }
    }

    pub fn selected_paging_loading(&self, reference: i64) -> bool {
        if let Some(child) = self.selected_child() {
            child
                .variable_paging
                .get(&reference)
                .is_some_and(|paging| paging.loading)
        } else {
            self.variable_paging
                .get(&reference)
                .is_some_and(|paging| paging.loading)
        }
    }

    pub fn is_running(&self) -> bool {
        self.status == DebugStatus::Running
    }

    pub fn has_console(&self) -> bool {
        self.is_active() || self.session_name.is_some() || !self.output.is_empty()
    }

    pub fn config(&self) -> Option<&LaunchConfig> {
        self.configs.get(self.selected)
    }

    pub fn has_breakpoint(&self, path: &Path, line: usize) -> bool {
        self.breakpoints.state_for(path, line).is_some()
    }

    pub fn breakpoint_count(&self) -> usize {
        self.breakpoints.len()
    }

    pub fn current_frame(&self) -> Option<&DapStackFrame> {
        let id = self.selected_frame?;
        self.stack.iter().find(|f| f.id == id).or_else(|| self.stack.first())
    }

    pub fn paused_location(&self) -> Option<(PathBuf, usize)> {
        if self.status != DebugStatus::Paused {
            return None;
        }
        let frame = self.current_frame()?;
        Some((frame.source.clone()?, frame.line))
    }

    pub fn status_text(&self) -> String {
        match self.status {
            DebugStatus::Idle => "Debug".to_string(),
            DebugStatus::Starting => "Debug: Starting".to_string(),
            DebugStatus::Running => "Debug: Running".to_string(),
            DebugStatus::Paused => match self.stop_reason.as_deref() {
                Some(reason) if !reason.is_empty() => format!("Debug: Paused on {reason}"),
                _ => "Debug: Paused".to_string(),
            },
            DebugStatus::Terminated => "Debug: Ended".to_string(),
        }
    }

    pub fn execution_location(&self, path: &Path) -> Option<usize> {
        if self.status != DebugStatus::Paused {
            return None;
        }
        let frame = self.current_frame()?;
        let src = frame.source.as_ref()?;
        if src == path || normalize_debug_path(src) == normalize_debug_path(path) {
            Some(frame.line)
        } else {
            None
        }
    }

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

    /// Child-count metadata for a variables reference from its parent scope or
    /// variable object.
    pub fn child_counts(&self, reference: i64) -> (Option<usize>, Option<usize>) {
        if let Some(watch) = self
            .watch
            .iter()
            .find(|entry| entry.variables_reference == reference)
        {
            return (watch.indexed_variables, watch.named_variables);
        }
        if let Some(scope) = self
            .scopes
            .iter()
            .find(|scope| scope.variables_reference == reference)
        {
            return (scope.indexed_variables, scope.named_variables);
        }
        for vars in self.variables.values() {
            if let Some(var) = vars.iter().find(|var| var.variables_reference == reference) {
                return (var.indexed_variables, var.named_variables);
            }
        }
        (None, None)
    }

    /// Returns `(loaded, total)` when a named/indexed variable container has
    /// more pages to fetch.
    pub fn has_more_variables(&self, reference: i64) -> Option<(usize, usize)> {
        let paging = self.variable_paging.get(&reference)?;
        let named_total = paging.named_total.unwrap_or(0);
        let indexed_total = paging.indexed_total.unwrap_or(0);
        let total = named_total + indexed_total;
        let loaded = self.variables.get(&reference).map(Vec::len).unwrap_or(0);
        (loaded < total && (named_total > 0 || indexed_total > 0)).then_some((loaded, total))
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

    fn push_output(&mut self, text: &str) {
        let clean = strip_ansi(text).replace('\r', "");
        for line in clean.split('\n') {
            if line.is_empty() && clean.ends_with('\n') {
                continue;
            }
            self.output.push(line.to_string());
        }
        if self.output.len() > MAX_DEBUG_OUTPUT {
            let drop = self.output.len() - MAX_DEBUG_OUTPUT;
            self.output.drain(..drop);
        }
        self.console_partial = false;
    }

    /// Append text from `vscode.debug.activeDebugConsole`: `appendLine` ends
    /// the current line (or extends an open `append` line), while `append`
    /// starts/continues the current partial line.
    pub(crate) fn push_console_append(&mut self, text: &str, newline: bool) {
        let clean = strip_ansi(text).replace('\r', "");
        if newline {
            if self.console_partial {
                if let Some(last) = self.output.last_mut() {
                    last.push_str(&clean);
                } else {
                    self.output.push(clean);
                }
                self.console_partial = false;
            } else {
                self.push_output(&format!("{clean}\n"));
            }
            return;
        }
        if clean.is_empty() {
            return;
        }
        if self.console_partial {
            if let Some(last) = self.output.last_mut() {
                last.push_str(&clean);
            } else {
                self.output.push(clean);
                self.console_partial = true;
            }
        } else {
            self.output.push(clean);
            self.console_partial = true;
        }
        if self.output.len() > MAX_DEBUG_OUTPUT {
            let drop = self.output.len() - MAX_DEBUG_OUTPUT;
            self.output.drain(..drop);
        }
    }

    fn clear_frames(&mut self) {
        self.stack.clear();
        self.selected_frame = None;
        self.scopes.clear();
        self.variables.clear();
        self.expanded_vars.clear();
        self.variable_paging.clear();
        self.set_variable_target = None;
        self.edit_watch_target = None;
        self.console_completions = None;
        self.console_completion_token = self.console_completion_token.wrapping_add(1);
        self.reset_watch_results();
    }

    fn clear_session(&mut self) {
        self.shutdown_compound_children();
        self.active_config = None;
        if let Some(pending) = self.pending_launch.take() {
            if let Some(reverse) = pending.reverse {
                reverse.client.respond(
                    reverse.request_seq,
                    &reverse.command,
                    false,
                    None,
                    Some("debug session ended"),
                );
            }
        }
        self.pending_launch_command = None;
        self.pending_prelaunch = None;
        self.pending_prelaunch_task_request = None;
        self.pending_provider = None;
        self.pending_descriptor = None;
        self.selected_session = None;
        self.stack.clear();
        self.selected_frame = None;
        self.scopes.clear();
        self.variables.clear();
        self.variable_paging.clear();
        self.threads.clear();
        self.pending.clear();
        self.pending_breakpoints.clear();
        self.pending_set_variables.clear();
        self.pending_function_breakpoints.clear();
        self.pending_data_breakpoints.clear();
        self.pending_data_breakpoint_requests.clear();
        self.function_condition_target = None;
        self.supports_function_breakpoints = false;
        self.supports_data_breakpoints = false;
        self.expanded_vars.clear();
        self.set_variable_target = None;
        self.edit_watch_target = None;
        self.pending_bp_check = None;
        self.stop_hit_ids.clear();
        self.active_thread = None;
        self.stop_reason = None;
        self.console_partial = false;
        self.console_input.clear();
        self.console_history_index = None;
        self.console_draft.clear();
        self.console_completions = None;
        self.console_completion_token = self.console_completion_token.wrapping_add(1);
        self.supports_completions_request = false;
        self.console_completion_triggers = vec![".".to_string()];
        self.initialized_sent = false;
        self.launch_sent = false;
        self.config_done_sent = false;
        self.supports_config_done = false;
        self.reset_watch_results();
    }
}

impl Workbench {
    pub(crate) fn refresh_launch_configs(&mut self) {
        let Some(root) = self.workspace.root.clone() else {
            self.debug.configs.clear();
            self.debug.inputs.clear();
            self.debug.config_error = None;
            if self.debug.selected >= self.debug.configs.len() {
                self.debug.selected = 0;
            }
            return;
        };
        let previous = self.debug.config().map(|c| c.name.clone());
        let (workspace, error) = load_launch_workspace(&root);
        self.debug.configs = workspace.configurations;
        self.debug.inputs = workspace.inputs;
        self.debug.config_error = error;
        if let Some(name) = previous {
            if let Some(idx) = self.debug.configs.iter().position(|c| c.name == name) {
                self.debug.selected = idx;
                return;
            }
        }
        if self.debug.selected >= self.debug.configs.len() {
            self.debug.selected = self.debug.configs.len().saturating_sub(1);
        }
    }

    pub fn reload_debug_configs(&mut self) {
        self.refresh_launch_configs();
    }

    pub fn debug_toggle_breakpoint_at_cursor(&mut self, cx: &mut Context<Self>) {
        let Some(idx) = self.active else {
            return;
        };
        let line = self.docs[idx].doc.cursor().line;
        self.debug_toggle_breakpoint_for_line(idx, line, cx);
    }

    pub fn debug_add_inline_breakpoint_at_cursor(&mut self, cx: &mut Context<Self>) {
        let Some(idx) = self.active else {
            return;
        };
        let position = self.docs[idx].doc.cursor();
        let Some(path) = self.docs[idx]
            .doc
            .path
            .clone()
            .map(|path| path.canonicalize().unwrap_or(path))
        else {
            self.status_message = Some("Cannot set an inline breakpoint in an untitled buffer".into());
            cx.notify();
            return;
        };
        self.debug_toggle_inline_breakpoint_at(&path, position.line, position.col, cx);
    }

    pub(crate) fn debug_toggle_inline_breakpoint_at(
        &mut self,
        path: &Path,
        line: usize,
        column: usize,
        cx: &mut Context<Self>,
    ) {
        let path = normalize_debug_path(path);
        let added = self.debug.breakpoints.toggle_inline(&path, line, column);
        self.status_message = Some(if added {
            format!("Inline breakpoint added at line {}:{}", line + 1, column + 1)
        } else {
            format!("Inline breakpoint removed at line {}:{}", line + 1, column + 1)
        });
        if self.debug.is_active() && self.debug.client.is_some() {
            self.debug_send_breakpoints_for(&path);
        }
        self.schedule_session_save();
        cx.notify();
    }

    pub(crate) fn debug_toggle_breakpoint_for_line(
        &mut self,
        doc_idx: usize,
        line: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(open) = self.docs.get(doc_idx) else {
            return;
        };
        let Some(path) = open.doc.path.clone().map(|p| p.canonicalize().unwrap_or(p)) else {
            self.status_message = Some("Cannot set a breakpoint in an untitled buffer".into());
            cx.notify();
            return;
        };
        self.debug_toggle_breakpoint_at(&path, line, cx);
    }

    pub(crate) fn debug_toggle_breakpoint_at(
        &mut self,
        path: &Path,
        line: usize,
        _cx: &mut Context<Self>,
    ) {
        let path = normalize_debug_path(path);
        let added = self.debug.breakpoints.toggle(&path, line);
        self.status_message = Some(if added {
            format!("Breakpoint added at line {}", line + 1)
        } else {
            format!("Breakpoint removed at line {}", line + 1)
        });
        if self.debug.is_active() && self.debug.client.is_some() {
            self.debug_send_breakpoints_for(&path);
        }
        self.schedule_session_save();
    }

    pub(crate) fn debug_toggle_breakpoint_enabled_at(
        &mut self,
        path: &Path,
        line: usize,
        column: Option<usize>,
        _cx: &mut Context<Self>,
    ) {
        let path = normalize_debug_path(path);
        let Some(current) = self.debug.breakpoints.state_for_at(&path, line, column) else {
            return;
        };
        if self
            .debug
            .breakpoints
            .set_enabled_at(&path, line, column, !current)
        {
            let location = match column {
                Some(column) => format!("line {}:{}", line + 1, column + 1),
                None => format!("line {}", line + 1),
            };
            self.status_message = Some(if current {
                format!("Breakpoint disabled at {location}")
            } else {
                format!("Breakpoint enabled at {location}")
            });
            if self.debug.is_active() && self.debug.client.is_some() {
                self.debug_send_breakpoints_for(&path);
            }
            self.schedule_session_save();
        }
    }

    fn debug_breakpoint_request_args(&self, path: &Path) -> Value {
        let path = normalize_debug_path(path);
        let entries: Vec<crate::model::debug::Breakpoint> =
            self.debug.breakpoints.enabled_breakpoints(&path);
        let lines: Vec<usize> = entries.iter().map(|bp| bp.line).collect();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let bp: Vec<Value> = entries
            .iter()
            .map(|entry| {
                let mut obj = json!({ "line": (entry.line as i64) + 1 });
                if let Some(column) = entry.column {
                    obj["column"] = json!((column as i64) + 1);
                }
                if let Some(condition) = entry
                    .condition
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    obj["condition"] = json!(condition);
                }
                if let Some(hit_condition) = entry
                    .hit_condition
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    obj["hitCondition"] = json!(hit_condition);
                }
                if let Some(log_message) = entry
                    .log_message
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    obj["logMessage"] = json!(log_message);
                }
                obj
            })
            .collect();
        json!({
            "source": {
                "name": name,
                "path": path.to_string_lossy(),
            },
            "breakpoints": bp,
            "lines": lines.iter().map(|l| (*l as i64) + 1).collect::<Vec<_>>(),
            "sourceModified": false,
        })
    }

    pub(crate) fn debug_send_breakpoints_for(&mut self, path: &Path) {
        let path = normalize_debug_path(path);
        let args = self.debug_breakpoint_request_args(&path);
        if let Some(client) = self.debug.client.clone() {
            let seq = client.request("setBreakpoints", args.clone());
            self.debug.pending.insert(seq, DapPending::Ignore);
            self.debug.pending_breakpoints.insert(seq, path);
        }
        for index in 0..self.debug.compound_children.len() {
            if !self.debug.child_active(index) {
                continue;
            }
            let client = self.debug.compound_children[index].client.clone();
            let seq = client.request("setBreakpoints", args.clone());
            self.debug.compound_children[index]
                .pending
                .insert(seq, DapPending::Ignore);
        }
    }

    fn debug_send_all_breakpoints(&mut self) {
        for path in self.debug.breakpoints.paths() {
            self.debug_send_breakpoints_for(&path);
        }
    }

    fn debug_apply_breakpoint_response(&mut self, path: &Path, body: &Value) {
        let enabled = self.debug.breakpoints.enabled_breakpoints(path);
        let mut updates: Vec<(usize, Option<usize>, bool)> = Vec::new();
        let mut ids: Vec<(usize, Option<usize>, i64)> = Vec::new();
        if let Some(items) = body.get("breakpoints").and_then(Value::as_array) {
            for (i, item) in items.iter().enumerate() {
                let requested = enabled.get(i);
                let line = requested.map(|bp| bp.line).or_else(|| {
                    item.get("line")
                        .and_then(Value::as_u64)
                        .map(|line| line.saturating_sub(1) as usize)
                });
                let Some(line) = line else {
                    continue;
                };
                let column = match requested {
                    Some(bp) => bp.column,
                    None => item
                        .get("column")
                        .and_then(Value::as_u64)
                        .map(|column| column.saturating_sub(1) as usize),
                };
                let verified = item
                    .get("verified")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                updates.push((line, column, verified));
                if let Some(id) = item.get("id").and_then(Value::as_i64) {
                    ids.push((line, column, id));
                }
            }
        }
        self.debug
            .breakpoints
            .apply_verified_entries(path, &updates);
        for (line, column, id) in ids {
            self.debug
                .breakpoints
                .set_dap_id_at(path, line, column, id);
        }
    }

    fn debug_send_launch(&mut self, config: &LaunchConfig) {
        let Some(client) = self.debug.client.clone() else {
            return;
        };
        let active_file = self.active_doc().and_then(|o| o.doc.path.clone());
        let args = launch_arguments(
            config,
            self.workspace.root.as_deref(),
            active_file_deref(&active_file),
            self.debug.no_debug,
        );
        let command = if config.request == "attach" {
            "attach"
        } else {
            "launch"
        };
        let seq = client.request(command, args);
        self.debug.pending.insert(seq, DapPending::Launch);
        self.debug.launch_sent = true;
    }

    fn debug_configure_session(&mut self, config: &LaunchConfig) {
        if self.debug.config_done_sent {
            return;
        }
        self.debug.config_done_sent = true;
        if !self.debug.launch_sent {
            self.debug_send_launch(config);
        }
        let Some(client) = self.debug.client.clone() else {
            return;
        };
        if self.debug.supports_config_done {
            let seq = client.request(
                "setExceptionBreakpoints",
                self.debug_exception_filter_args(),
            );
            self.debug.pending.insert(seq, DapPending::Ignore);
        }
        self.debug_send_function_breakpoints();
        self.debug_send_data_breakpoints();
        self.debug_send_all_breakpoints();
        let seq = client.request("configurationDone", Value::Null);
        self.debug.pending.insert(seq, DapPending::ConfigurationDone);
        if self.debug.status == DebugStatus::Starting {
            self.debug.status = DebugStatus::Running;
        }
        self.debug_autosave();
    }

    fn debug_autosave(&mut self) {
        // Breakpoints are kept in-memory for the session; persist them in the
        // workspace session state when available.
        self.schedule_session_save();
    }

    pub(crate) fn debug_remove_breakpoint_at(
        &mut self,
        path: &Path,
        line: usize,
        column: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let path = normalize_debug_path(path);
        if self.debug.breakpoints.remove_at(&path, line, column) {
            let location = match column {
                Some(column) => format!("line {}:{}", line + 1, column + 1),
                None => format!("line {}", line + 1),
            };
            self.status_message = Some(format!("Breakpoint removed at {location}"));
            if self.debug.is_active() && self.debug.client.is_some() {
                self.debug_send_breakpoints_for(&path);
            }
            self.schedule_session_save();
        }
        cx.notify();
    }

    pub(crate) fn debug_remove_all_breakpoints(&mut self, _cx: &mut Context<Self>) {
        let paths = self.debug.breakpoints.paths();
        if paths.is_empty() {
            return;
        }
        self.debug.breakpoints.clear();
        if self.debug.is_active() && self.debug.client.is_some() {
            for path in paths {
                self.debug_send_breakpoints_for(&path);
            }
        }
        self.status_message = Some("Removed all breakpoints".into());
        self.schedule_session_save();
    }

    fn debug_exception_filter_args(&self) -> Value {
        let filters: Vec<String> = self
            .debug
            .exception_filters
            .iter()
            .filter(|filter| filter.selected)
            .map(|filter| filter.id.clone())
            .collect();
        json!({ "filters": filters })
    }

    fn debug_send_exception_breakpoints(&mut self) {
        let args = self.debug_exception_filter_args();
        if let Some(client) = self.debug.client.clone() {
            let seq = client.request("setExceptionBreakpoints", args.clone());
            self.debug.pending.insert(seq, DapPending::Ignore);
        }
        for index in 0..self.debug.compound_children.len() {
            if !self.debug.child_active(index) {
                continue;
            }
            let client = self.debug.compound_children[index].client.clone();
            let seq = client.request("setExceptionBreakpoints", args.clone());
            self.debug.compound_children[index]
                .pending
                .insert(seq, DapPending::Ignore);
        }
    }

    pub(crate) fn debug_toggle_exception_filter(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(filter) = self.debug.exception_filters.get_mut(index) else {
            return;
        };
        filter.selected = !filter.selected;
        let label = filter.label.clone();
        let selected = filter.selected;
        self.status_message = Some(format!(
            "Exception breakpoint {}: {label}",
            if selected { "enabled" } else { "disabled" }
        ));
        if self.debug.client.is_some() || self.debug.is_active() {
            self.debug_send_exception_breakpoints();
        }
        self.schedule_session_save();
        cx.notify();
    }

    fn debug_function_breakpoint_args(&self) -> Value {
        let breakpoints: Vec<Value> = self
            .debug
            .function_breakpoints
            .iter()
            .filter(|bp| bp.enabled)
            .map(|bp| {
                let mut obj = json!({ "name": bp.name });
                if let Some(condition) = bp
                    .condition
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    obj["condition"] = json!(condition);
                }
                if let Some(hit_condition) = bp
                    .hit_condition
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    obj["hitCondition"] = json!(hit_condition);
                }
                obj
            })
            .collect();
        json!({ "breakpoints": breakpoints })
    }

    fn debug_send_function_breakpoints(&mut self) {
        if !self.debug.supports_function_breakpoints {
            return;
        }
        let args = self.debug_function_breakpoint_args();
        let enabled_indices: Vec<usize> = self
            .debug
            .function_breakpoints
            .iter()
            .enumerate()
            .filter(|(_, bp)| bp.enabled)
            .map(|(index, _)| index)
            .collect();
        if let Some(client) = self.debug.client.clone() {
            let seq = client.request("setFunctionBreakpoints", args.clone());
            self.debug
                .pending
                .insert(seq, DapPending::SetFunctionBreakpoints);
            self.debug
                .pending_function_breakpoints
                .insert(seq, enabled_indices);
        }
        for index in 0..self.debug.compound_children.len() {
            if !self.debug.child_active(index) {
                continue;
            }
            let client = self.debug.compound_children[index].client.clone();
            let seq = client.request("setFunctionBreakpoints", args.clone());
            self.debug.compound_children[index]
                .pending
                .insert(seq, DapPending::Ignore);
        }
    }

    pub(crate) fn debug_prompt_add_function_breakpoint(&mut self) {
        self.open_input(
            InputPurpose::DebugFunctionBreakpoint,
            "Add Function Breakpoint",
            "",
        );
    }

    /// Create or update a function breakpoint from the extension host.
    /// Conditions/hit conditions are normalized like the core UI; `verified`
    /// and the adapter id are reset until the next `setFunctionBreakpoints`
    /// response arrives.
    pub(crate) fn debug_ext_upsert_function_breakpoint(
        &mut self,
        name: &str,
        enabled: bool,
        condition: Option<String>,
        hit_condition: Option<String>,
    ) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("function breakpoint is missing a function name".into());
        }
        let condition = condition
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let hit_condition = hit_condition
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        if let Some(bp) = self
            .debug
            .function_breakpoints
            .iter_mut()
            .find(|bp| bp.name == name)
        {
            bp.enabled = enabled;
            bp.condition = condition;
            bp.hit_condition = hit_condition;
            bp.verified = false;
            bp.dap_id = None;
            bp.message = None;
        } else {
            self.debug.function_breakpoints.push(FunctionBreakpoint {
                name: name.to_string(),
                condition,
                hit_condition,
                enabled,
                verified: false,
                dap_id: None,
                message: None,
            });
        }
        self.debug_send_function_breakpoints();
        Ok(())
    }

    /// Remove a function breakpoint by name (extension `removeBreakpoints`).
    pub(crate) fn debug_ext_remove_function_breakpoint(&mut self, name: &str) -> bool {
        let name = name.trim();
        let Some(index) = self
            .debug
            .function_breakpoints
            .iter()
            .position(|bp| bp.name == name)
        else {
            return false;
        };
        self.debug.function_breakpoints.remove(index);
        self.debug_send_function_breakpoints();
        true
    }

    pub(crate) fn debug_add_function_breakpoint(
        &mut self,
        name: &str,
        cx: &mut Context<Self>,
    ) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        if let Some(bp) = self
            .debug
            .function_breakpoints
            .iter_mut()
            .find(|bp| bp.name == name)
        {
            bp.enabled = true;
        } else {
            self.debug.function_breakpoints.push(FunctionBreakpoint {
                name: name.to_string(),
                condition: None,
                hit_condition: None,
                enabled: true,
                verified: false,
                dap_id: None,
                message: None,
            });
        }
        self.status_message = Some(format!("Added function breakpoint: {name}"));
        self.debug_send_function_breakpoints();
        self.schedule_session_save();
        cx.notify();
    }

    pub(crate) fn debug_remove_function_breakpoint(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        if index < self.debug.function_breakpoints.len() {
            let removed = self.debug.function_breakpoints.remove(index);
            self.status_message =
                Some(format!("Removed function breakpoint: {}", removed.name));
            self.debug_send_function_breakpoints();
            self.schedule_session_save();
        }
        cx.notify();
    }

    pub(crate) fn debug_toggle_function_breakpoint(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(bp) = self.debug.function_breakpoints.get_mut(index) {
            bp.enabled = !bp.enabled;
            bp.verified = false;
            bp.dap_id = None;
            let name = bp.name.clone();
            let enabled = bp.enabled;
            self.status_message = Some(format!(
                "Function breakpoint {}: {name}",
                if enabled { "enabled" } else { "disabled" }
            ));
            self.debug_send_function_breakpoints();
            self.schedule_session_save();
        }
        cx.notify();
    }

    pub(crate) fn debug_prompt_edit_function_condition(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(bp) = self.debug.function_breakpoints.get(index) else {
            return;
        };
        let current = bp.condition.clone().unwrap_or_default();
        self.debug.function_condition_target = Some(index);
        self.open_input(
            InputPurpose::DebugFunctionCondition,
            &format!("Condition for {}", bp.name),
            &current,
        );
        cx.notify();
    }

    pub(crate) fn debug_submit_function_condition(
        &mut self,
        value: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.debug.function_condition_target.take() else {
            return;
        };
        if let Some(bp) = self.debug.function_breakpoints.get_mut(index) {
            let condition = value.trim();
            bp.condition = (!condition.is_empty()).then(|| condition.to_string());
            bp.verified = false;
            bp.dap_id = None;
            let name = bp.name.clone();
            self.status_message = Some(format!("Updated condition for {name}"));
            self.debug_send_function_breakpoints();
            self.schedule_session_save();
        }
        cx.notify();
    }

    fn debug_data_breakpoint_args(&self) -> Value {
        let breakpoints: Vec<Value> = self
            .debug
            .data_breakpoints
            .iter()
            .filter(|bp| bp.enabled)
            .map(|bp| {
                let mut obj = json!({ "dataId": bp.data_id });
                if let Some(access_type) = &bp.access_type {
                    obj["accessType"] = json!(access_type);
                }
                obj
            })
            .collect();
        json!({ "breakpoints": breakpoints })
    }

    fn debug_send_data_breakpoints(&mut self) {
        if !self.debug.supports_data_breakpoints {
            return;
        }
        let args = self.debug_data_breakpoint_args();
        let enabled_indices: Vec<usize> = self
            .debug
            .data_breakpoints
            .iter()
            .enumerate()
            .filter(|(_, bp)| bp.enabled)
            .map(|(index, _)| index)
            .collect();
        if let Some(client) = self.debug.client.clone() {
            let seq = client.request("setDataBreakpoints", args.clone());
            self.debug
                .pending
                .insert(seq, DapPending::SetDataBreakpoints);
            self.debug.pending_data_breakpoints.insert(seq, enabled_indices);
        }
        for index in 0..self.debug.compound_children.len() {
            if !self.debug.child_active(index) {
                continue;
            }
            let client = self.debug.compound_children[index].client.clone();
            let seq = client.request("setDataBreakpoints", args.clone());
            self.debug.compound_children[index]
                .pending
                .insert(seq, DapPending::Ignore);
        }
    }

    pub(crate) fn debug_prompt_add_data_breakpoint(&mut self) {
        self.open_input(
            InputPurpose::DebugDataBreakpoint,
            "Add Data Breakpoint",
            "",
        );
    }

    pub(crate) fn debug_add_data_breakpoint_by_name(
        &mut self,
        name: &str,
        cx: &mut Context<Self>,
    ) {
        let name = name.trim();
        if name.is_empty() {
            let _ = cx;
            return;
        }
        self.debug_request_data_breakpoint(None, name, cx);
    }

    pub(crate) fn debug_request_data_breakpoint(
        &mut self,
        variables_reference: Option<i64>,
        name: &str,
        cx: &mut Context<Self>,
    ) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        if !self.debug.supports_data_breakpoints {
            self.status_message =
                Some("Data breakpoints are not supported by this adapter".into());
            cx.notify();
            return;
        }
        let mut args = json!({ "name": name });
        if let Some(variables_reference) = variables_reference {
            args["variablesReference"] = json!(variables_reference);
        }
        if let Some(index) = self.debug.selected_session {
            let Some(child) = self.debug.compound_children.get(index) else {
                return;
            };
            let client = child.client.clone();
            let seq = client.request("dataBreakpointInfo", args);
            if let Some(child) = self.debug.compound_children.get_mut(index) {
                child.pending.insert(seq, DapPending::DataBreakpointInfo);
                child
                    .pending_data_breakpoint_requests
                    .insert(seq, name.to_string());
            }
        } else {
            let Some(client) = self.debug.client.clone() else {
                self.status_message = Some("No active debug session".into());
                cx.notify();
                return;
            };
            let seq = client.request("dataBreakpointInfo", args);
            self.debug
                .pending
                .insert(seq, DapPending::DataBreakpointInfo);
            self.debug
                .pending_data_breakpoint_requests
                .insert(seq, name.to_string());
        }
        self.status_message = Some(format!("Requesting data breakpoint for {name}"));
        cx.notify();
    }

    fn debug_apply_data_breakpoint_info(
        &mut self,
        body: &Value,
        fallback_name: &str,
        cx: &mut Context<Self>,
    ) {
        let data_id = body
            .get("dataId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let Some(data_id) = data_id else {
            let detail = body
                .get("description")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .unwrap_or("data breakpoint is not available");
            let msg = format!("Cannot set data breakpoint for {fallback_name}: {detail}");
            self.debug.push_output(&msg);
            self.status_message = Some(msg);
            return;
        };
        let description = body
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("Data breakpoint {fallback_name}"));
        let access_types: Vec<String> = body
            .get("accessTypes")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let access_type = if access_types.iter().any(|a| a == "write") {
            Some("write".to_string())
        } else if access_types.iter().any(|a| a == "readWrite") {
            Some("readWrite".to_string())
        } else {
            access_types.first().cloned()
        };
        if let Some(existing) = self.debug.data_breakpoints.iter_mut().find(|bp| {
            bp.data_id == data_id && bp.access_type == access_type
        }) {
            existing.enabled = true;
            existing.description = description.clone();
        } else {
            self.debug.data_breakpoints.push(DataBreakpoint {
                data_id: data_id.to_string(),
                description: description.clone(),
                access_type,
                enabled: true,
                verified: false,
                dap_id: None,
                message: None,
            });
        }
        self.status_message = Some(format!("Added data breakpoint: {description}"));
        self.debug_send_data_breakpoints();
        self.schedule_session_save();
        cx.notify();
    }

    pub(crate) fn debug_remove_data_breakpoint(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        if index < self.debug.data_breakpoints.len() {
            let removed = self.debug.data_breakpoints.remove(index);
            self.status_message =
                Some(format!("Removed data breakpoint: {}", removed.description));
            self.debug_send_data_breakpoints();
            self.schedule_session_save();
        }
        cx.notify();
    }

    pub(crate) fn debug_toggle_data_breakpoint(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(bp) = self.debug.data_breakpoints.get_mut(index) {
            bp.enabled = !bp.enabled;
            bp.verified = false;
            bp.dap_id = None;
            let description = bp.description.clone();
            let enabled = bp.enabled;
            self.status_message = Some(format!(
                "Data breakpoint {}: {description}",
                if enabled { "enabled" } else { "disabled" }
            ));
            self.debug_send_data_breakpoints();
            self.schedule_session_save();
        }
        cx.notify();
    }

    pub(crate) fn debug_open_config_palette(&mut self) {
        self.refresh_launch_configs();
        if let Some(error) = self.debug.config_error.clone() {
            self.status_message = Some(error);
            return;
        }
        if self.debug.configs.is_empty() {
            self.status_message =
                Some("No launch configurations. Create .vscode/launch.json first.".into());
            return;
        }
        self.sidebar = SidebarView::Run;
        self.sidebar_visible = true;
        self.open_palette(PaletteMode::DebugConfigs);
    }

    pub(crate) fn debug_prompt_add_watch(&mut self) {
        self.sidebar = SidebarView::Run;
        self.sidebar_visible = true;
        self.debug.show_watch = true;
        self.open_input(InputPurpose::DebugWatch, "Add Watch Expression", "");
    }

    fn debug_request_variable_page(
        &mut self,
        variables_reference: i64,
        start: usize,
        filter: VariableFilter,
    ) -> bool {
        let Some(client) = self.debug.client.clone() else {
            return false;
        };
        let filter_name = match filter {
            VariableFilter::Named => "named",
            VariableFilter::Indexed => "indexed",
        };
        let seq = client.request(
            "variables",
            json!({
                "variablesReference": variables_reference,
                "filter": filter_name,
                "start": start,
                "count": VARIABLE_PAGE_SIZE,
            }),
        );
        self.debug.pending.insert(
            seq,
            DapPending::VariablesPage(variables_reference, start, filter),
        );
        if let Some(paging) = self.debug.variable_paging.get_mut(&variables_reference) {
            paging.loading = true;
        }
        true
    }

    fn next_variable_page(&self, reference: i64) -> Option<(usize, VariableFilter)> {
        let paging = self.debug.variable_paging.get(&reference)?;
        if let Some(total) = paging.named_total {
            if paging.named_loaded < total {
                return Some((paging.named_loaded, VariableFilter::Named));
            }
        }
        if let Some(total) = paging.indexed_total {
            if paging.indexed_loaded < total {
                return Some((paging.indexed_loaded, VariableFilter::Indexed));
            }
        }
        None
    }

    fn debug_begin_variable_paging(&mut self, reference: i64) -> bool {
        let (indexed, named) = self.debug.child_counts(reference);
        let indexed_total = indexed.filter(|total| *total > 0);
        let named_total = named.filter(|total| *total > 0);
        let Some((start, filter)) = (match (named_total, indexed_total) {
            (Some(_), _) => Some((0, VariableFilter::Named)),
            (None, Some(_)) => Some((0, VariableFilter::Indexed)),
            (None, None) => None,
        }) else {
            return false;
        };
        self.debug.variables.remove(&reference);
        self.debug.variable_paging.insert(
            reference,
            VariablePaging {
                indexed_total,
                named_total,
                indexed_loaded: 0,
                named_loaded: 0,
                loading: true,
            },
        );
        self.debug_request_variable_page(reference, start, filter)
    }

    fn debug_child_request_variable_page(
        &mut self,
        index: usize,
        variables_reference: i64,
        start: usize,
        filter: VariableFilter,
    ) -> bool {
        let Some(client) = self
            .debug
            .compound_children
            .get(index)
            .map(|child| child.client.clone())
        else {
            return false;
        };
        let filter_name = match filter {
            VariableFilter::Named => "named",
            VariableFilter::Indexed => "indexed",
        };
        let seq = client.request(
            "variables",
            json!({
                "variablesReference": variables_reference,
                "filter": filter_name,
                "start": start,
                "count": VARIABLE_PAGE_SIZE,
            }),
        );
        if let Some(child) = self.debug.compound_children.get_mut(index) {
            child
                .pending
                .insert(seq, DapPending::VariablesPage(variables_reference, start, filter));
            if let Some(paging) = child.variable_paging.get_mut(&variables_reference) {
                paging.loading = true;
            }
        }
        true
    }

    fn debug_next_child_variable_page(
        &self,
        index: usize,
        reference: i64,
    ) -> Option<(usize, VariableFilter)> {
        let child = self.debug.compound_children.get(index)?;
        let paging = child.variable_paging.get(&reference)?;
        if let Some(total) = paging.named_total {
            if paging.named_loaded < total {
                return Some((paging.named_loaded, VariableFilter::Named));
            }
        }
        if let Some(total) = paging.indexed_total {
            if paging.indexed_loaded < total {
                return Some((paging.indexed_loaded, VariableFilter::Indexed));
            }
        }
        None
    }

    fn debug_begin_child_variable_paging(&mut self, index: usize, reference: i64) -> bool {
        let Some(child) = self.debug.compound_children.get(index) else {
            return false;
        };
        let (indexed, named) = child.child_counts(reference);
        let indexed_total = indexed.filter(|total| *total > 0);
        let named_total = named.filter(|total| *total > 0);
        let Some((start, filter)) = (match (named_total, indexed_total) {
            (Some(_), _) => Some((0, VariableFilter::Named)),
            (None, Some(_)) => Some((0, VariableFilter::Indexed)),
            (None, None) => None,
        }) else {
            return false;
        };
        if let Some(child) = self.debug.compound_children.get_mut(index) {
            child.variables.remove(&reference);
            child.variable_paging.insert(
                reference,
                VariablePaging {
                    indexed_total,
                    named_total,
                    indexed_loaded: 0,
                    named_loaded: 0,
                    loading: true,
                },
            );
        }
        self.debug_child_request_variable_page(index, reference, start, filter)
    }

    fn debug_toggle_variable_expansion_primary(
        &mut self,
        variables_reference: i64,
        cx: &mut Context<Self>,
    ) {
        if variables_reference <= 0 {
            return;
        }
        if self.debug.expanded_vars.contains(&variables_reference) {
            self.debug.expanded_vars.remove(&variables_reference);
        } else {
            self.debug.expanded_vars.insert(variables_reference);
            if !self.debug.variables.contains_key(&variables_reference) {
                let mut paged = self.debug_begin_variable_paging(variables_reference);
                if paged && !self.debug.variable_paging.contains_key(&variables_reference) {
                    paged = false;
                }
                if !paged {
                    if let Some(client) = self.debug.client.clone() {
                        let seq = client.request(
                            "variables",
                            json!({ "variablesReference": variables_reference }),
                        );
                        self.debug
                            .pending
                            .insert(seq, DapPending::Variables(variables_reference));
                    }
                }
            }
        }
        cx.notify();
    }

    pub fn debug_toggle_variable_expansion(
        &mut self,
        variables_reference: i64,
        cx: &mut Context<Self>,
    ) {
        if variables_reference <= 0 {
            return;
        }
        let Some(index) = self.debug.selected_session else {
            self.debug_toggle_variable_expansion_primary(variables_reference, cx);
            return;
        };
        let mut request_client = None;
        let mut need_load = false;
        if let Some(child) = self.debug.compound_children.get_mut(index) {
            if child.expanded_vars.contains(&variables_reference) {
                child.expanded_vars.remove(&variables_reference);
            } else {
                child.expanded_vars.insert(variables_reference);
                if !child.variables.contains_key(&variables_reference) {
                    need_load = true;
                    request_client = Some(child.client.clone());
                }
            }
        }
        if need_load {
            let mut paged = self.debug_begin_child_variable_paging(index, variables_reference);
            if paged
                && !self
                    .debug
                    .compound_children
                    .get(index)
                    .is_some_and(|child| child.variable_paging.contains_key(&variables_reference))
            {
                paged = false;
            }
            if !paged {
                if let Some(client) = request_client {
                    let seq = client.request(
                        "variables",
                        json!({ "variablesReference": variables_reference }),
                    );
                    if let Some(child) = self.debug.compound_children.get_mut(index) {
                        child
                            .pending
                            .insert(seq, DapPending::Variables(variables_reference));
                    }
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn debug_toggle_watch_variable_expansion(
        &mut self,
        variables_reference: i64,
        cx: &mut Context<Self>,
    ) {
        self.debug_toggle_variable_expansion_primary(variables_reference, cx);
    }

    pub fn debug_load_more_variables(
        &mut self,
        variables_reference: i64,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self.debug.selected_session {
            let Some(paging) = self
                .debug
                .compound_children
                .get(index)
                .and_then(|child| child.variable_paging.get(&variables_reference))
                .cloned()
            else {
                return;
            };
            if paging.loading {
                return;
            }
            if let Some((start, filter)) =
                self.debug_next_child_variable_page(index, variables_reference)
            {
                self.debug_child_request_variable_page(
                    index,
                    variables_reference,
                    start,
                    filter,
                );
            }
            cx.notify();
            return;
        }
        let Some(paging) = self.debug.variable_paging.get(&variables_reference).cloned() else {
            return;
        };
        if paging.loading {
            return;
        }
        if let Some((start, filter)) = self.next_variable_page(variables_reference) {
            self.debug_request_variable_page(variables_reference, start, filter);
        }
        cx.notify();
    }

    pub(crate) fn debug_prompt_edit_watch(
        &mut self,
        index: usize,
        expression: &str,
        cx: &mut Context<Self>,
    ) {
        if index >= self.debug.watch.len() {
            return;
        }
        self.sidebar = SidebarView::Run;
        self.sidebar_visible = true;
        self.debug.show_watch = true;
        self.debug.edit_watch_target = Some(index);
        self.open_input(InputPurpose::DebugEditWatch, "Edit Watch Expression", expression);
        cx.notify();
    }

    pub(crate) fn debug_submit_edit_watch(&mut self, value: &str, cx: &mut Context<Self>) {
        let Some(index) = self.debug.edit_watch_target.take() else {
            return;
        };
        if value.trim().is_empty() {
            self.status_message = Some("Edit watch cancelled".into());
            let _ = cx;
            return;
        }
        self.debug_edit_watch(index, value, cx);
    }

    pub(crate) fn debug_edit_watch(
        &mut self,
        index: usize,
        expression: &str,
        cx: &mut Context<Self>,
    ) {
        match self.debug.update_watch(index, expression) {
            Ok(()) => {
                let expression = expression.trim().to_string();
                self.status_message = Some(format!("Updated watch: {expression}"));
                self.debug_evaluate_watches();
            }
            Err(message) => {
                self.status_message = Some(message.to_string());
            }
        }
        cx.notify();
    }

    pub(crate) fn debug_prompt_set_variable(
        &mut self,
        variables_reference: i64,
        name: &str,
        current_value: &str,
        cx: &mut Context<Self>,
    ) {
        self.debug.set_variable_target = Some((variables_reference, name.to_string()));
        let suggested = current_value.trim().trim_matches('"').to_string();
        self.open_input(
            InputPurpose::DebugSetVariable,
            &format!("Set {name} Value"),
            &suggested,
        );
        cx.notify();
    }

    pub fn debug_set_variable(
        &mut self,
        variables_reference: i64,
        name: &str,
        value: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self.debug.selected_session {
            let Some(child) = self.debug.compound_children.get(index) else {
                return;
            };
            if child.status != DebugStatus::Paused {
                self.status_message = Some("Debug session is not paused".into());
                cx.notify();
                return;
            }
            let client = child.client.clone();
            let seq = client.request(
                "setVariable",
                json!({
                    "variablesReference": variables_reference,
                    "name": name,
                    "value": value,
                }),
            );
            if let Some(child) = self.debug.compound_children.get_mut(index) {
                child.pending.insert(seq, DapPending::SetVariable);
                child
                    .pending_set_variables
                    .insert(seq, (variables_reference, name.to_string()));
            }
            cx.notify();
            return;
        }
        let Some(client) = self.debug.client.clone() else {
            self.status_message = Some("No active debug session".into());
            cx.notify();
            return;
        };
        if !self.debug.is_paused() {
            self.status_message = Some("Debug session is not paused".into());
            cx.notify();
            return;
        }
        let seq = client.request(
            "setVariable",
            json!({
                "variablesReference": variables_reference,
                "name": name,
                "value": value,
            }),
        );
        self.debug.pending.insert(seq, DapPending::SetVariable);
        self.debug
            .pending_set_variables
            .insert(seq, (variables_reference, name.to_string()));
        cx.notify();
    }

    pub(crate) fn debug_submit_set_variable(
        &mut self,
        value: &str,
        cx: &mut Context<Self>,
    ) {
        let Some((variables_reference, name)) = self.debug.set_variable_target.take() else {
            return;
        };
        if value.trim().is_empty() {
            self.status_message = Some("Set variable cancelled".into());
            return;
        }
        self.debug_set_variable(variables_reference, &name, value, cx);
    }

    pub(crate) fn debug_add_watch(&mut self, expression: &str, cx: &mut Context<Self>) {
        if self.debug.add_watch(expression) {
            self.status_message = Some(format!("Added watch: {}", expression.trim()));
            self.sidebar = SidebarView::Run;
            self.sidebar_visible = true;
            self.debug.show_watch = true;
            self.debug_evaluate_watches();
        }
        cx.notify();
    }

    pub(crate) fn debug_remove_watch(&mut self, index: usize, _cx: &mut Context<Self>) {
        if self.debug.remove_watch(index) {
            self.status_message = Some("Removed watch expression".into());
        }
    }

    pub(crate) fn debug_create_launch_json(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.workspace.root.clone() else {
            self.status_message = Some("Open a folder first to create launch.json".into());
            cx.notify();
            return;
        };
        let path = root.join(".vscode").join("launch.json");
        if path.exists() {
            self.load_file(&path);
            self.focus = FocusArea::Editor;
            self.refresh_launch_configs();
            cx.notify();
            return;
        }
        if self.exthost_ready {
            if let Some(host) = self.exthost.clone() {
                self.ext_request_counter += 1;
                let request_id = self.ext_request_counter;
                host.send(ExtHostMessage::DebugProvideConfigurations {
                    id: request_id,
                    folder: Some(root),
                    trigger_kind: Some(1),
                });
                self.ext_debug_config_request = Some(request_id);
                self.status_message =
                    Some("Creating launch.json from debug configuration providers".into());
                cx.notify();
                return;
            }
        }
        self.debug_write_launch_json(None, cx);
    }

    pub(crate) fn debug_provide_configurations_result(
        &mut self,
        request_id: i64,
        configurations: Option<Vec<Value>>,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.ext_debug_config_request != Some(request_id) {
            return;
        }
        self.ext_debug_config_request = None;
        if let Some(error) = error {
            self.debug
                .push_output(&format!("[debug] provideDebugConfigurations failed: {error}"));
        }
        self.debug_write_launch_json(configurations, cx);
    }

    fn debug_write_launch_json(
        &mut self,
        configurations: Option<Vec<Value>>,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.workspace.root.clone() else {
            self.status_message = Some("Open a folder first to create launch.json".into());
            cx.notify();
            return;
        };
        let path = root.join(".vscode").join("launch.json");
        let _ = std::fs::create_dir_all(root.join(".vscode"));
        let body = match configurations.filter(|list| !list.is_empty()) {
            Some(list) => {
                let value = json!({
                    "version": "0.2.0",
                    "configurations": list,
                });
                format!("{}\n", serde_json::to_string_pretty(&value).unwrap_or_default())
            }
            None => "{\n    // Use IntelliSense to learn about possible attributes.\n    \"version\": \"0.2.0\",\n    \"configurations\": [\n        {\n            \"name\": \"Run current file\",\n            \"type\": \"python\",\n            \"request\": \"launch\",\n            \"program\": \"${file}\",\n            \"stopOnEntry\": true\n        }\n    ]\n}\n".to_string(),
        };
        if let Err(e) = std::fs::write(&path, body) {
            self.status_message = Some(format!("Cannot create launch.json: {e}"));
            cx.notify();
            return;
        }
        self.workspace.reload();
        self.load_file(&path);
        self.focus = FocusArea::Editor;
        self.refresh_launch_configs();
        self.status_message = Some("Created launch.json".into());
        cx.notify();
    }

    pub(crate) fn debug_open_launch_json(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.debug_create_launch_json(cx);
    }

    pub(crate) fn debug_run_start(&mut self, no_debug: bool, cx: &mut Context<Self>) {
        self.refresh_launch_configs();
        if !no_debug && self.debug.is_paused() {
            self.debug_continue(cx);
            return;
        }
        if self.debug.is_active() {
            self.status_message = Some("A debug session is already running".into());
            cx.notify();
            return;
        }
        self.start_debugging(no_debug, cx);
    }

    pub fn start_debugging(&mut self, no_debug: bool, cx: &mut Context<Self>) {
        self.refresh_launch_configs();
        self.start_debugging_selected(no_debug, cx);
    }

    /// Start the currently selected configuration without reloading
    /// `launch.json` (used for transient extension-supplied configurations).
    pub(crate) fn start_debugging_selected(
        &mut self,
        no_debug: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(config) = self.debug.config().cloned() else {
            self.sidebar = SidebarView::Run;
            self.sidebar_visible = true;
            self.focus = FocusArea::Explorer;
            let msg = match &self.debug.config_error {
                Some(err) => format!("Run and Debug: invalid launch.json ({err})"),
                None => "Run and Debug: no launch configuration. Add .vscode/launch.json."
                    .to_string(),
            };
            self.status_message = Some(msg);
            cx.notify();
            return;
        };
        self.debug_begin_launch(config, no_debug, cx);
    }

    fn debug_show_launch_error(&mut self, msg: String, cx: &mut Context<Self>) {
        self.debug.push_output(&msg);
        self.status_message = Some(msg);
        self.sidebar = SidebarView::Run;
        self.sidebar_visible = true;
        cx.notify();
    }

    fn debug_request_provider_resolution(
        &mut self,
        configuration: Value,
        folder: Option<PathBuf>,
        substituted: bool,
        stage: ProviderResolveStage,
    ) -> bool {
        if !self.exthost_ready {
            return false;
        }
        let Some(host) = self.exthost.clone() else {
            return false;
        };
        self.ext_request_counter += 1;
        let request_id = self.ext_request_counter;
        host.send(ExtHostMessage::DebugResolveConfiguration {
            id: request_id,
            configuration,
            folder,
            substituted,
        });
        self.debug.pending_provider = Some(PendingProviderResolve { request_id, stage });
        true
    }

    pub(crate) fn debug_provider_resolve_result(
        &mut self,
        request_id: i64,
        configuration: Option<Value>,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.debug.pending_provider.take() else {
            return;
        };
        if pending.request_id != request_id {
            self.debug.pending_provider = Some(pending);
            return;
        }
        if let Some(error) = error {
            self.debug_show_launch_error(
                format!("Debug configuration provider failed: {error}"),
                cx,
            );
            return;
        }
        let Some(value) = configuration else {
            self.status_message = Some("Debug configuration was cancelled".into());
            self.sidebar = SidebarView::Run;
            self.sidebar_visible = true;
            cx.notify();
            return;
        };
        match pending.stage {
            ProviderResolveStage::Raw { config, no_debug } => {
                let Some(resolved) =
                    parse_configuration_value(&value, config.source.as_deref())
                else {
                    self.debug_show_launch_error(
                        "Debug configuration provider returned an invalid configuration"
                            .into(),
                        cx,
                    );
                    return;
                };
                self.debug_begin_launch_resolved(resolved, no_debug, false, cx);
            }
            ProviderResolveStage::Substituted {
                resolved_inputs,
                no_debug,
            } => {
                let Some(resolved) = parse_configuration_value(&value, None) else {
                    self.debug_show_launch_error(
                        "Debug configuration provider returned an invalid configuration"
                            .into(),
                        cx,
                    );
                    return;
                };
                self.debug_execute_launch_after_substitution(
                    resolved,
                    resolved_inputs,
                    no_debug,
                    cx,
                );
            }
        }
    }

    fn debug_begin_launch(
        &mut self,
        config: LaunchConfig,
        no_debug: bool,
        cx: &mut Context<Self>,
    ) {
        if !config.is_compound() && self.exthost_ready {
            let root = self.workspace.root.clone();
            let stage = ProviderResolveStage::Raw {
                config: config.clone(),
                no_debug,
            };
            if self.debug_request_provider_resolution(
                config.raw.clone(),
                root,
                false,
                stage,
            ) {
                self.status_message =
                    Some(format!("Resolving debug configuration '{}'", config.name));
                cx.notify();
                return;
            }
        }
        self.debug_begin_launch_resolved(config, no_debug, false, cx);
    }

    pub(crate) fn debug_begin_extension_resolved(
        &mut self,
        config: LaunchConfig,
        no_debug: bool,
        cx: &mut Context<Self>,
    ) {
        self.debug_begin_launch_resolved(config, no_debug, true, cx);
    }

    pub(crate) fn debug_begin_launch_resolved(
        &mut self,
        config: LaunchConfig,
        no_debug: bool,
        skip_provider_hooks: bool,
        cx: &mut Context<Self>,
    ) {
        let mut source_configs = Vec::new();
        if config.is_compound() {
            if config.compound.is_empty() {
                self.debug_show_launch_error(
                    format!("Compound '{}' has no configurations", config.name),
                    cx,
                );
                return;
            }
            for name in &config.compound {
                match self
                    .debug
                    .configs
                    .iter()
                    .find(|cfg| cfg.name == *name && !cfg.is_compound())
                    .cloned()
                {
                    Some(member) => source_configs.push(member),
                    None => {
                        self.debug_show_launch_error(
                            format!(
                                "Compound '{}' references unknown configuration '{}'",
                                config.name, name
                            ),
                            cx,
                        );
                        return;
                    }
                }
            }
        } else {
            source_configs.push(config.clone());
        }

        let mut input_ids = Vec::new();
        for cfg in &source_configs {
            for id in config_input_refs(cfg) {
                if !input_ids.contains(&id) {
                    input_ids.push(id);
                }
            }
        }
        let mut queue = Vec::new();
        for id in input_ids {
            match self
                .debug
                .inputs
                .iter()
                .find(|input| input.id == id)
                .cloned()
            {
                Some(input) => queue.push(input),
                None => {
                    self.debug_show_launch_error(
                        format!("Launch input '{id}' is not defined in launch.json"),
                        cx,
                    );
                    return;
                }
            }
        }

        if queue.is_empty() {
            if skip_provider_hooks {
                self.debug_execute_launch_after_substitution(
                    config,
                    BTreeMap::new(),
                    no_debug,
                    cx,
                );
            } else {
                self.debug_execute_launch(config, BTreeMap::new(), no_debug, cx);
            }
        } else {
            self.debug.pending_launch = Some(PendingLaunch {
                config,
                no_debug,
                queue,
                resolved: BTreeMap::new(),
                reverse: None,
                skip_provider_hooks,
            });
            self.debug_prompt_next_launch_input(cx);
        }
    }

    fn debug_prompt_next_launch_input(&mut self, cx: &mut Context<Self>) {
        let Some(input) = self
            .debug
            .pending_launch
            .as_ref()
            .and_then(|pending| pending.queue.first())
            .cloned()
        else {
            if let Some(pending) = self.debug.pending_launch.take() {
                if let Some(reverse) = pending.reverse {
                    match self.debug_execute_reverse_launch(
                        pending.config,
                        pending.resolved,
                        cx,
                    ) {
                        Ok(()) => {
                            reverse.client.respond(
                                reverse.request_seq,
                                &reverse.command,
                                true,
                                None,
                                None,
                            );
                        }
                        Err(message) => {
                            self.debug
                                .push_output(&format!("[startDebugging] {message}"));
                            self.status_message = Some(message.clone());
                            reverse.client.respond(
                                reverse.request_seq,
                                &reverse.command,
                                false,
                                None,
                                Some(&message),
                            );
                        }
                    }
                    cx.notify();
                } else if pending.skip_provider_hooks {
                    self.debug_execute_launch_after_substitution(
                        pending.config,
                        pending.resolved,
                        pending.no_debug,
                        cx,
                    );
                } else {
                    self.debug_execute_launch(
                        pending.config,
                        pending.resolved,
                        pending.no_debug,
                        cx,
                    );
                }
            }
            return;
        };
        let root = self.workspace.root.clone();
        let active_file = self.active_doc().and_then(|o| o.doc.path.clone());
        match input.kind.as_str() {
            "promptString" => {
                let title = input
                    .description
                    .clone()
                    .filter(|text| !text.is_empty())
                    .unwrap_or_else(|| input.id.clone());
                let default = input
                    .default
                    .as_deref()
                    .map(|text| {
                        substitute_launch_vars(
                            text,
                            root.as_deref(),
                            active_file.as_deref(),
                        )
                    })
                    .unwrap_or_default();
                let placeholder = input
                    .description
                    .clone()
                    .filter(|text| !text.is_empty())
                    .unwrap_or_else(|| "Type a value and press Enter".to_string());
                self.cancel_ext_ui_prompts();
                self.overlay = Overlay::Input(super::InputState {
                    title,
                    value: default,
                    placeholder,
                    purpose: InputPurpose::DebugLaunchInput,
                    password: input.password,
                });
                self.focus = FocusArea::Input;
            }
            "pickString" => {
                if input.options.is_empty() {
                    self.debug_fail_pending_launch(
                        format!("Launch input '{}' has no options", input.id),
                        cx,
                    );
                    return;
                }
                self.open_palette(PaletteMode::DebugInputPick);
                if let Some(default) = input.default.as_deref() {
                    let default_value = substitute_launch_vars(
                        default,
                        root.as_deref(),
                        active_file.as_deref(),
                    );
                    let matching_option = input.options.iter().position(|option| {
                        option.value == default_value || option.label == default_value
                    });
                    if let Some(option_index) = matching_option {
                        if let Overlay::Palette(state) = &mut self.overlay {
                            if let Some(pos) = state.items.iter().position(|item| {
                                matches!(
                                    item.payload,
                                    PalettePayload::DebugInputOption(index)
                                        if index == option_index
                                )
                            }) {
                                state.selected = pos;
                            }
                        }
                    }
                }
            }
            "command" => {
                let Some(command) = input
                    .command
                    .as_deref()
                    .map(str::trim)
                    .filter(|command| !command.is_empty())
                else {
                    self.debug_fail_pending_launch(
                        format!("Launch input '{}' is missing a command", input.id),
                        cx,
                    );
                    return;
                };
                let command = substitute_launch_vars(
                    command,
                    root.as_deref(),
                    active_file.as_deref(),
                );
                let resolved_inputs = self
                    .debug
                    .pending_launch
                    .as_ref()
                    .map(|pending| pending.resolved.clone())
                    .unwrap_or_default();
                let args_value = resolve_launch_value(
                    &input.args,
                    root.as_deref(),
                    active_file.as_deref(),
                    &resolved_inputs,
                );
                let args = match args_value {
                    Value::Array(items) => items,
                    Value::Null => Vec::new(),
                    other => vec![other],
                };
                match self.request_extension_command_value(&command, args) {
                    Some(request_id) => {
                        self.debug.pending_launch_command =
                            Some((request_id, input.id.clone()));
                        self.status_message =
                            Some(format!("Running launch input command: {command}"));
                    }
                    None => {
                        self.debug_fail_pending_launch(
                            format!(
                                "Launch input '{}' requires extension command '{}', but the extension host is not ready",
                                input.id, command
                            ),
                            cx,
                        );
                        return;
                    }
                }
            }
            other => {
                self.debug_fail_pending_launch(
                    format!("Launch input '{}' has unsupported type '{other}'", input.id),
                    cx,
                );
                return;
            }
        }
        cx.notify();
    }

    pub(crate) fn debug_cancel_pending_launch(&mut self) {
        self.debug.pending_launch_command = None;
        if let Some(pending) = self.debug.pending_launch.take() {
            if let Some(reverse) = pending.reverse {
                reverse.client.respond(
                    reverse.request_seq,
                    &reverse.command,
                    false,
                    None,
                    Some("startDebugging cancelled"),
                );
            }
            self.status_message = Some("Launch input cancelled".into());
        }
    }

    fn debug_fail_pending_launch(&mut self, message: String, cx: &mut Context<Self>) {
        self.debug.pending_launch_command = None;
        if let Some(pending) = self.debug.pending_launch.take() {
            if let Some(reverse) = pending.reverse {
                reverse.client.respond(
                    reverse.request_seq,
                    &reverse.command,
                    false,
                    None,
                    Some(&message),
                );
            }
        }
        self.debug_show_launch_error(message, cx);
    }

    pub(crate) fn debug_command_input_result(
        &mut self,
        request_id: i64,
        ok: bool,
        error: Option<String>,
        result: Option<Value>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((pending_id, input_id)) = self.debug.pending_launch_command.clone() else {
            return false;
        };
        if pending_id != request_id {
            return false;
        }
        self.debug.pending_launch_command = None;
        if !ok {
            let msg = error.unwrap_or_else(|| "unknown error".into());
            self.debug_fail_pending_launch(
                format!("Launch input '{input_id}' command failed: {msg}"),
                cx,
            );
            return true;
        }
        let value = match result {
            Some(Value::String(text)) => text,
            Some(Value::Number(number)) => number.to_string(),
            Some(Value::Bool(flag)) => flag.to_string(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
        let matches_front = self
            .debug
            .pending_launch
            .as_ref()
            .and_then(|pending| pending.queue.first())
            .is_some_and(|input| input.id == input_id);
        if !matches_front {
            self.debug_cancel_pending_launch();
            return true;
        }
        self.debug_submit_launch_input(&value, cx);
        true
    }

    pub(crate) fn debug_submit_launch_input(
        &mut self,
        value: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.debug.pending_launch.as_mut() else {
            return;
        };
        let Some(input) = pending.queue.first().cloned() else {
            return;
        };
        pending.resolved.insert(input.id, value.to_string());
        pending.queue.remove(0);
        self.debug_prompt_next_launch_input(cx);
    }

    pub(crate) fn debug_submit_launch_pick(
        &mut self,
        option_index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.debug.pending_launch.as_mut() else {
            return;
        };
        let Some(input) = pending.queue.first().cloned() else {
            return;
        };
        let Some(option) = input.options.get(option_index).cloned() else {
            return;
        };
        pending.resolved.insert(input.id, option.value);
        pending.queue.remove(0);
        self.debug_prompt_next_launch_input(cx);
    }

    fn debug_execute_launch(
        &mut self,
        config: LaunchConfig,
        resolved_inputs: BTreeMap<String, String>,
        no_debug: bool,
        cx: &mut Context<Self>,
    ) {
        if !config.is_compound() && self.exthost_ready {
            let root = self.workspace.root.clone();
            let active_file = self.active_doc().and_then(|o| o.doc.path.clone());
            let substituted = resolve_launch_config(
                &config,
                root.as_deref(),
                active_file.as_deref(),
                &resolved_inputs,
            );
            let stage = ProviderResolveStage::Substituted {
                resolved_inputs: resolved_inputs.clone(),
                no_debug,
            };
            if self.debug_request_provider_resolution(
                substituted.raw.clone(),
                root,
                true,
                stage,
            ) {
                self.status_message =
                    Some(format!("Resolving debug configuration '{}'", config.name));
                cx.notify();
                return;
            }
        }
        self.debug_execute_launch_after_substitution(
            config,
            resolved_inputs,
            no_debug,
            cx,
        );
    }

    fn debug_execute_launch_after_substitution(
        &mut self,
        config: LaunchConfig,
        resolved_inputs: BTreeMap<String, String>,
        no_debug: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(task_template) = config
            .pre_launch_task
            .clone()
            .map(|task| task.trim().to_string())
            .filter(|task| !task.is_empty())
        {
            let root = self.workspace.root.clone();
            let active_file = self.active_doc().and_then(|o| o.doc.path.clone());
            let task_name = substitute_launch_vars_with_inputs(
                &task_template,
                root.as_deref(),
                active_file.as_deref(),
                &resolved_inputs,
            );
            self.debug.pending_prelaunch = Some(PendingPreLaunch {
                config,
                resolved_inputs,
                no_debug,
                task_name: task_name.clone(),
                waiting_exit: false,
                plan: None,
                provider_execution_id: None,
                active_task_name: task_name.clone(),
            });
            self.debug_prelaunch_start_task(&task_name, cx);
            return;
        }
        self.debug_start_launch_now(config, resolved_inputs, no_debug, cx);
    }

    fn debug_prelaunch_start_task(&mut self, task_name: &str, cx: &mut Context<Self>) {
        let root = self.workspace.root.clone();
        if let Some(root) = root.as_deref() {
            match resolve_task_plan_tree(root, task_name) {
                Ok(Some(plan)) => {
                    let state = TaskPlanState::from_plan(plan);
                    if state.is_done() {
                        self.status_message = Some(format!(
                            "Pre-launch task '{task_name}' completed"
                        ));
                        self.debug_prelaunch_task_succeeded(cx);
                        return;
                    }
                    if let Some(pending) = self.debug.pending_prelaunch.as_mut() {
                        pending.plan = Some(state);
                        pending.active_task_name = task_name.to_string();
                        pending.waiting_exit = false;
                    }
                    self.debug_prelaunch_drive(cx);
                    return;
                }
                Ok(None) => {}
                Err(error) => {
                    self.debug_prelaunch_task_failed(
                        format!("preLaunchTask '{task_name}' is invalid: {error}"),
                        cx,
                    );
                    return;
                }
            }
        }
        if let Some(host) = self.exthost.clone() {
            self.ext_request_counter += 1;
            let request_id = self.ext_request_counter;
            if host.execute_task_by_name(task_name, request_id) {
                self.debug.pending_prelaunch_task_request =
                    Some((request_id, task_name.to_string()));
                self.status_message = Some(format!("Running preLaunchTask '{task_name}'"));
                cx.notify();
                return;
            }
        }
        self.debug_prelaunch_task_failed(
            format!("preLaunchTask '{task_name}' not found"),
            cx,
        );
    }

    fn debug_prelaunch_drive(&mut self, cx: &mut Context<Self>) {
        let root = self.workspace.root.clone();
        let active_file = self.active_doc().and_then(|o| o.doc.path.clone());
        let Some(mut pending) = self.debug.pending_prelaunch.take() else {
            return;
        };
        let Some(mut plan) = pending.plan.take() else {
            self.debug.pending_prelaunch = Some(pending);
            return;
        };
        let inputs = pending.resolved_inputs.clone();
        let mut ready = Vec::new();
        plan.advance(&mut self.ext_request_counter, &mut ready);
        let mut failure: Option<String> = None;
        let mut running = Vec::new();
        for (execution_id, task) in ready {
            let label = task.label.clone();
            let Some(root) = root.as_deref() else {
                failure = Some(format!(
                    "preLaunchTask '{label}' requires a workspace folder"
                ));
                break;
            };
            let execution = self.debug_resolve_local_task(
                task,
                root,
                active_file.as_deref(),
                &inputs,
            );
            let background = execution.is_background;
            pending.active_task_name = label.clone();
            match self.start_extension_task(execution_id.clone(), execution, cx) {
                Ok(()) => {
                    if background {
                        plan.mark_exit(&execution_id);
                    } else {
                        running.push(label);
                    }
                }
                Err(error) => {
                    failure =
                        Some(format!("preLaunchTask '{label}' failed to start: {error}"));
                    break;
                }
            }
        }
        if let Some(message) = failure {
            let mut running_ids = Vec::new();
            plan.collect_running_ids(&mut running_ids);
            drop(pending);
            for execution_id in running_ids {
                self.terminate_task_execution(&execution_id, cx);
            }
            self.debug_prelaunch_task_failed(message, cx);
            return;
        }
        if plan.is_done() {
            pending.plan = Some(plan);
            self.debug.pending_prelaunch = Some(pending);
            self.debug_prelaunch_task_succeeded(cx);
            return;
        }
        if let Some(label) = running.first() {
            pending.active_task_name = label.clone();
        }
        pending.plan = Some(plan);
        if let Some(label) = running.first() {
            self.status_message = Some(format!("Running preLaunchTask '{label}'"));
        } else {
            self.status_message =
                Some(format!("Running preLaunchTask '{}'", pending.task_name));
        }
        self.debug.pending_prelaunch = Some(pending);
        cx.notify();
    }

    fn terminate_task_execution(&mut self, execution_id: &str, cx: &mut Context<Self>) {
        if self.task_execution_id.as_deref() == Some(execution_id)
            || self
                .task_terminals
                .iter()
                .any(|terminal| terminal.execution_id == execution_id)
        {
            self.on_task_terminate(execution_id, cx);
        }
    }

    fn debug_resolve_local_task(
        &self,
        task: TaskDefinition,
        root: &Path,
        active_file: Option<&Path>,
        inputs: &BTreeMap<String, String>,
    ) -> crate::services::exthost::ExtTaskExecution {
        let sub = |text: &str| {
            substitute_launch_vars_with_inputs(text, Some(root), active_file, inputs)
        };
        let command = task.command.as_deref().map(sub);
        let process = if task.kind == "process" {
            command.clone()
        } else {
            None
        };
        let shell_command_line = if task.kind == "shell"
            && task.args.is_empty()
            && task.command_line.is_none()
        {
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
        crate::services::exthost::ExtTaskExecution {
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
            problem_matchers: Vec::new(),
            problem_matcher_defs: Vec::new(),
        }
    }

    pub(crate) fn debug_prelaunch_task_succeeded(&mut self, cx: &mut Context<Self>) {
        self.debug.pending_prelaunch_task_request = None;
        let Some(pending) = self.debug.pending_prelaunch.take() else {
            return;
        };
        self.status_message =
            Some(format!("Pre-launch task '{}' completed", pending.task_name));
        self.debug_start_launch_now(
            pending.config,
            pending.resolved_inputs,
            pending.no_debug,
            cx,
        );
    }

    pub(crate) fn debug_prelaunch_task_failed(&mut self, message: String, cx: &mut Context<Self>) {
        self.debug.pending_prelaunch = None;
        self.debug.pending_prelaunch_task_request = None;
        self.debug_show_launch_error(message, cx);
    }

    pub(crate) fn debug_prelaunch_task_lookup_result(
        &mut self,
        request_id: i64,
        ok: bool,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let matches = self
            .debug
            .pending_prelaunch_task_request
            .as_ref()
            .is_some_and(|(id, _)| *id == request_id);
        if !matches {
            return;
        }
        self.debug.pending_prelaunch_task_request = None;
        if !ok {
            let task_name = self
                .debug
                .pending_prelaunch
                .as_ref()
                .map(|pending| pending.task_name.clone())
                .unwrap_or_default();
            let detail = error.unwrap_or_else(|| "task failed to start".into());
            self.debug_prelaunch_task_failed(
                format!("preLaunchTask '{task_name}' failed: {detail}"),
                cx,
            );
        }
    }

    pub(crate) fn debug_prelaunch_task_exited(
        &mut self,
        execution_id: &str,
        exit_code: Option<i32>,
        cx: &mut Context<Self>,
    ) {
        let Some(mut pending) = self.debug.pending_prelaunch.take() else {
            return;
        };
        if let Some(mut plan) = pending.plan.take() {
            let Some(label) = plan.mark_exit(execution_id) else {
                pending.plan = Some(plan);
                self.debug.pending_prelaunch = Some(pending);
                return;
            };
            if exit_code != Some(0) {
                let code = exit_code.unwrap_or(-1);
                let mut running_ids = Vec::new();
                plan.collect_running_ids(&mut running_ids);
                drop(pending);
                for running_id in running_ids {
                    self.terminate_task_execution(&running_id, cx);
                }
                self.debug_prelaunch_task_failed(
                    format!("preLaunchTask '{label}' exited with code {code}"),
                    cx,
                );
                return;
            }
            pending.active_task_name = label;
            pending.plan = Some(plan);
            self.debug.pending_prelaunch = Some(pending);
            self.debug_prelaunch_drive(cx);
            return;
        }
        if !pending.waiting_exit
            || pending
                .provider_execution_id
                .as_deref()
                .is_some_and(|expected| expected != execution_id)
        {
            self.debug.pending_prelaunch = Some(pending);
            return;
        }
        let active_task = pending.active_task_name.clone();
        pending.waiting_exit = false;
        self.debug.pending_prelaunch = Some(pending);
        match exit_code {
            Some(0) => self.debug_prelaunch_task_succeeded(cx),
            other => {
                let code = other.unwrap_or(-1);
                self.debug_prelaunch_task_failed(
                    format!("preLaunchTask '{active_task}' exited with code {code}"),
                    cx,
                );
            }
        }
    }

    fn debug_start_launch_now(
        &mut self,
        config: LaunchConfig,
        resolved_inputs: BTreeMap<String, String>,
        no_debug: bool,
        cx: &mut Context<Self>,
    ) {
        let root = self.workspace.root.clone();
        let active_file = self.active_doc().and_then(|o| o.doc.path.clone());
        if config.is_compound() {
            let mut members = Vec::new();
            for name in &config.compound {
                let Some(member) = self
                    .debug
                    .configs
                    .iter()
                    .find(|cfg| cfg.name == *name && !cfg.is_compound())
                    .cloned()
                else {
                    self.debug_show_launch_error(
                        format!(
                            "Compound '{}' references unknown configuration '{}'",
                            config.name, name
                        ),
                        cx,
                    );
                    return;
                };
                members.push(resolve_launch_config(
                    &member,
                    root.as_deref(),
                    active_file.as_deref(),
                    &resolved_inputs,
                ));
            }
            if members.is_empty() {
                self.debug_show_launch_error(
                    format!("Compound '{}' has no configurations", config.name),
                    cx,
                );
                return;
            }
            let primary = members.remove(0);
            let display_name = config.name.clone();
            let stop_all = config.stop_all;
            self.debug_start_primary(
                primary,
                no_debug,
                Some(display_name),
                members,
                stop_all,
                cx,
            );
        } else {
            let resolved = resolve_launch_config(
                &config,
                root.as_deref(),
                active_file.as_deref(),
                &resolved_inputs,
            );
            self.debug_start_primary(resolved, no_debug, None, Vec::new(), false, cx);
        }
    }

    fn debug_request_descriptor(
        &mut self,
        config: LaunchConfig,
        no_debug: bool,
        display_name: Option<String>,
        is_primary: bool,
        remaining: Vec<LaunchConfig>,
        stop_all: bool,
    ) -> bool {
        if !self.exthost_ready {
            return false;
        }
        let Some(host) = self.exthost.clone() else {
            return false;
        };
        self.ext_request_counter += 1;
        let request_id = self.ext_request_counter;
        let session = ExtDebugSession {
            id: format!("bucode-debug-{}", request_id),
            debug_type: config.kind.clone(),
            name: config.name.clone(),
            configuration: config.raw.clone(),
            workspace_folder: self.workspace.root.clone(),
        };
        let executable = self.debug_descriptor_executable(&config);
        host.send(ExtHostMessage::DebugAdapterDescriptor {
            id: request_id,
            session,
            executable,
        });
        self.debug.pending_descriptor = Some(PendingDescriptorLaunch {
            request_id,
            config,
            no_debug,
            display_name,
            is_primary,
            remaining,
            stop_all,
            ext_start_request: None,
        });
        true
    }

    fn debug_descriptor_executable(&self, config: &LaunchConfig) -> Option<Value> {
        let spec = self.debug_fallback_adapter_spec(config)?;
        let mut obj = json!({
            "command": spec.command.first()?,
            "args": spec.command.get(1..).unwrap_or(&[]),
        });
        let mut options = serde_json::Map::new();
        if let Some(cwd) = spec.cwd {
            options.insert(
                "cwd".into(),
                Value::String(cwd.to_string_lossy().into_owned()),
            );
        }
        if !spec.env.is_empty() {
            let env: serde_json::Map<String, Value> = spec
                .env
                .into_iter()
                .map(|(key, value)| (key, Value::String(value)))
                .collect();
            options.insert("env".into(), Value::Object(env));
        }
        if !options.is_empty() {
            obj["options"] = Value::Object(options);
        }
        Some(obj)
    }

    fn debug_parse_descriptor_spec(
        &self,
        config: &LaunchConfig,
        descriptor: &Value,
    ) -> Result<DapSpec, String> {
        let obj = descriptor
            .as_object()
            .ok_or_else(|| "Debug adapter descriptor must be an object".to_string())?;
        let kind = obj
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("executable");
        if kind == "server" {
            let port = obj
                .get("port")
                .and_then(Value::as_u64)
                .filter(|port| *port > 0 && *port <= u16::MAX as u64)
                .ok_or_else(|| {
                    "DebugAdapterServer descriptor requires a valid port".to_string()
                })? as u16;
            let host = obj
                .get("host")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|host| !host.is_empty())
                .unwrap_or("127.0.0.1")
                .to_string();
            return Ok(DapSpec {
                command: Vec::new(),
                cwd: None,
                env: Vec::new(),
                env_remove: Vec::new(),
                server: Some((host, port)),
            });
        }
        if kind != "executable" {
            return Err(format!("Unsupported debug adapter descriptor kind '{kind}'"));
        }
        let raw_command = obj
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|command| !command.is_empty())
            .ok_or_else(|| "Debug adapter executable descriptor is missing a command".to_string())?;
        let root = self.workspace.root.clone();
        let active_file = self.active_doc().and_then(|o| o.doc.path.clone());
        let sub = |text: &str| {
            substitute_launch_vars(text, root.as_deref(), active_file.as_deref())
        };
        let mut command = vec![sub(raw_command)];
        if let Some(args) = obj.get("args").and_then(Value::as_array) {
            for arg in args {
                command.push(match arg {
                    Value::String(text) => sub(text),
                    other => other.to_string(),
                });
            }
        }
        let cwd = obj
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
            .map(|cwd| {
                let path = PathBuf::from(sub(cwd));
                if path.is_absolute() {
                    path
                } else if let Some(root) = &root {
                    root.join(path)
                } else {
                    path
                }
            })
            .or_else(|| root.clone());
        let mut env: BTreeMap<String, String> = config.env.clone();
        let mut env_remove: Vec<String> = Vec::new();
        if let Some(map) = obj.get("env").and_then(Value::as_object) {
            for (key, value) in map {
                match value {
                    Value::String(text) => {
                        env.insert(key.clone(), sub(text));
                        env_remove.retain(|removed| removed != key);
                    }
                    Value::Null => {
                        env.remove(key);
                        if !env_remove.contains(key) {
                            env_remove.push(key.clone());
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(DapSpec {
            command,
            cwd,
            env: env.into_iter().collect(),
            env_remove,
            server: None,
        })
    }

    pub(crate) fn debug_adapter_descriptor_result(
        &mut self,
        request_id: i64,
        descriptor: Option<Value>,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.debug.pending_descriptor.take() else {
            return;
        };
        if pending.request_id != request_id {
            self.debug.pending_descriptor = Some(pending);
            return;
        }
        let spec = if let Some(error) = error {
            Err(format!("Debug adapter descriptor factory failed: {error}"))
        } else if let Some(descriptor) = descriptor {
            self.debug_parse_descriptor_spec(&pending.config, &descriptor)
        } else {
            self.debug_adapter_spec(&pending.config)
        };
        let spec = match spec {
            Ok(spec) => spec,
            Err(message) => {
                if pending.is_primary {
                    self.debug_show_launch_error(message.clone(), cx);
                    if let Some(request_id) = pending.ext_start_request {
                        self.sync_exthost_debug();
                        self.send_debug_ack(request_id, false, Some(message), None);
                    }
                } else {
                    let message = format!("[{}] {message}", pending.config.name);
                    self.debug.push_output(&message);
                    self.status_message = Some(message);
                    if !pending.remaining.is_empty() {
                        self.debug_start_compound_children(
                            pending.remaining,
                            pending.no_debug,
                            cx,
                        );
                    }
                    cx.notify();
                }
                return;
            }
        };
        if pending.is_primary {
            let started = self.start_single_session_with_spec(
                pending.config,
                pending.no_debug,
                pending.display_name,
                spec,
                cx,
            );
            if let Some(request_id) = pending.ext_start_request {
                self.sync_exthost_debug();
                if started {
                    self.send_debug_ack(request_id, true, None, None);
                } else {
                    self.send_debug_ack(
                        request_id,
                        false,
                        self.status_message.clone(),
                        None,
                    );
                }
            }
            if started {
                self.debug.compound_stop_all = pending.stop_all;
                if !pending.remaining.is_empty() {
                    self.debug_start_compound_children(
                        pending.remaining,
                        pending.no_debug,
                        cx,
                    );
                }
            }
        } else {
            if let Err(message) = self.start_compound_child_with_spec(
                pending.config,
                pending.no_debug,
                spec,
                cx,
            ) {
                self.debug.push_output(&message);
                self.status_message = Some(message);
            }
            if !pending.remaining.is_empty() {
                self.debug_start_compound_children(
                    pending.remaining,
                    pending.no_debug,
                    cx,
                );
            }
        }
        cx.notify();
    }

    fn debug_start_primary(
        &mut self,
        config: LaunchConfig,
        no_debug: bool,
        display_name: Option<String>,
        remaining: Vec<LaunchConfig>,
        stop_all: bool,
        cx: &mut Context<Self>,
    ) {
        if self.exthost_ready
            && self.debug_request_descriptor(
                config.clone(),
                no_debug,
                display_name.clone(),
                true,
                remaining.clone(),
                stop_all,
            )
        {
            self.status_message =
                Some(format!("Resolving debug adapter for '{}'", config.name));
            cx.notify();
            return;
        }
        match self.debug_adapter_spec(&config) {
            Ok(spec) => {
                if self.start_single_session_with_spec(
                    config,
                    no_debug,
                    display_name,
                    spec,
                    cx,
                ) {
                    self.debug.compound_stop_all = stop_all;
                    if !remaining.is_empty() {
                        self.debug_start_compound_children(remaining, no_debug, cx);
                    }
                }
            }
            Err(message) => {
                self.debug.status = DebugStatus::Idle;
                self.debug.no_debug = no_debug;
                self.debug.session_name = None;
                self.debug.session_type = None;
                self.debug.clear_session();
                self.debug.push_output(&message);
                self.status_message = Some(message);
                self.sidebar = SidebarView::Run;
                self.sidebar_visible = true;
                cx.notify();
            }
        }
    }

    fn debug_start_compound_children(
        &mut self,
        mut members: Vec<LaunchConfig>,
        no_debug: bool,
        cx: &mut Context<Self>,
    ) {
        while !members.is_empty() {
            let first = members.remove(0);
            if self.exthost_ready
                && self.debug_request_descriptor(
                    first.clone(),
                    no_debug,
                    None,
                    false,
                    members.clone(),
                    false,
                )
            {
                self.status_message =
                    Some(format!("Resolving debug adapter for '{}'", first.name));
                cx.notify();
                return;
            }
            match self.debug_adapter_spec(&first) {
                Ok(spec) => {
                    if let Err(message) = self.start_compound_child_with_spec(
                        first,
                        no_debug,
                        spec,
                        cx,
                    ) {
                        self.debug.push_output(&message);
                        self.status_message = Some(message);
                    }
                }
                Err(message) => {
                    let message = format!("[{}] {message}", first.name);
                    self.debug.push_output(&message);
                    self.status_message = Some(message);
                }
            }
        }
    }

    fn debug_fallback_adapter_spec(&self, config: &LaunchConfig) -> Option<DapSpec> {
        let command = if !config.adapter_command.is_empty() {
            config.adapter_command.clone()
        } else if let Some(cmd) = self
            .settings
            .debug_adapters
            .get(&config.kind)
            .filter(|cmd| !cmd.is_empty())
        {
            cmd.clone()
        } else {
            infer_adapter_command(&config.kind).ok()?
        };
        let root = self.workspace.root.clone();
        let active_file = self.active_doc().and_then(|o| o.doc.path.clone());
        let command = command
            .into_iter()
            .map(|part| {
                substitute_launch_vars(&part, root.as_deref(), active_file.as_deref())
            })
            .collect();
        let cwd = config
            .cwd
            .as_ref()
            .map(|c| {
                let p = PathBuf::from(c);
                if p.is_absolute() {
                    p
                } else if let Some(root) = &root {
                    root.join(p)
                } else {
                    p
                }
            })
            .or_else(|| root.clone());
        let env = config
            .env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        Some(DapSpec {
            command,
            cwd,
            env,
            env_remove: Vec::new(),
            server: None,
        })
    }

    fn debug_adapter_spec(&self, config: &LaunchConfig) -> Result<DapSpec, String> {
        self.debug_fallback_adapter_spec(config).ok_or_else(|| {
            format!(
                "No debug adapter for type '{}'. Add \"debugAdapterCommand\" to the launch configuration or \"bucode.debugAdapters\" to settings.json.",
                config.kind
            )
        })
    }

    fn debug_initialize_args(kind: &str) -> Value {
        json!({
            "clientID": "bucode",
            "clientName": "bucode",
            "adapterID": kind,
            "locale": "en-US",
            "linesStartAt1": true,
            "columnsStartAt1": true,
            "pathFormat": "path",
            "supportsRunInTerminalRequest": true,
            "supportsStartDebuggingRequest": true,
            "supportsMemoryReferences": false,
            "supportsVariableType": true,
            "supportsVariablePaging": true,
            "supportsProgressReporting": false,
            "supportsInvalidatedEvent": false,
        })
    }

    fn start_single_session_with_spec(
        &mut self,
        config: LaunchConfig,
        no_debug: bool,
        display_name: Option<String>,
        spec: DapSpec,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(old) = self.debug.client.take() {
            old.shutdown();
        }
        self.debug.generation += 1;
        let generation = self.debug.generation;
        self.debug.clear_session();
        self.debug.breakpoints.reset_hits();
        self.debug.status = DebugStatus::Starting;
        self.debug.active_config = Some(config.clone());
        self.debug.session_name =
            Some(display_name.unwrap_or_else(|| config.name.clone()));
        self.debug.session_type = Some(config.kind.clone());
        self.debug.no_debug = no_debug;
        self.debug.output.clear();
        self.debug.console_partial = false;
        self.sidebar = SidebarView::Run;
        self.sidebar_visible = true;
        self.focus = FocusArea::Explorer;
        self.panel_visible = true;
        self.panel_tab = PanelTab::DebugConsole;

        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let callback: DapCallback = Arc::new(move |event| {
            let sender = sender.clone();
            sender.send(move |app| {
                weak.update(app, |wb, cx| {
                    wb.on_dap_event(generation, event, cx);
                    cx.notify();
                });
            });
        });
        match DapClient::start(&spec, callback) {
            Ok(client) => {
                self.debug.client = Some(client.clone());
                self.debug.push_output(&format!(
                    "Debug adapter '{}' started for {}",
                    config.kind, config.name
                ));
                let init_args = Self::debug_initialize_args(&config.kind);
                let seq = client.request("initialize", init_args);
                self.debug.pending.insert(seq, DapPending::Initialize);
                self.debug.initialized_sent = false;
                self.status_message = Some(format!(
                    "Launching {}",
                    self.debug
                        .session_name
                        .clone()
                        .unwrap_or_else(|| config.name.clone())
                ));
                cx.notify();
                true
            }
            Err(e) => {
                self.debug.status = DebugStatus::Idle;
                self.debug.session_name = None;
                self.debug.session_type = None;
                self.debug.clear_session();
                self.debug.push_output(&format!("Debug adapter error: {e}"));
                self.status_message = Some(format!("Debug adapter failed: {e}"));
                cx.notify();
                false
            }
        }
    }

    fn start_compound_child(
        &mut self,
        config: LaunchConfig,
        no_debug: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let spec = self
            .debug_adapter_spec(&config)
            .map_err(|msg| format!("[{}] {msg}", config.name))?;
        self.start_compound_child_with_spec(config, no_debug, spec, cx)
    }

    fn start_compound_child_with_spec(
        &mut self,
        config: LaunchConfig,
        no_debug: bool,
        spec: DapSpec,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.debug.next_child_generation = self.debug.next_child_generation.wrapping_add(1);
        let child_generation =
            COMPOUND_GENERATION_BIT | self.debug.next_child_generation;
        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let callback: DapCallback = Arc::new(move |event| {
            let sender = sender.clone();
            sender.send(move |app| {
                weak.update(app, |wb, cx| {
                    wb.on_dap_event(child_generation, event, cx);
                    cx.notify();
                });
            });
        });
        match DapClient::start(&spec, callback) {
            Ok(client) => {
                let init_args = Self::debug_initialize_args(&config.kind);
                let seq = client.request("initialize", init_args);
                let mut pending = HashMap::new();
                pending.insert(seq, DapPending::Initialize);
                let name = config.name.clone();
                let kind = config.kind.clone();
                self.debug.compound_children.push(CompoundChild {
                    name: name.clone(),
                    kind: kind.clone(),
                    status: DebugStatus::Starting,
                    config,
                    no_debug,
                    threads: Vec::new(),
                    stack: Vec::new(),
                    selected_frame: None,
                    scopes: Vec::new(),
                    variables: HashMap::new(),
                    stop_reason: None,
                    active_thread: None,
                    expanded_vars: HashSet::new(),
                    variable_paging: HashMap::new(),
                    client,
                    generation: child_generation,
                    pending,
                    pending_set_variables: HashMap::new(),
                    pending_data_breakpoint_requests: HashMap::new(),
                    initialized_sent: false,
                    launch_sent: false,
                    config_done_sent: false,
                    supports_config_done: false,
                });
                self.debug.push_output(&format!(
                    "Debug adapter '{}' started for {} (compound)",
                    kind, name
                ));
                self.debug_autosave();
                cx.notify();
                Ok(())
            }
            Err(e) => Err(format!(
                "[{}] Debug adapter error: {e}",
                config.name
            )),
        }
    }

    fn debug_evaluate_watches(&mut self) {
        let (client, frame_id, child_index) = if let Some(index) = self.debug.selected_session {
            let Some(child) = self.debug.compound_children.get(index) else {
                return;
            };
            if child.status != DebugStatus::Paused {
                return;
            }
            (
                child.client.clone(),
                child.selected_frame,
                Some(index),
            )
        } else {
            if !self.debug.is_paused() {
                return;
            }
            let Some(client) = self.debug.client.clone() else {
                return;
            };
            (client, self.debug.selected_frame, None)
        };
        let entries: Vec<(usize, String)> = self
            .debug
            .watch
            .iter()
            .enumerate()
            .map(|(i, entry)| (i, entry.expression.clone()))
            .collect();
        for (index, expression) in entries {
            let mut args = json!({
                "expression": expression,
                "context": "watch",
            });
            if let Some(frame_id) = frame_id {
                args["frameId"] = json!(frame_id);
            }
            let seq = client.request("evaluate", args);
            if let Some(child_index) = child_index {
                if let Some(child) = self.debug.compound_children.get_mut(child_index) {
                    child
                        .pending
                        .insert(seq, DapPending::EvaluateWatch(index));
                }
            } else {
                self.debug
                    .pending
                    .insert(seq, DapPending::EvaluateWatch(index));
            }
        }
    }

    fn debug_reveal_frame(&mut self, frame: &DapStackFrame) {
        let Some(path) = frame.source.clone() else {
            return;
        };
        let target = normalize_debug_path(&path);
        let is_open = self.docs.iter().any(|open| {
            open.doc
                .path
                .as_deref()
                .is_some_and(|p| normalize_debug_path(p) == target)
        });
        if !is_open && path.is_file() {
            self.load_file(&path);
        }
        if let Some(idx) = self.docs.iter().position(|open| {
            open.doc
                .path
                .as_deref()
                .is_some_and(|p| normalize_debug_path(p) == target)
        }) {
            if self.active != Some(idx) {
                self.load_file(&path);
            }
            if let Some(idx) = self.active {
                if self.docs[idx]
                    .doc
                    .path
                    .as_deref()
                    .is_some_and(|p| normalize_debug_path(p) == target)
                {
                    let doc = &mut self.docs[idx].doc;
                    let line = frame.line.min(doc.line_count().saturating_sub(1));
                    let col = frame.column.min(doc.line_len(line));
                    doc.set_cursor(Position::new(line, col), false);
                    self.ensure_cursor_visible();
                }
            }
        }
    }

    fn debug_select_frame_state(&mut self, frame_id: i64) {
        let frame = self.debug.stack.iter().find(|f| f.id == frame_id).cloned();
        self.debug.scopes.clear();
        self.debug.variables.clear();
        self.debug.reset_watch_results();
        if let Some(frame) = frame {
            self.debug_reveal_frame(&frame);
        }
        if let Some(client) = self.debug.client.clone() {
            let seq = client.request("scopes", json!({ "frameId": frame_id }));
            self.debug.pending.insert(seq, DapPending::Scopes);
        }
        self.debug_evaluate_watches();
        self.debug_autosave();
    }

    fn breakpoint_for_stop(
        &self,
        frame: &DapStackFrame,
    ) -> Option<crate::model::debug::Breakpoint> {
        if self.debug.stop_reason.as_deref() != Some("breakpoint") {
            return None;
        }
        if let Some(path) = frame.source.as_deref() {
            let column = frame.column.saturating_sub(1);
            if let Some(bp) = self
                .debug
                .breakpoints
                .at_position(path, frame.line, Some(column))
            {
                if bp.enabled {
                    return Some(bp);
                }
            }
        }
        for id in &self.debug.stop_hit_ids {
            if let Some(bp) = self.debug.breakpoints.by_dap_id(*id) {
                if bp.enabled {
                    return Some(bp);
                }
            }
        }
        None
    }

    fn breakpoint_needs_check(bp: &crate::model::debug::Breakpoint) -> bool {
        bp.condition
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || bp
                .hit_condition
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || bp
                .log_message
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
    }

    fn begin_breakpoint_check(
        &mut self,
        bp: crate::model::debug::Breakpoint,
        frame: &DapStackFrame,
        thread_id: i64,
    ) {
        let condition = bp.condition.filter(|s| !s.trim().is_empty());
        let hit_condition = bp.hit_condition.filter(|s| !s.trim().is_empty());
        let log_message = bp.log_message.filter(|s| !s.trim().is_empty());
        let hits =
            self.debug
                .breakpoints
                .record_hit_at(&bp.path, bp.line, bp.column);
        self.debug.pending_bp_check = Some(PendingBreakpointCheck {
            frame_id: frame.id,
            thread_id,
            condition: condition.clone(),
            hit_condition,
            log_message,
            log_parts: Vec::new(),
            log_index: 0,
            log_output: String::new(),
            hits,
        });
        if let Some(condition) = condition {
            if let Some(client) = self.debug.client.clone() {
                let seq = client.request(
                    "evaluate",
                    json!({
                        "expression": condition,
                        "frameId": frame.id,
                        "context": "watch",
                    }),
                );
                self.debug.pending.insert(seq, DapPending::EvaluateBpCondition);
            } else {
                self.ignore_breakpoint_stop(thread_id);
            }
            return;
        }
        self.advance_breakpoint_check();
    }

    fn advance_breakpoint_check(&mut self) {
        let Some((frame_id, thread_id)) = self
            .debug
            .pending_bp_check
            .as_ref()
            .map(|check| (check.frame_id, check.thread_id))
        else {
            return;
        };
        let hit_failed = self.debug.pending_bp_check.as_ref().is_some_and(|check| {
            check
                .hit_condition
                .as_deref()
                .is_some_and(|spec| !hit_condition_met(spec, check.hits))
        });
        if hit_failed {
            self.ignore_breakpoint_stop(thread_id);
            return;
        }
        if let Some(check) = self.debug.pending_bp_check.as_mut() {
            check.hit_condition = None;
        }
        let log_template = self
            .debug
            .pending_bp_check
            .as_mut()
            .and_then(|check| check.log_message.take());
        let has_log = log_template.is_some()
            || self
                .debug
                .pending_bp_check
                .as_ref()
                .is_some_and(|check| !check.log_parts.is_empty());
        if has_log {
            if let Some(template) = log_template {
                let parts = parse_bp_log_template(&template);
                if let Some(check) = self.debug.pending_bp_check.as_mut() {
                    check.log_parts = parts;
                    check.log_index = 0;
                    check.log_output.clear();
                }
            }
            loop {
                let mut next_expr = None;
                let mut done = false;
                if let Some(check) = self.debug.pending_bp_check.as_mut() {
                    while check.log_index < check.log_parts.len() {
                        match &check.log_parts[check.log_index] {
                            BpLogPart::Literal(text) => {
                                let text = text.clone();
                                check.log_output.push_str(&text);
                                check.log_index += 1;
                            }
                            BpLogPart::Expr(expr) => {
                                next_expr = Some(expr.clone());
                                break;
                            }
                        }
                    }
                    if check.log_index >= check.log_parts.len() {
                        done = true;
                    }
                } else {
                    return;
                }
                if let Some(expr) = next_expr {
                    if let Some(client) = self.debug.client.clone() {
                        let seq = client.request(
                            "evaluate",
                            json!({
                                "expression": expr,
                                "frameId": frame_id,
                                "context": "watch",
                            }),
                        );
                        self.debug.pending.insert(seq, DapPending::EvaluateBpLog);
                        return;
                    }
                    if let Some(check) = self.debug.pending_bp_check.as_mut() {
                        check.log_output.push_str("<no-client>");
                        check.log_index += 1;
                    }
                    continue;
                }
                if done {
                    break;
                }
            }
            let output = self
                .debug
                .pending_bp_check
                .as_ref()
                .map(|check| check.log_output.clone())
                .unwrap_or_default();
            if !output.is_empty() {
                self.debug.push_output(&output);
            }
            self.ignore_breakpoint_stop(thread_id);
            return;
        }
        self.debug.pending_bp_check = None;
        self.debug_select_frame_state(frame_id);
    }

    fn ignore_breakpoint_stop(&mut self, thread_id: i64) {
        self.debug.pending_bp_check = None;
        self.debug.stop_hit_ids.clear();
        self.debug.status = DebugStatus::Running;
        self.debug.stop_reason = None;
        self.debug.clear_frames();
        self.status_message = None;
        if let Some(client) = self.debug.client.clone() {
            let seq = client.request(
                "continue",
                json!({ "threadId": thread_id, "singleThread": false }),
            );
            self.debug.pending.insert(seq, DapPending::Continue);
        }
    }

    fn debug_tracker_session_id(&self) -> String {
        format!("bucode-debug-{}", self.debug.session_generation())
    }

    fn debug_tracker_message(&self, outgoing: bool, message: &Value) {
        if !self.exthost_ready {
            return;
        }
        let Some(host) = &self.exthost else {
            return;
        };
        host.send(ExtHostMessage::DebugTrackerMessage {
            session_id: self.debug_tracker_session_id(),
            direction: if outgoing { "toAdapter" } else { "fromAdapter" }.to_string(),
            message: message.clone(),
        });
    }

    fn debug_tracker_exit(&self, code: Option<i32>, session_id: String) {
        if !self.exthost_ready {
            return;
        }
        if let Some(host) = &self.exthost {
            host.send(ExtHostMessage::DebugTrackerExit { session_id, code });
        }
    }

    fn debug_forward_custom_event(&self, event: &str, body: &Value) {
        if !self.exthost_ready {
            return;
        }
        let Some(host) = &self.exthost else {
            return;
        };
        host.send(ExtHostMessage::DebugCustomEvent {
            session_id: self.debug_tracker_session_id(),
            event: event.to_string(),
            body: body.clone(),
        });
    }

    pub(crate) fn on_dap_event(
        &mut self,
        generation: u64,
        event: DapEvent,
        cx: &mut Context<Self>,
    ) {
        if generation != self.debug.generation {
            if generation & COMPOUND_GENERATION_BIT != 0 {
                self.on_compound_dap_event(generation, event, cx);
            }
            return;
        }
        match event {
            DapEvent::Protocol { outgoing, message } => {
                self.debug_tracker_message(outgoing, &message);
            }
            DapEvent::Log(line) => {
                if self.debug.is_active() {
                    self.debug.push_output(&line);
                }
            }
            DapEvent::Exited { code } => {
                if self.debug.is_active() {
                    let session_id = self.debug_tracker_session_id();
                    self.debug_tracker_exit(code, session_id);
                    if let Some(code) = code {
                        self.debug.push_output(&format!("[adapter exited with code {code}]"));
                    }
                    self.debug.status = DebugStatus::Terminated;
                    self.debug.clear_frames();
                    if let Some(client) = self.debug.client.take() {
                        client.shutdown();
                    }
                }
            }
            DapEvent::Response(resp) => {
                let pending_path = self.debug.pending_breakpoints.remove(&resp.request_seq);
                let pending_set_variable = self.debug.pending_set_variables.remove(&resp.request_seq);
                let pending = self
                    .debug
                    .pending
                    .remove(&resp.request_seq)
                    .unwrap_or(DapPending::Ignore);
                if !resp.success {
                    let msg = resp
                        .message
                        .clone()
                        .unwrap_or_else(|| "request failed".to_string());
                    if !matches!(pending, DapPending::Completions(_)) {
                        self.debug
                            .push_output(&format!("[{}] error: {msg}", resp.command));
                    }
                    match pending {
                        DapPending::Completions(token) => {
                            if token == self.debug.console_completion_token {
                                self.debug.console_completions = None;
                            }
                        }
                        DapPending::EvaluateWatch(index) => {
                            if let Some(entry) = self.debug.watch.get_mut(index) {
                                entry.value = Some(msg);
                                entry.error = true;
                                entry.variables_reference = 0;
                                entry.indexed_variables = None;
                                entry.named_variables = None;
                            }
                        }
                        DapPending::VariablesPage(reference, _, _) => {
                            if let Some(paging) = self.debug.variable_paging.get_mut(&reference) {
                                paging.loading = false;
                            }
                        }
                        DapPending::EvaluateConsole => {
                            self.debug.push_output(&format!("< {msg}"));
                        }
                        DapPending::EvaluateBpCondition => {
                            self.debug
                                .push_output(&format!("[breakpoint] condition error: {msg}"));
                            if let Some(thread_id) = self
                                .debug
                                .pending_bp_check
                                .as_ref()
                                .map(|check| check.thread_id)
                            {
                                self.ignore_breakpoint_stop(thread_id);
                            }
                        }
                        DapPending::EvaluateBpLog => {
                            if let Some(check) = self.debug.pending_bp_check.as_mut() {
                                check.log_output.push_str(&format!("<error: {msg}>"));
                                check.log_index += 1;
                            }
                            self.advance_breakpoint_check();
                        }
                        DapPending::SetVariable => {
                            self.status_message =
                                Some(format!("Set variable failed: {msg}"));
                            self.debug
                                .push_output(&format!("[setVariable] error: {msg}"));
                        }
                        DapPending::Initialize
                        | DapPending::Launch
                        | DapPending::ConfigurationDone => {
                            self.debug.status = DebugStatus::Terminated;
                            self.debug.clear_frames();
                            if let Some(client) = self.debug.client.take() {
                                client.shutdown();
                            }
                            self.status_message = Some(format!("Debug adapter error: {msg}"));
                        }
                        DapPending::Continue
                        | DapPending::Next
                        | DapPending::StepIn
                        | DapPending::StepOut
                        | DapPending::Pause => {
                            self.debug.push_output(&format!("< {msg}"));
                            self.status_message = Some(msg);
                        }
                        _ => {}
                    }
                    return;
                }
                if let Some(path) = pending_path.as_deref() {
                    self.debug_apply_breakpoint_response(path, &resp.body);
                }
                match pending {
                    DapPending::Initialize => {
                        if let Some(supported) = resp
                            .body
                            .get("supportsConfigurationDoneRequest")
                            .and_then(|v| v.as_bool())
                        {
                            self.debug.supports_config_done = supported;
                        } else {
                            // Most adapters implement configurationDone even
                            // if the capability is omitted.
                            self.debug.supports_config_done = true;
                        }
                        self.debug.supports_completions_request = resp
                            .body
                            .get("supportsCompletionsRequest")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let triggers: Vec<String> = resp
                            .body
                            .get("completionTriggerCharacters")
                            .and_then(Value::as_array)
                            .map(|chars| {
                                chars
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string)
                                    .collect()
                            })
                            .unwrap_or_default();
                        self.debug.console_completion_triggers = if triggers.is_empty() {
                            vec![".".to_string()]
                        } else {
                            triggers
                        };
                        self.debug.supports_function_breakpoints = resp
                            .body
                            .get("supportsFunctionBreakpoints")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        self.debug.supports_data_breakpoints = resp
                            .body
                            .get("supportsDataBreakpoints")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        if let Some(items) = resp
                            .body
                            .get("exceptionBreakpointFilters")
                            .and_then(Value::as_array)
                        {
                            let previous: HashMap<String, bool> = self
                                .debug
                                .exception_filters
                                .iter()
                                .map(|filter| (filter.id.clone(), filter.selected))
                                .collect();
                            let mut filters = Vec::new();
                            for item in items {
                                let Some(id) = item
                                    .get("filter")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|id| !id.is_empty())
                                else {
                                    continue;
                                };
                                let label = item
                                    .get("label")
                                    .and_then(Value::as_str)
                                    .filter(|label| !label.is_empty())
                                    .unwrap_or(id)
                                    .to_string();
                                let default = item
                                    .get("default")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                let selected =
                                    previous.get(id).copied().unwrap_or(default);
                                filters.push(ExceptionFilter {
                                    id: id.to_string(),
                                    label,
                                    default,
                                    selected,
                                    supports_condition: item
                                        .get("supportsCondition")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false),
                                    condition_description: item
                                        .get("conditionDescription")
                                        .and_then(Value::as_str)
                                        .map(str::to_string),
                                });
                            }
                            self.debug.exception_filters = filters;
                        }
                        if let Some(config) = self.debug.active_config.clone() {
                            if !self.debug.launch_sent {
                                self.debug_send_launch(&config);
                            }
                        }
                    }
                    DapPending::Launch => {
                        if self.debug.status == DebugStatus::Starting {
                            self.debug.status = DebugStatus::Running;
                            self.status_message = None;
                        }
                        if let Some(client) = self.debug.client.clone() {
                            let seq = client.request("threads", Value::Null);
                            self.debug.pending.insert(seq, DapPending::Threads);
                        }
                    }
                    DapPending::ConfigurationDone => {
                        if self.debug.status == DebugStatus::Starting {
                            self.debug.status = DebugStatus::Running;
                        }
                    }
                    DapPending::StackTrace => {
                        self.debug.stack.clear();
                        self.debug.selected_frame = None;
                        if let Some(frames) =
                            resp.body.get("stackFrames").and_then(|v| v.as_array())
                        {
                            for frame in frames {
                                let id = frame.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                                let name = frame
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("frame")
                                    .to_string();
                                let source_path = frame
                                    .get("source")
                                    .and_then(|s| s.get("path"))
                                    .and_then(|p| p.as_str())
                                    .filter(|p| !p.is_empty())
                                    .map(|p| PathBuf::from(p));
                                let line = frame
                                    .get("line")
                                    .and_then(|v| v.as_i64())
                                    .unwrap_or(1)
                                    .max(1) as usize
                                    - 1;
                                let column = frame
                                    .get("column")
                                    .and_then(|v| v.as_i64())
                                    .unwrap_or(1)
                                    .max(1) as usize
                                    - 1;
                                self.debug.stack.push(DapStackFrame {
                                    id,
                                    name,
                                    source: source_path,
                                    line,
                                    column,
                                });
                            }
                        }
                        if let Some(frame) = self.debug.stack.first().cloned() {
                            self.debug.selected_frame = Some(frame.id);
                            if let Some(bp) = self.breakpoint_for_stop(&frame) {
                                if Self::breakpoint_needs_check(&bp) {
                                    let thread_id = self
                                        .debug
                                        .active_thread
                                        .or_else(|| self.debug.threads.first().map(|t| t.id))
                                        .unwrap_or(1);
                                    self.begin_breakpoint_check(bp, &frame, thread_id);
                                    return;
                                }
                            }
                            self.debug_select_frame_state(frame.id);
                        } else {
                            self.debug.scopes.clear();
                            self.debug.variables.clear();
                            self.debug.reset_watch_results();
                            self.debug_evaluate_watches();
                        }
                    }
                    DapPending::Scopes => {
                        self.debug.scopes.clear();
                        self.debug.variables.clear();
                        if let Some(scopes) =
                            resp.body.get("scopes").and_then(|v| v.as_array())
                        {
                            for scope in scopes {
                                let name = scope
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("Scope")
                                    .to_string();
                                let variables_reference = scope
                                    .get("variablesReference")
                                    .and_then(|v| v.as_i64())
                                    .unwrap_or(0);
                                let expensive = scope
                                    .get("expensive")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                let indexed_variables = scope
                                    .get("indexedVariables")
                                    .and_then(Value::as_u64)
                                    .map(|v| v as usize);
                                let named_variables = scope
                                    .get("namedVariables")
                                    .and_then(Value::as_u64)
                                    .map(|v| v as usize);
                                self.debug.scopes.push(DapScope {
                                    name,
                                    variables_reference,
                                    expensive,
                                    indexed_variables,
                                    named_variables,
                                });
                            }
                        }
                        let scopes = self.debug.scopes.clone();
                        for scope in scopes {
                            if scope.variables_reference <= 0 || scope.expensive {
                                continue;
                            }
                            if self.debug_begin_variable_paging(scope.variables_reference) {
                                continue;
                            }
                            if let Some(client) = self.debug.client.clone() {
                                let seq = client.request(
                                    "variables",
                                    json!({ "variablesReference": scope.variables_reference }),
                                );
                                self.debug.pending.insert(
                                    seq,
                                    DapPending::Variables(scope.variables_reference),
                                );
                            }
                        }
                    }
                    DapPending::Variables(scope_ref) => {
                        let vars = parse_dap_variables(&resp.body);
                        if let Some(paging) = self.debug.variable_paging.get_mut(&scope_ref) {
                            paging.loading = false;
                        }
                        self.debug.variables.insert(scope_ref, vars);
                    }
                    DapPending::VariablesPage(reference, start, filter) => {
                        let vars = parse_dap_variables(&resp.body);
                        let returned = vars.len();
                        let entry = self.debug.variables.entry(reference).or_default();
                        if filter == VariableFilter::Named {
                            if start == 0 && entry.is_empty() {
                                entry.extend(vars);
                            } else {
                                // Named variables are loaded before indexed ones;
                                // insert subsequent pages at the named boundary.
                                let named_end = self
                                    .debug
                                    .variable_paging
                                    .get(&reference)
                                    .map(|p| p.named_loaded)
                                    .unwrap_or(entry.len())
                                    .min(entry.len());
                                entry.splice(named_end..named_end, vars);
                            }
                        } else if start == 0 {
                            // Preserve already loaded named variables.
                            let named_end = self
                                .debug
                                .variable_paging
                                .get(&reference)
                                .map(|p| p.named_loaded)
                                .unwrap_or(0)
                                .min(entry.len());
                            entry.truncate(named_end);
                            entry.extend(vars);
                        } else {
                            entry.extend(vars);
                        }
                        let mut auto_indexed = false;
                        if let Some(paging) = self.debug.variable_paging.get_mut(&reference) {
                            paging.loading = false;
                            match filter {
                                VariableFilter::Named => {
                                    paging.named_loaded = start + returned;
                                    if returned == 0 {
                                        paging.named_total = Some(paging.named_loaded);
                                    }
                                    if paging.named_loaded
                                        >= paging.named_total.unwrap_or(0)
                                        && paging.indexed_total.unwrap_or(0) > 0
                                        && paging.indexed_loaded == 0
                                    {
                                        auto_indexed = true;
                                    }
                                }
                                VariableFilter::Indexed => {
                                    paging.indexed_loaded = start + returned;
                                    if returned == 0 {
                                        paging.indexed_total = Some(paging.indexed_loaded);
                                    }
                                }
                            }
                        }
                        if auto_indexed {
                            self.debug_request_variable_page(reference, 0, VariableFilter::Indexed);
                        }
                    }
                    DapPending::Threads => {
                        self.debug.threads.clear();
                        if let Some(threads) =
                            resp.body.get("threads").and_then(|v| v.as_array())
                        {
                            for t in threads {
                                let id = t.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                                let name = t
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("thread")
                                    .to_string();
                                self.debug.threads.push(DapThread { id, name });
                            }
                        }
                        if self.debug.status == DebugStatus::Paused
                            && self.debug.stack.is_empty()
                        {
                            if let Some(thread) = self.debug.threads.first() {
                                let thread_id = thread.id;
                                self.debug.active_thread = Some(thread_id);
                                if let Some(client) = self.debug.client.clone() {
                                    let seq = client.request(
                                        "stackTrace",
                                        json!({
                                            "threadId": thread_id,
                                            "startFrame": 0,
                                            "levels": 20,
                                        }),
                                    );
                                    self.debug.pending.insert(seq, DapPending::StackTrace);
                                }
                            }
                        }
                    }
                    DapPending::Evaluate => {
                        let result = parse_evaluate_result(&resp.body);
                        self.debug.push_output(&format!("> {result}"));
                    }
                    DapPending::EvaluateConsole => {
                        let result = parse_evaluate_result(&resp.body);
                        self.debug.push_output(&result);
                    }
                    DapPending::Completions(token) => {
                        if token == self.debug.console_completion_token {
                            if self.focus != FocusArea::DebugConsole {
                                self.debug.console_completions = None;
                            } else {
                                let items = parse_console_completions(&resp.body);
                                if items.is_empty() {
                                    self.debug.console_completions = None;
                                } else {
                                    let filtered = (0..items.len()).collect();
                                    self.debug.console_completions = Some(
                                        ConsoleCompletionState {
                                            items,
                                            filtered,
                                            selected: 0,
                                            query: String::new(),
                                            request_text: self.debug.console_input.clone(),
                                        },
                                    );
                                }
                            }
                        }
                    }
                    DapPending::EvaluateWatch(index) => {
                        let result = parse_evaluate_result(&resp.body);
                        let variables_reference = resp
                            .body
                            .get("variablesReference")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        let indexed_variables = resp
                            .body
                            .get("indexedVariables")
                            .and_then(Value::as_u64)
                            .map(|v| v as usize);
                        let named_variables = resp
                            .body
                            .get("namedVariables")
                            .and_then(Value::as_u64)
                            .map(|v| v as usize);
                        if let Some(entry) = self.debug.watch.get_mut(index) {
                            entry.value = Some(result);
                            entry.error = false;
                            entry.variables_reference = variables_reference;
                            entry.indexed_variables = indexed_variables;
                            entry.named_variables = named_variables;
                        }
                    }
                    DapPending::EvaluateBpCondition => {
                        let value = parse_evaluate_result(&resp.body);
                        let truthy = dap_value_truthy(&value);
                        if let Some(check) = self.debug.pending_bp_check.as_mut() {
                            check.condition = None;
                        }
                        if truthy {
                            self.advance_breakpoint_check();
                        } else if let Some(thread_id) = self
                            .debug
                            .pending_bp_check
                            .as_ref()
                            .map(|check| check.thread_id)
                        {
                            self.ignore_breakpoint_stop(thread_id);
                        }
                    }
                    DapPending::EvaluateBpLog => {
                        let result = parse_evaluate_result(&resp.body);
                        if let Some(check) = self.debug.pending_bp_check.as_mut() {
                            check.log_output.push_str(&result);
                            check.log_index += 1;
                        }
                        self.advance_breakpoint_check();
                    }
                    DapPending::SetVariable => {
                        if let Some((variables_ref, name)) = pending_set_variable {
                            let new_value = resp
                                .body
                                .get("value")
                                .map(|value| {
                                    value
                                        .as_str()
                                        .map(str::to_string)
                                        .unwrap_or_else(|| value.to_string())
                                })
                                .unwrap_or_default();
                            let new_ref = resp
                                .body
                                .get("variablesReference")
                                .and_then(Value::as_i64);
                            if let Some(vars) = self.debug.variables.get_mut(&variables_ref) {
                                if let Some(var) = vars.iter_mut().find(|var| var.name == name) {
                                    var.value = new_value.clone();
                                    if let Some(new_ref) = new_ref {
                                        var.variables_reference = new_ref;
                                    }
                                }
                            }
                            self.status_message = Some(format!("Set {name} = {new_value}"));
                        }
                    }
                    DapPending::SetFunctionBreakpoints => {
                        let indices = self
                            .debug
                            .pending_function_breakpoints
                            .remove(&resp.request_seq)
                            .unwrap_or_default();
                        if let Some(items) =
                            resp.body.get("breakpoints").and_then(Value::as_array)
                        {
                            for (pos, item) in items.iter().enumerate() {
                                let Some(index) = indices.get(pos).copied() else {
                                    continue;
                                };
                                let Some(bp) =
                                    self.debug.function_breakpoints.get_mut(index)
                                else {
                                    continue;
                                };
                                bp.verified = item
                                    .get("verified")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                bp.dap_id = item.get("id").and_then(Value::as_i64);
                                bp.message = item
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .map(str::to_string);
                            }
                        }
                    }
                    DapPending::SetDataBreakpoints => {
                        let indices = self
                            .debug
                            .pending_data_breakpoints
                            .remove(&resp.request_seq)
                            .unwrap_or_default();
                        if let Some(items) =
                            resp.body.get("breakpoints").and_then(Value::as_array)
                        {
                            for (pos, item) in items.iter().enumerate() {
                                let Some(index) = indices.get(pos).copied() else {
                                    continue;
                                };
                                let Some(bp) = self.debug.data_breakpoints.get_mut(index)
                                else {
                                    continue;
                                };
                                bp.verified = item
                                    .get("verified")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                bp.dap_id = item.get("id").and_then(Value::as_i64);
                                bp.message = item
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .map(str::to_string);
                            }
                        }
                    }
                    DapPending::DataBreakpointInfo => {
                        let fallback = self
                            .debug
                            .pending_data_breakpoint_requests
                            .remove(&resp.request_seq)
                            .unwrap_or_default();
                        self.debug_apply_data_breakpoint_info(
                            &resp.body,
                            &fallback,
                            cx,
                        );
                    }
                    DapPending::Ignore
                    | DapPending::Continue
                    | DapPending::Next
                    | DapPending::StepIn
                    | DapPending::StepOut
                    | DapPending::Pause => {}
                }
            }
            DapEvent::ReverseRequest(request) => {
                self.on_dap_reverse_request(None, request, cx);
            }
            DapEvent::Event { event, body } => match event.as_str() {
                "initialized" => {
                    self.debug.initialized_sent = true;
                    if let Some(config) = self.debug.active_config.clone() {
                        self.debug_configure_session(&config);
                    }
                }
                "stopped" => {
                    let reason = body
                        .get("reason")
                        .and_then(|v| v.as_str())
                        .unwrap_or("breakpoint")
                        .to_string();
                    self.debug.pending_bp_check = None;
                    self.debug.stop_hit_ids = body
                        .get("hitBreakpointIds")
                        .and_then(Value::as_array)
                        .map(|ids| {
                            ids.iter()
                                .filter_map(Value::as_i64)
                                .collect::<Vec<i64>>()
                        })
                        .unwrap_or_default();
                    self.debug.status = DebugStatus::Paused;
                    self.debug.stop_reason = Some(reason);
                    self.debug.clear_frames();
                    let thread_id = body
                        .get("threadId")
                        .and_then(|v| v.as_i64())
                        .or(self.debug.active_thread)
                        .or_else(|| self.debug.threads.first().map(|t| t.id));
                    self.debug.active_thread = thread_id;
                    let desc = body
                        .get("description")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Paused on breakpoint");
                    self.status_message = Some(desc.to_string());
                    if let Some(thread_id) = thread_id {
                        if let Some(client) = self.debug.client.clone() {
                            let seq = client.request(
                                "stackTrace",
                                json!({
                                    "threadId": thread_id,
                                    "startFrame": 0,
                                    "levels": 20,
                                }),
                            );
                            self.debug.pending.insert(seq, DapPending::StackTrace);
                        }
                    } else if let Some(client) = self.debug.client.clone() {
                        let seq = client.request("threads", Value::Null);
                        self.debug.pending.insert(seq, DapPending::Threads);
                    }
                }
                "continued" => {
                    self.debug.status = DebugStatus::Running;
                    self.debug.stop_reason = None;
                    self.debug.pending_bp_check = None;
                    self.debug.stop_hit_ids.clear();
                    self.debug.clear_frames();
                }
                "output" => {
                    if let Some(text) = body.get("output").and_then(|v| v.as_str()) {
                        let category = body
                            .get("category")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if category != "telemetry" {
                            self.debug.push_output(text);
                        }
                    }
                }
                "exited" => {
                    let code = body.get("exitCode").and_then(|v| v.as_i64());
                    if let Some(code) = code {
                        self.debug.push_output(&format!("[process exited with code {code}]"));
                    }
                    self.debug.status = DebugStatus::Terminated;
                    self.debug.clear_frames();
                    if let Some(client) = self.debug.client.take() {
                        client.shutdown();
                    }
                    if self.debug.compound_stop_all
                        && !self.debug.compound_children.is_empty()
                    {
                        self.debug_stop(cx);
                        return;
                    }
                    self.status_message = Some("Debug session ended".into());
                }
                "terminated" => {
                    if self.debug.status != DebugStatus::Terminated {
                        self.debug.status = DebugStatus::Terminated;
                        self.debug.clear_frames();
                        if let Some(client) = self.debug.client.take() {
                            client.shutdown();
                        }
                        if self.debug.compound_stop_all
                            && !self.debug.compound_children.is_empty()
                        {
                            self.debug_stop(cx);
                            return;
                        }
                        self.status_message = Some("Debug session ended".into());
                    }
                }
                "breakpoint" => {
                    if let Some(bp) = body.get("breakpoint") {
                        let verified = bp.get("verified").and_then(Value::as_bool).unwrap_or(false);
                        let source = bp
                            .get("source")
                            .and_then(|s| s.get("path"))
                            .and_then(Value::as_str);
                        let line = bp
                            .get("line")
                            .and_then(Value::as_u64)
                            .map(|line| line.saturating_sub(1) as usize);
                        if let (Some(path), Some(line)) = (source, line) {
                            self.debug
                                .breakpoints
                                .apply_verified(Path::new(path), &[(line, verified)]);
                        }
                    }
                }
                "module" | "loadedSource" | "thread" | "process"
                | "capabilities" | "memory" | "invalidated" => {}
                _ => self.debug_forward_custom_event(&event, &body),
            },
        }
    }

    fn debug_thread_id(&self) -> Option<i64> {
        self.debug
            .active_thread
            .or(self.debug.current_frame().map(|f| f.id))
            .or_else(|| self.debug.threads.first().map(|t| t.id))
    }

    fn on_dap_reverse_request(
        &mut self,
        child_index: Option<usize>,
        request: DapReverseRequest,
        cx: &mut Context<Self>,
    ) {
        let client = if let Some(index) = child_index {
            self.debug
                .compound_children
                .get(index)
                .map(|child| child.client.clone())
        } else {
            self.debug.client.clone()
        };
        let Some(client) = client else {
            return;
        };
        match request.command.as_str() {
            "runInTerminal" => match self.debug_run_in_terminal(&request.arguments, cx) {
                Ok(body) => {
                    client.respond(request.seq, &request.command, true, Some(body), None);
                }
                Err(message) => {
                    self.debug
                        .push_output(&format!("[runInTerminal] {message}"));
                    client.respond(
                        request.seq,
                        &request.command,
                        false,
                        None,
                        Some(&message),
                    );
                }
            },
            "startDebugging" => {
                match self.debug_reverse_start_debugging(
                    child_index,
                    &client,
                    request.seq,
                    &request.command,
                    &request.arguments,
                    cx,
                ) {
                    Ok(ReverseStartResult::Started) => {
                        client.respond(request.seq, &request.command, true, None, None);
                    }
                    Ok(ReverseStartResult::Pending) => {}
                    Err(message) => {
                        self.debug
                            .push_output(&format!("[startDebugging] {message}"));
                        client.respond(
                            request.seq,
                            &request.command,
                            false,
                            None,
                            Some(&message),
                        );
                    }
                }
            }
            other => {
                client.respond(
                    request.seq,
                    &request.command,
                    false,
                    None,
                    Some(&format!(
                        "bucode does not support adapter request '{other}'"
                    )),
                );
            }
        }
        cx.notify();
    }

    fn debug_reverse_start_debugging(
        &mut self,
        child_index: Option<usize>,
        response_client: &DapClient,
        request_seq: i64,
        request_command: &str,
        args: &Value,
        cx: &mut Context<Self>,
    ) -> Result<ReverseStartResult, String> {
        let config_value = args
            .get("configuration")
            .ok_or_else(|| "startDebugging requires a configuration object".to_string())?;
        let request_kind = args
            .get("request")
            .and_then(Value::as_str)
            .unwrap_or("launch");
        if !matches!(request_kind, "launch" | "attach" | "compound") {
            return Err(format!(
                "startDebugging request must be 'launch', 'attach' or 'compound', got '{request_kind}'"
            ));
        }
        let kind = if let Some(index) = child_index {
            self.debug
                .compound_children
                .get(index)
                .map(|child| child.kind.clone())
        } else {
            self.debug
                .active_config
                .as_ref()
                .map(|config| config.kind.clone())
                .or_else(|| self.debug.session_type.clone())
        }
        .ok_or_else(|| "startDebugging: no active debug session type".to_string())?;

        let find_existing = |name: &str| {
            self.debug
                .configs
                .iter()
                .find(|config| config.name == name)
                .cloned()
        };
        let config = if let Some(name) = config_value.as_str() {
            find_existing(name).ok_or_else(|| {
                format!("startDebugging: no launch configuration named '{name}'")
            })?
        } else if let Some(map) = config_value.as_object() {
            let name_hint = map
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty());
            let existing = name_hint.and_then(find_existing);
            let has_configurations = map.contains_key("configurations");
            let map_is_compound = has_configurations
                || map.get("request").and_then(Value::as_str) == Some("compound")
                || map.get("type").and_then(Value::as_str) == Some("compound");
            let compound_requested = request_kind == "compound" || map_is_compound;
            if compound_requested {
                if has_configurations {
                    let mut compound_map = map.clone();
                    compound_map.insert("request".into(), Value::String("compound".into()));
                    compound_map.insert("type".into(), Value::String("compound".into()));
                    parse_configuration_value(&Value::Object(compound_map), None)
                        .ok_or_else(|| "startDebugging: invalid compound configuration".to_string())?
                } else if let Some(existing) = existing.filter(|config| config.is_compound()) {
                    existing
                } else if request_kind == "compound" || map_is_compound {
                    return Err(
                        "startDebugging compound configuration requires a 'configurations' array or an existing compound name"
                            .into(),
                    );
                } else {
                    return Err("startDebugging: invalid compound configuration".into());
                }
            } else {
                let launch_specific = map.keys().any(|key| {
                    !matches!(
                        key.as_str(),
                        "name" | "type" | "request" | "configurations" | "stopAll" | "preLaunchTask"
                    )
                });
                if let Some(existing) = existing.filter(|_config| !launch_specific) {
                    existing
                } else {
                    let mut map = map.clone();
                    if !map.contains_key("type") {
                        map.insert("type".into(), Value::String(kind.clone()));
                    }
                    if !map.contains_key("request") {
                        map.insert("request".into(), Value::String(request_kind.to_string()));
                    }
                    if !map.contains_key("name") {
                        map.insert("name".into(), Value::String("Adapter Session".into()));
                    }
                    parse_configuration_value(&Value::Object(map), None)
                        .ok_or_else(|| "startDebugging: invalid configuration".to_string())?
                }
            }
        } else {
            return Err("startDebugging requires a configuration object".into());
        };

        if request_kind == "compound" && !config.is_compound() {
            return Err("startDebugging: compound request requires a compound configuration".into());
        }

        let mut source_configs: Vec<LaunchConfig> = Vec::new();
        if config.is_compound() {
            if config.compound.is_empty() {
                return Err(format!("Compound '{}' has no configurations", config.name));
            }
            for name in &config.compound {
                let member = self
                    .debug
                    .configs
                    .iter()
                    .find(|cfg| cfg.name == *name && !cfg.is_compound())
                    .cloned()
                    .ok_or_else(|| {
                        format!(
                            "Compound '{}' references unknown configuration '{}'",
                            config.name, name
                        )
                    })?;
                source_configs.push(member);
            }
        } else {
            source_configs.push(config.clone());
        }
        let mut input_ids = Vec::new();
        for source in &source_configs {
            for id in config_input_refs(source) {
                if !input_ids.contains(&id) {
                    input_ids.push(id);
                }
            }
        }
        let mut queue = Vec::new();
        for id in input_ids {
            match self
                .debug
                .inputs
                .iter()
                .find(|input| input.id == id)
                .cloned()
            {
                Some(input) => queue.push(input),
                None => {
                    return Err(format!(
                        "Launch input '{id}' is not defined in launch.json"
                    ));
                }
            }
        }
        if queue.is_empty() {
            self.debug_execute_reverse_launch(config, BTreeMap::new(), cx)?;
            return Ok(ReverseStartResult::Started);
        }
        if self.debug.pending_launch.is_some() {
            return Err("startDebugging: another launch is already waiting for input".into());
        }
        self.debug.pending_launch = Some(PendingLaunch {
            config,
            no_debug: false,
            queue,
            resolved: BTreeMap::new(),
            reverse: Some(PendingReverseResponse {
                client: response_client.clone(),
                request_seq,
                command: request_command.to_string(),
            }),
            skip_provider_hooks: true,
        });
        self.debug_prompt_next_launch_input(cx);
        Ok(ReverseStartResult::Pending)
    }

    fn debug_execute_reverse_launch(
        &mut self,
        config: LaunchConfig,
        resolved_inputs: BTreeMap<String, String>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let root = self.workspace.root.clone();
        let active_file = self.active_doc().and_then(|o| o.doc.path.clone());
        if config.is_compound() {
            let mut members = Vec::new();
            for name in &config.compound {
                let member = self
                    .debug
                    .configs
                    .iter()
                    .find(|cfg| cfg.name == *name && !cfg.is_compound())
                    .cloned()
                    .ok_or_else(|| {
                        format!(
                            "Compound '{}' references unknown configuration '{}'",
                            config.name, name
                        )
                    })?;
                members.push(resolve_launch_config(
                    &member,
                    root.as_deref(),
                    active_file.as_deref(),
                    &resolved_inputs,
                ));
            }
            if members.is_empty() {
                return Err(format!("Compound '{}' has no configurations", config.name));
            }
            let before = self.debug.compound_children.len();
            for member in members {
                if let Err(message) = self.start_compound_child(member, false, cx) {
                    while self.debug.compound_children.len() > before {
                        if let Some(child) = self.debug.compound_children.pop() {
                            child.client.shutdown();
                        }
                    }
                    return Err(message);
                }
            }
            if config.stop_all {
                self.debug.compound_stop_all = true;
            }
            Ok(())
        } else {
            let resolved = resolve_launch_config(
                &config,
                root.as_deref(),
                active_file.as_deref(),
                &resolved_inputs,
            );
            self.start_compound_child(resolved, false, cx)
        }
    }

    fn on_compound_dap_event(
        &mut self,
        generation: u64,
        event: DapEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self
            .debug
            .compound_children
            .iter()
            .position(|child| child.generation == generation)
        else {
            return;
        };
        let name = self.debug.compound_children[index].name.clone();
        let root = self.workspace.root.clone();
        let active_file = self.active_doc().and_then(|o| o.doc.path.clone());
        match event {
            DapEvent::Protocol { .. } => {}
            DapEvent::Log(line) => {
                if self.debug.child_active(index) {
                    self.debug.push_output(&format!("[{name}] {line}"));
                }
            }
            DapEvent::Exited { code } => {
                if self.debug.child_active(index) {
                    if let Some(code) = code {
                        self.debug.push_output(&format!(
                            "[{name}] [adapter exited with code {code}]"
                        ));
                    }
                    if let Some(child) = self.debug.compound_children.get_mut(index) {
                        child.status = DebugStatus::Terminated;
                    }
                }
            }
            DapEvent::Response(resp) => {
                let (pending, active, pending_set, pending_data_req) = {
                    let child = &mut self.debug.compound_children[index];
                    let pending = child
                        .pending
                        .remove(&resp.request_seq)
                        .unwrap_or(DapPending::Ignore);
                    let pending_set = child
                        .pending_set_variables
                        .remove(&resp.request_seq);
                    let pending_data_req = child
                        .pending_data_breakpoint_requests
                        .remove(&resp.request_seq);
                    let active = matches!(
                        child.status,
                        DebugStatus::Starting | DebugStatus::Running | DebugStatus::Paused
                    );
                    (pending, active, pending_set, pending_data_req)
                };
                if !resp.success {
                    if active
                        && !matches!(pending, DapPending::Completions(_))
                        && !matches!(pending, DapPending::Initialize)
                    {
                        let msg = resp
                            .message
                            .clone()
                            .unwrap_or_else(|| "request failed".to_string());
                        self.debug.push_output(&format!(
                            "[{name}] [{}] error: {msg}",
                            resp.command
                        ));
                    }
                    return;
                }
                match pending {
                    DapPending::Initialize => {
                        let supported = resp
                            .body
                            .get("supportsConfigurationDoneRequest")
                            .and_then(Value::as_bool)
                            .unwrap_or(true);
                        let child = &mut self.debug.compound_children[index];
                        child.supports_config_done = supported;
                        if !child.launch_sent {
                            let args = launch_arguments(
                                &child.config,
                                root.as_deref(),
                                active_file.as_deref(),
                                child.no_debug,
                            );
                            let command = if child.config.request == "attach" {
                                "attach"
                            } else {
                                "launch"
                            };
                            let seq = child.client.request(command, args);
                            child.pending.insert(seq, DapPending::Launch);
                            child.launch_sent = true;
                        }
                    }
                    DapPending::Launch | DapPending::ConfigurationDone => {
                        let child = &mut self.debug.compound_children[index];
                        if child.status == DebugStatus::Starting {
                            child.status = DebugStatus::Running;
                        }
                    }
                    DapPending::StackTrace => {
                        let frames = parse_dap_stack_frames(&resp.body);
                        let first = frames.first().cloned();
                        let selected = self.debug.selected_session == Some(index);
                        {
                            let child = &mut self.debug.compound_children[index];
                            child.stack = frames;
                            child.selected_frame = first.as_ref().map(|frame| frame.id);
                            if let Some(frame) = first.as_ref() {
                                let seq = child
                                    .client
                                    .request("scopes", json!({ "frameId": frame.id }));
                                child.pending.insert(seq, DapPending::Scopes);
                            }
                        }
                        if selected {
                            if let Some(frame) = first {
                                self.debug_reveal_frame(&frame);
                            }
                        }
                    }
                    DapPending::Scopes => {
                        let mut scopes = Vec::new();
                        if let Some(items) =
                            resp.body.get("scopes").and_then(Value::as_array)
                        {
                            for scope in items {
                                let name = scope
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("Scope")
                                    .to_string();
                                let variables_reference = scope
                                    .get("variablesReference")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0);
                                let expensive = scope
                                    .get("expensive")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                let indexed_variables = scope
                                    .get("indexedVariables")
                                    .and_then(Value::as_u64)
                                    .map(|v| v as usize);
                                let named_variables = scope
                                    .get("namedVariables")
                                    .and_then(Value::as_u64)
                                    .map(|v| v as usize);
                                scopes.push(DapScope {
                                    name,
                                    variables_reference,
                                    expensive,
                                    indexed_variables,
                                    named_variables,
                                });
                            }
                        }
                        {
                            let child = &mut self.debug.compound_children[index];
                            child.scopes = scopes.clone();
                            child.variables.clear();
                            child.variable_paging.clear();
                        }
                        for scope in scopes {
                            if scope.variables_reference <= 0 || scope.expensive {
                                continue;
                            }
                            if self
                                .debug_begin_child_variable_paging(index, scope.variables_reference)
                            {
                                continue;
                            }
                            let client = self.debug.compound_children[index].client.clone();
                            let seq = client.request(
                                "variables",
                                json!({ "variablesReference": scope.variables_reference }),
                            );
                            if let Some(child) = self.debug.compound_children.get_mut(index) {
                                child.pending.insert(
                                    seq,
                                    DapPending::Variables(scope.variables_reference),
                                );
                            }
                        }
                    }
                    DapPending::Variables(reference) => {
                        let vars = parse_dap_variables(&resp.body);
                        let child = &mut self.debug.compound_children[index];
                        if let Some(paging) = child.variable_paging.get_mut(&reference) {
                            paging.loading = false;
                        }
                        child.variables.insert(reference, vars);
                    }
                    DapPending::VariablesPage(reference, start, filter) => {
                        let vars = parse_dap_variables(&resp.body);
                        let returned = vars.len();
                        let mut auto_indexed = false;
                        {
                            let child = &mut self.debug.compound_children[index];
                            let entry = child.variables.entry(reference).or_default();
                            if filter == VariableFilter::Named {
                                if start == 0 && entry.is_empty() {
                                    entry.extend(vars);
                                } else {
                                    let named_end = child
                                        .variable_paging
                                        .get(&reference)
                                        .map(|p| p.named_loaded)
                                        .unwrap_or(entry.len())
                                        .min(entry.len());
                                    entry.splice(named_end..named_end, vars);
                                }
                            } else if start == 0 {
                                let named_end = child
                                    .variable_paging
                                    .get(&reference)
                                    .map(|p| p.named_loaded)
                                    .unwrap_or(0)
                                    .min(entry.len());
                                entry.truncate(named_end);
                                entry.extend(vars);
                            } else {
                                entry.extend(vars);
                            }
                            if let Some(paging) = child.variable_paging.get_mut(&reference) {
                                paging.loading = false;
                                match filter {
                                    VariableFilter::Named => {
                                        paging.named_loaded = start + returned;
                                        if returned == 0 {
                                            paging.named_total = Some(paging.named_loaded);
                                        }
                                        if paging.named_loaded
                                            >= paging.named_total.unwrap_or(0)
                                            && paging.indexed_total.unwrap_or(0) > 0
                                            && paging.indexed_loaded == 0
                                        {
                                            auto_indexed = true;
                                        }
                                    }
                                    VariableFilter::Indexed => {
                                        paging.indexed_loaded = start + returned;
                                        if returned == 0 {
                                            paging.indexed_total = Some(paging.indexed_loaded);
                                        }
                                    }
                                }
                            }
                        }
                        if auto_indexed {
                            self.debug_child_request_variable_page(
                                index,
                                reference,
                                0,
                                VariableFilter::Indexed,
                            );
                        }
                    }
                    DapPending::SetVariable => {
                        if let Some((variables_ref, var_name)) = pending_set {
                            let new_value = resp
                                .body
                                .get("value")
                                .map(|value| {
                                    value
                                        .as_str()
                                        .map(str::to_string)
                                        .unwrap_or_else(|| value.to_string())
                                })
                                .unwrap_or_default();
                            let new_ref = resp
                                .body
                                .get("variablesReference")
                                .and_then(Value::as_i64);
                            let child = &mut self.debug.compound_children[index];
                            if let Some(vars) = child.variables.get_mut(&variables_ref) {
                                if let Some(var) =
                                    vars.iter_mut().find(|var| var.name == var_name)
                                {
                                    var.value = new_value.clone();
                                    if let Some(new_ref) = new_ref {
                                        var.variables_reference = new_ref;
                                    }
                                }
                            }
                            self.status_message =
                                Some(format!("Set {var_name} = {new_value}"));
                        }
                    }
                    DapPending::Evaluate => {
                        let result = parse_evaluate_result(&resp.body);
                        self.debug.push_output(&format!("> {result}"));
                    }
                    DapPending::EvaluateConsole => {
                        let result = parse_evaluate_result(&resp.body);
                        self.debug.push_output(&result);
                    }
                    DapPending::DataBreakpointInfo => {
                        let fallback = pending_data_req.unwrap_or_default();
                        self.debug_apply_data_breakpoint_info(
                            &resp.body,
                            &fallback,
                            cx,
                        );
                    }
                    DapPending::Completions(token) => {
                        if token == self.debug.console_completion_token {
                            if self.focus != FocusArea::DebugConsole {
                                self.debug.console_completions = None;
                            } else {
                                let items = parse_console_completions(&resp.body);
                                if items.is_empty() {
                                    self.debug.console_completions = None;
                                } else {
                                    let filtered = (0..items.len()).collect();
                                    self.debug.console_completions = Some(
                                        ConsoleCompletionState {
                                            items,
                                            filtered,
                                            selected: 0,
                                            query: String::new(),
                                            request_text: self.debug.console_input.clone(),
                                        },
                                    );
                                }
                            }
                        }
                    }
                    DapPending::EvaluateWatch(watch_index) => {
                        let result = parse_evaluate_result(&resp.body);
                        let variables_reference = resp
                            .body
                            .get("variablesReference")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        let indexed_variables = resp
                            .body
                            .get("indexedVariables")
                            .and_then(Value::as_u64)
                            .map(|v| v as usize);
                        let named_variables = resp
                            .body
                            .get("namedVariables")
                            .and_then(Value::as_u64)
                            .map(|v| v as usize);
                        if let Some(entry) = self.debug.watch.get_mut(watch_index) {
                            entry.value = Some(result);
                            entry.error = false;
                            entry.variables_reference = variables_reference;
                            entry.indexed_variables = indexed_variables;
                            entry.named_variables = named_variables;
                        }
                    }
                    _ => {}
                }
            }
            DapEvent::ReverseRequest(request) => {
                self.on_dap_reverse_request(Some(index), request, cx);
            }
            DapEvent::Event { event, body } => match event.as_str() {
                "initialized" => {
                    if self.debug.compound_children[index].config_done_sent {
                        return;
                    }
                    let supported = self.debug.compound_children[index].supports_config_done;
                    let launch_needed = !self.debug.compound_children[index].launch_sent;
                    let client = self.debug.compound_children[index].client.clone();
                    let child_config = self.debug.compound_children[index].config.clone();
                    let child_no_debug = self.debug.compound_children[index].no_debug;
                    let path_args: Vec<Value> = self
                        .debug
                        .breakpoints
                        .paths()
                        .iter()
                        .map(|path| self.debug_breakpoint_request_args(path))
                        .collect();
                    let exception_args = self.debug_exception_filter_args();
                    let function_args = self.debug_function_breakpoint_args();
                    let data_args = self.debug_data_breakpoint_args();
                    let supports_function = self.debug.supports_function_breakpoints;
                    let supports_data = self.debug.supports_data_breakpoints;
                    let child = &mut self.debug.compound_children[index];
                    child.initialized_sent = true;
                    child.config_done_sent = true;
                    if launch_needed {
                        let args = launch_arguments(
                            &child_config,
                            root.as_deref(),
                            active_file.as_deref(),
                            child_no_debug,
                        );
                        let command = if child_config.request == "attach" {
                            "attach"
                        } else {
                            "launch"
                        };
                        let seq = client.request(command, args);
                        child.pending.insert(seq, DapPending::Launch);
                        child.launch_sent = true;
                    }
                    if supported {
                        let seq = client.request(
                            "setExceptionBreakpoints",
                            exception_args,
                        );
                        child.pending.insert(seq, DapPending::Ignore);
                    }
                    if supports_function {
                        let seq = client.request("setFunctionBreakpoints", function_args);
                        child.pending.insert(seq, DapPending::Ignore);
                    }
                    if supports_data {
                        let seq = client.request("setDataBreakpoints", data_args);
                        child.pending.insert(seq, DapPending::Ignore);
                    }
                    for args in path_args {
                        let seq = client.request("setBreakpoints", args);
                        child.pending.insert(seq, DapPending::Ignore);
                    }
                    let seq = client.request("configurationDone", Value::Null);
                    child.pending.insert(seq, DapPending::ConfigurationDone);
                    if child.status == DebugStatus::Starting {
                        child.status = DebugStatus::Running;
                    }
                }
                "stopped" => {
                    let reason = body
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("breakpoint")
                        .to_string();
                    let desc = body
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("Paused on breakpoint")
                        .to_string();
                    let thread_id = body
                        .get("threadId")
                        .and_then(Value::as_i64)
                        .or_else(|| self.debug.compound_children[index].active_thread)
                        .unwrap_or(1);
                    let client = self.debug.compound_children[index].client.clone();
                    {
                        let child = &mut self.debug.compound_children[index];
                        child.status = DebugStatus::Paused;
                        child.active_thread = Some(thread_id);
                        child.clear_frames();
                        child.stop_reason = Some(reason);
                        let seq = client.request(
                            "stackTrace",
                            json!({
                                "threadId": thread_id,
                                "startFrame": 0,
                                "levels": 20,
                            }),
                        );
                        child.pending.insert(seq, DapPending::StackTrace);
                    }
                    if self.debug.selected_session == Some(index) {
                        self.status_message = Some(format!("{name}: {desc}"));
                    }
                }
                "continued" => {
                    if let Some(child) = self.debug.compound_children.get_mut(index) {
                        child.status = DebugStatus::Running;
                        child.stop_reason = None;
                        child.clear_frames();
                    }
                }
                "output" => {
                    if let Some(text) = body.get("output").and_then(Value::as_str) {
                        let category = body
                            .get("category")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if category != "telemetry" && self.debug.child_active(index) {
                            self.debug
                                .push_output(&format!("[{name}] {text}"));
                        }
                    }
                }
                "exited" => {
                    let code = body.get("exitCode").and_then(Value::as_i64);
                    if let Some(code) = code {
                        if self.debug.child_active(index) {
                            self.debug.push_output(&format!(
                                "[{name}] [process exited with code {code}]"
                            ));
                        }
                    }
                    if let Some(child) = self.debug.compound_children.get_mut(index) {
                        if matches!(
                            child.status,
                            DebugStatus::Starting | DebugStatus::Running | DebugStatus::Paused
                        ) {
                            child.status = DebugStatus::Terminated;
                        }
                    }
                }
                "terminated" => {
                    let client = self.debug.compound_children[index].client.clone();
                    if let Some(child) = self.debug.compound_children.get_mut(index) {
                        if child.status != DebugStatus::Terminated {
                            child.status = DebugStatus::Terminated;
                        }
                    }
                    client.shutdown();
                    if self.debug.compound_stop_all {
                        self.debug_stop(cx);
                    }
                }
                _ => {}
            },
        }
    }

    pub(crate) fn debug_continue(&mut self, cx: &mut Context<Self>) {
        if let Some(index) = self.debug.selected_session {
            let Some(child) = self.debug.compound_children.get(index) else {
                return;
            };
            if child.status != DebugStatus::Paused {
                cx.notify();
                return;
            }
            let thread_id = child
                .active_thread
                .or_else(|| child.threads.first().map(|thread| thread.id))
                .unwrap_or(1);
            let client = child.client.clone();
            let seq = client.request(
                "continue",
                json!({ "threadId": thread_id, "singleThread": false }),
            );
            if let Some(child) = self.debug.compound_children.get_mut(index) {
                child.pending.insert(seq, DapPending::Continue);
                child.status = DebugStatus::Running;
                child.stop_reason = None;
                child.clear_frames();
            }
            self.status_message = None;
            cx.notify();
            return;
        }
        let Some(client) = self.debug.client.clone() else {
            self.status_message = Some("No active debug session".into());
            cx.notify();
            return;
        };
        if !self.debug.is_paused() {
            return;
        }
        let Some(thread_id) = self.debug_thread_id() else {
            self.status_message = Some("No debug thread to continue".into());
            cx.notify();
            return;
        };
        let seq = client.request(
            "continue",
            json!({ "threadId": thread_id, "singleThread": false }),
        );
        self.debug.pending.insert(seq, DapPending::Continue);
        self.debug.status = DebugStatus::Running;
        self.debug.stop_reason = None;
        self.debug.clear_frames();
        self.status_message = None;
        cx.notify();
    }

    fn debug_step_command(&mut self, command: &str, pending: DapPending, cx: &mut Context<Self>) {
        if let Some(index) = self.debug.selected_session {
            let Some(child) = self.debug.compound_children.get(index) else {
                return;
            };
            if child.status != DebugStatus::Paused {
                self.status_message = Some("Debug session is not paused".into());
                cx.notify();
                return;
            }
            let thread_id = child
                .active_thread
                .or_else(|| child.threads.first().map(|thread| thread.id))
                .unwrap_or(1);
            let client = child.client.clone();
            let seq = client.request(command, json!({ "threadId": thread_id }));
            if let Some(child) = self.debug.compound_children.get_mut(index) {
                child.pending.insert(seq, pending);
                child.status = DebugStatus::Running;
                child.stop_reason = None;
                child.clear_frames();
            }
            self.status_message = None;
            cx.notify();
            return;
        }
        let Some(client) = self.debug.client.clone() else {
            self.status_message = Some("No active debug session".into());
            cx.notify();
            return;
        };
        if !self.debug.is_active() {
            self.status_message = Some("Debug session is not paused".into());
            cx.notify();
            return;
        }
        if !self.debug.is_paused() {
            self.status_message = Some("Debug session is not paused".into());
            cx.notify();
            return;
        }
        let thread_id = self.debug_thread_id().unwrap_or(1);
        let seq = client.request(command, json!({ "threadId": thread_id }));
        self.debug.pending.insert(seq, pending);
        self.debug.status = DebugStatus::Running;
        self.debug.stop_reason = None;
        self.debug.clear_frames();
        self.status_message = None;
        cx.notify();
    }

    pub(crate) fn debug_step_over(&mut self, cx: &mut Context<Self>) {
        self.debug_step_command("next", DapPending::Next, cx);
    }

    pub(crate) fn debug_step_into(&mut self, cx: &mut Context<Self>) {
        self.debug_step_command("stepIn", DapPending::StepIn, cx);
    }

    pub(crate) fn debug_step_out(&mut self, cx: &mut Context<Self>) {
        self.debug_step_command("stepOut", DapPending::StepOut, cx);
    }

    pub(crate) fn debug_pause(&mut self, cx: &mut Context<Self>) {
        if let Some(index) = self.debug.selected_session {
            let Some(child) = self.debug.compound_children.get(index) else {
                return;
            };
            if !matches!(
                child.status,
                DebugStatus::Starting | DebugStatus::Running | DebugStatus::Paused
            ) {
                return;
            }
            let thread_id = child
                .active_thread
                .or_else(|| child.threads.first().map(|thread| thread.id))
                .unwrap_or(1);
            let client = child.client.clone();
            let seq = client.request("pause", json!({ "threadId": thread_id }));
            if let Some(child) = self.debug.compound_children.get_mut(index) {
                child.pending.insert(seq, DapPending::Pause);
            }
            cx.notify();
            return;
        }
        let Some(client) = self.debug.client.clone() else {
            self.status_message = Some("No active debug session".into());
            cx.notify();
            return;
        };
        if !self.debug.is_active() {
            return;
        }
        let thread_id = self.debug_thread_id().unwrap_or(1);
        let seq = client.request("pause", json!({ "threadId": thread_id }));
        self.debug.pending.insert(seq, DapPending::Pause);
        cx.notify();
    }

    /// Close an adapter off the UI thread after a short grace period so a
    /// preceding `disconnect` request is written and handled before SIGKILL.
    fn debug_dispose_client_later(client: DapClient, delay_ms: u64) {
        let _ = std::thread::Builder::new()
            .name("bucode-dap-reap".into())
            .spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                client.shutdown();
            });
    }

    pub(crate) fn debug_stop(&mut self, cx: &mut Context<Self>) {
        let had_session = self.debug.is_active() || self.debug.client.is_some();
        let was_active = self.debug.is_active();
        let tracker_session_id = self.debug_tracker_session_id();
        if let Some(pending) = self.debug.pending_descriptor.take() {
            if let Some(request_id) = pending.ext_start_request {
                self.send_debug_ack(
                    request_id,
                    false,
                    Some("debug session stopped".into()),
                    None,
                );
            }
        }
        self.debug.generation = self.debug.generation.wrapping_add(1);
        if was_active {
            self.debug_tracker_exit(None, tracker_session_id);
        }
        if let Some(client) = self.debug.client.take() {
            if was_active {
                let _ = client.request(
                    "disconnect",
                    json!({ "restart": false, "terminateDebuggee": true }),
                );
            }
            Self::debug_dispose_client_later(client, 80);
        }
        self.debug.status = DebugStatus::Terminated;
        self.debug.clear_session();
        if had_session {
            self.status_message = Some("Debug session stopped".into());
        } else {
            self.status_message = Some("No active debug session".into());
        }
        cx.notify();
    }

    pub(crate) fn debug_restart(&mut self, cx: &mut Context<Self>) {
        if !self.debug.is_active() && self.debug.session_name.is_none() {
            self.status_message = Some("No debug session to restart".into());
            cx.notify();
            return;
        }
        let no_debug = self.debug.no_debug;
        let was_active = self.debug.is_active();
        self.debug.generation = self.debug.generation.wrapping_add(1);
        if let Some(client) = self.debug.client.take() {
            if was_active {
                let _ = client.request(
                    "disconnect",
                    json!({ "restart": true, "terminateDebuggee": true }),
                );
            }
            Self::debug_dispose_client_later(client, 80);
        }
        self.debug.status = DebugStatus::Idle;
        self.debug.clear_session();
        self.start_debugging(no_debug, cx);
    }

    pub(crate) fn debug_select_session(&mut self, session: Option<usize>, cx: &mut Context<Self>) {
        if let Some(index) = session {
            if index >= self.debug.compound_children.len() {
                return;
            }
        }
        self.debug.selected_session = session;
        let frame = if let Some(child) = self.debug.selected_child() {
            child
                .selected_frame
                .and_then(|selected| {
                    child
                        .stack
                        .iter()
                        .find(|frame| frame.id == selected)
                        .cloned()
                })
                .or_else(|| child.stack.first().cloned())
        } else {
            None
        };
        if let Some(frame) = frame {
            self.debug_reveal_frame(&frame);
        }
        self.debug_evaluate_watches();
        cx.notify();
    }

    pub(crate) fn debug_select_frame(&mut self, frame_id: i64, cx: &mut Context<Self>) {
        if let Some(index) = self.debug.selected_session {
            let Some(frame) = self
                .debug
                .compound_children
                .get(index)
                .and_then(|child| child.stack.iter().find(|frame| frame.id == frame_id).cloned())
            else {
                return;
            };
            let client = self.debug.compound_children[index].client.clone();
            let seq = client.request("scopes", json!({ "frameId": frame_id }));
            if let Some(child) = self.debug.compound_children.get_mut(index) {
                child.selected_frame = Some(frame_id);
                child.scopes.clear();
                child.variables.clear();
                child.expanded_vars.clear();
                child.pending.insert(seq, DapPending::Scopes);
            }
            self.debug_reveal_frame(&frame);
            cx.notify();
            return;
        }
        if !self.debug.stack.iter().any(|f| f.id == frame_id) {
            return;
        }
        self.debug.selected_frame = Some(frame_id);
        self.debug_select_frame_state(frame_id);
        cx.notify();
    }

    pub fn debug_evaluate(&mut self, expression: &str, cx: &mut Context<Self>) {
        let expr = expression.trim();
        if expr.is_empty() {
            return;
        }
        if let Some(index) = self.debug.selected_session {
            let Some(child) = self.debug.compound_children.get(index) else {
                return;
            };
            let client = child.client.clone();
            let frame_id = if child.status == DebugStatus::Paused {
                child.selected_frame
            } else {
                None
            };
            self.debug.push_output(&format!("> {expr}"));
            let mut args = json!({
                "expression": expr,
                "context": "repl",
            });
            if let Some(frame_id) = frame_id {
                args["frameId"] = json!(frame_id);
            }
            let seq = client.request("evaluate", args);
            if let Some(child) = self.debug.compound_children.get_mut(index) {
                child.pending.insert(seq, DapPending::Evaluate);
            }
            cx.notify();
            return;
        }
        let Some(client) = self.debug.client.clone() else {
            self.status_message = Some("No active debug session".into());
            cx.notify();
            return;
        };
        let frame_id = if self.debug.is_paused() {
            self.debug.selected_frame
        } else {
            None
        };
        self.debug.push_output(&format!("> {expr}"));
        let mut args = json!({
            "expression": expr,
            "context": "repl",
        });
        if let Some(frame_id) = frame_id {
            args["frameId"] = json!(frame_id);
        }
        let seq = client.request("evaluate", args);
        self.debug.pending.insert(seq, DapPending::Evaluate);
        cx.notify();
    }

    fn debug_reset_console_history_nav(&mut self) {
        self.debug.console_history_index = None;
        self.debug.console_draft.clear();
    }

    pub(crate) fn debug_cancel_console_completions(&mut self) {
        self.debug.console_completions = None;
        self.debug.console_completion_token = self.debug.console_completion_token.wrapping_add(1);
    }

    pub(crate) fn debug_request_console_completions(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.debug.supports_completions_request || !self.debug.is_active() {
            return false;
        }
        let text = self.debug.console_input.clone();
        let column = text.chars().count() + 1;
        let mut args = json!({
            "text": text,
            "column": column,
        });
        let (client, child_index) = if let Some(index) = self.debug.selected_session {
            let Some(child) = self.debug.compound_children.get(index) else {
                return false;
            };
            if child.status == DebugStatus::Paused {
                if let Some(frame_id) = child.selected_frame {
                    args["frameId"] = json!(frame_id);
                }
            }
            (child.client.clone(), Some(index))
        } else {
            let Some(client) = self.debug.client.clone() else {
                return false;
            };
            if self.debug.is_paused() {
                if let Some(frame_id) = self.debug.selected_frame {
                    args["frameId"] = json!(frame_id);
                }
            }
            (client, None)
        };
        self.debug.console_completions = None;
        self.debug.console_completion_token = self.debug.console_completion_token.wrapping_add(1);
        let token = self.debug.console_completion_token;
        let seq = client.request("completions", args);
        if let Some(index) = child_index {
            if let Some(child) = self.debug.compound_children.get_mut(index) {
                child.pending.insert(seq, DapPending::Completions(token));
            }
        } else {
            self.debug
                .pending
                .insert(seq, DapPending::Completions(token));
        }
        cx.notify();
        true
    }

    fn debug_console_completion_triggered(&self, ch: &str) -> bool {
        self.debug.supports_completions_request
            && self
                .debug
                .console_completion_triggers
                .iter()
                .any(|trigger| trigger.as_str() == ch)
    }

    fn refilter_console_completions(state: &mut ConsoleCompletionState) {
        let query = state.query.to_lowercase();
        state.filtered = state
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                query.is_empty()
                    || item.label.to_lowercase().contains(&query)
                    || item.text.to_lowercase().contains(&query)
            })
            .map(|(index, _)| index)
            .collect();
        state.selected = 0;
    }

    pub(crate) fn debug_accept_console_completion(
        &mut self,
        item_index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.debug.console_completions.clone() else {
            return;
        };
        let Some(item) = state.items.get(item_index).cloned() else {
            return;
        };
        let input: Vec<char> = self.debug.console_input.chars().collect();
        let cursor = input.len();
        let request_len = state.request_text.chars().count().min(cursor);
        let start = item
            .start
            .unwrap_or_else(|| request_len.saturating_sub(item.length))
            .min(cursor);
        let mut end = if item.start.is_some() {
            start.saturating_add(item.length)
        } else {
            request_len
        }
        .max(start)
        .min(cursor);
        // A completion usually targets text ending at the cursor; keep any
        // suffix present in the input (currently none because the caret is
        // always at the end, but this mirrors Monaco's edit range).
        end = end.max(cursor);
        let mut next: Vec<char> = Vec::new();
        next.extend_from_slice(&input[..start]);
        next.extend(item.text.chars());
        if end < input.len() {
            next.extend_from_slice(&input[end..]);
        }
        self.debug.console_input = next.into_iter().collect();
        self.debug.console_completions = None;
        self.debug.console_completion_token = self.debug.console_completion_token.wrapping_add(1);
        self.debug_reset_console_history_nav();
        cx.notify();
    }

    /// Keys while the Debug Console completion popup is open. Returns true
    /// when consumed.
    pub(crate) fn debug_console_completion_key(
        &mut self,
        e: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) -> bool {
        let key = e.keystroke.key.as_str();
        let mods = e.keystroke.modifiers;
        match key {
            "Escape" => {
                self.debug_cancel_console_completions();
                cx.notify();
                true
            }
            "Up" | "Prior" | "Page_Up" => {
                if let Some(state) = self.debug.console_completions.as_mut() {
                    if !state.filtered.is_empty() {
                        state.selected = if state.selected == 0 {
                            state.filtered.len() - 1
                        } else {
                            state.selected - 1
                        };
                    }
                }
                cx.notify();
                true
            }
            "Down" | "Next" | "Page_Down" => {
                if let Some(state) = self.debug.console_completions.as_mut() {
                    if !state.filtered.is_empty() {
                        state.selected = (state.selected + 1) % state.filtered.len();
                    }
                }
                cx.notify();
                true
            }
            "space" if mods.control => {
                self.debug_cancel_console_completions();
                cx.notify();
                true
            }
            "Return" | "KP_Enter" | "Tab" => {
                let item_index = self
                    .debug
                    .console_completions
                    .as_ref()
                    .and_then(|state| state.filtered.get(state.selected).copied());
                if let Some(item_index) = item_index {
                    self.debug_accept_console_completion(item_index, cx);
                    true
                } else {
                    self.debug_cancel_console_completions();
                    cx.notify();
                    false
                }
            }
            "BackSpace" => {
                if mods.control || mods.alt {
                    super::delete_word_backward(&mut self.debug.console_input);
                    self.debug_cancel_console_completions();
                    self.debug_reset_console_history_nav();
                    cx.notify();
                    return true;
                }
                let had_char = self.debug.console_input.pop().is_some();
                if !had_char {
                    self.debug_cancel_console_completions();
                    cx.notify();
                    return true;
                }
                let mut close = false;
                if let Some(state) = self.debug.console_completions.as_mut() {
                    if state.query.pop().is_none() {
                        close = true;
                    } else {
                        Self::refilter_console_completions(state);
                    }
                }
                if close {
                    self.debug_cancel_console_completions();
                }
                self.debug_reset_console_history_nav();
                cx.notify();
                true
            }
            "space" if !mods.control && !mods.alt => {
                self.debug.console_input.push(' ');
                if let Some(state) = self.debug.console_completions.as_mut() {
                    state.query.push(' ');
                    Self::refilter_console_completions(state);
                }
                self.debug_reset_console_history_nav();
                cx.notify();
                true
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            self.debug.console_input.push_str(ch);
                            self.debug_reset_console_history_nav();
                            if self.debug_console_completion_triggered(ch) {
                                self.debug_request_console_completions(cx);
                                return true;
                            }
                            if let Some(state) = self.debug.console_completions.as_mut() {
                                state.query.push_str(ch);
                                Self::refilter_console_completions(state);
                            }
                            cx.notify();
                            return true;
                        }
                    }
                }
                self.debug_cancel_console_completions();
                cx.notify();
                false
            }
        }
    }

    pub(crate) fn debug_console_submit(&mut self) {
        let expression = self.debug.console_input.trim().to_string();
        if expression.is_empty() {
            return;
        }
        if self.debug.console_history.last().map(String::as_str) != Some(expression.as_str()) {
            self.debug.console_history.push(expression.clone());
            if self.debug.console_history.len() > 200 {
                let drop = self.debug.console_history.len() - 200;
                self.debug.console_history.drain(..drop);
            }
        }
        self.debug.console_input.clear();
        self.debug_cancel_console_completions();
        self.debug_reset_console_history_nav();
        self.debug.push_output(&format!("> {expression}"));
        if let Some(index) = self.debug.selected_session {
            let Some(child) = self.debug.compound_children.get(index) else {
                return;
            };
            let client = child.client.clone();
            let frame_id = if child.status == DebugStatus::Paused {
                child.selected_frame
            } else {
                None
            };
            let mut args = json!({
                "expression": expression,
                "context": "repl",
            });
            if let Some(frame_id) = frame_id {
                args["frameId"] = json!(frame_id);
            }
            let seq = client.request("evaluate", args);
            if let Some(child) = self.debug.compound_children.get_mut(index) {
                child.pending.insert(seq, DapPending::EvaluateConsole);
            }
            return;
        }
        let Some(client) = self.debug.client.clone() else {
            self.debug
                .push_output("< debug session is not active >");
            return;
        };
        let frame_id = if self.debug.is_paused() {
            self.debug.selected_frame
        } else {
            None
        };
        let mut args = json!({
            "expression": expression,
            "context": "repl",
        });
        if let Some(frame_id) = frame_id {
            args["frameId"] = json!(frame_id);
        }
        let seq = client.request("evaluate", args);
        self.debug.pending.insert(seq, DapPending::EvaluateConsole);
    }

    fn debug_console_history_previous(&mut self) {
        if self.debug.console_history.is_empty() {
            return;
        }
        match self.debug.console_history_index {
            None => {
                self.debug.console_draft = self.debug.console_input.clone();
                let index = self.debug.console_history.len() - 1;
                self.debug.console_history_index = Some(index);
                self.debug.console_input = self.debug.console_history[index].clone();
            }
            Some(index) if index > 0 => {
                let index = index - 1;
                self.debug.console_history_index = Some(index);
                self.debug.console_input = self.debug.console_history[index].clone();
            }
            Some(_) => {}
        }
        self.debug_cancel_console_completions();
    }

    fn debug_console_history_next(&mut self) {
        let Some(index) = self.debug.console_history_index else {
            return;
        };
        if index + 1 < self.debug.console_history.len() {
            let next = index + 1;
            self.debug.console_history_index = Some(next);
            self.debug.console_input = self.debug.console_history[next].clone();
        } else {
            self.debug.console_history_index = None;
            self.debug.console_input = std::mem::take(&mut self.debug.console_draft);
        }
        self.debug_cancel_console_completions();
    }

    pub(crate) fn debug_console_key(
        &mut self,
        e: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = e.keystroke.key.as_str();
        let mods = e.keystroke.modifiers;
        match key {
            "Escape" => {
                self.debug_cancel_console_completions();
                self.focus = FocusArea::Editor;
            }
            "Return" | "KP_Enter" => {
                self.debug_console_submit();
            }
            "Up" if !mods.control && !mods.alt => {
                self.debug_console_history_previous();
            }
            "Down" if !mods.control && !mods.alt => {
                self.debug_console_history_next();
            }
            "BackSpace" => {
                if mods.control || mods.alt {
                    super::delete_word_backward(&mut self.debug.console_input);
                } else {
                    self.debug.console_input.pop();
                }
                self.debug_cancel_console_completions();
                self.debug_reset_console_history_nav();
            }
            "Delete" if mods.control => {
                super::delete_word_forward(&mut self.debug.console_input);
                self.debug_cancel_console_completions();
                self.debug_reset_console_history_nav();
            }
            "space" if mods.control => {
                if self.debug.console_completions.is_some() {
                    self.debug_cancel_console_completions();
                    cx.notify();
                } else {
                    self.debug_request_console_completions(cx);
                    return;
                }
            }
            "space" => {
                if !mods.alt {
                    self.debug.console_input.push(' ');
                    self.debug_cancel_console_completions();
                    self.debug_reset_console_history_nav();
                }
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            self.debug.console_input.push_str(ch);
                            self.debug_reset_console_history_nav();
                            if self.debug_console_completion_triggered(ch) {
                                self.debug_request_console_completions(cx);
                                return;
                            }
                            self.debug_cancel_console_completions();
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn debug_open_console(&mut self, cx: &mut Context<Self>) {
        self.panel_visible = true;
        self.panel_tab = PanelTab::DebugConsole;
        self.focus = FocusArea::DebugConsole;
        cx.notify();
    }
}

fn active_file_deref(file: &Option<PathBuf>) -> Option<&Path> {
    file.as_deref()
}

fn parse_bp_log_template(template: &str) -> Vec<BpLogPart> {
    let mut parts = Vec::new();
    let mut literal = String::new();
    let mut chars = template.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '{' {
            if chars.peek() == Some(&'{') {
                chars.next();
                literal.push('{');
                continue;
            }
            if !literal.is_empty() {
                parts.push(BpLogPart::Literal(std::mem::take(&mut literal)));
            }
            let mut expr = String::new();
            let mut closed = false;
            for inner in chars.by_ref() {
                if inner == '}' {
                    closed = true;
                    break;
                }
                expr.push(inner);
            }
            if closed {
                parts.push(BpLogPart::Expr(expr));
            } else {
                parts.push(BpLogPart::Literal(format!("{{{expr}")));
            }
        } else if ch == '\\' {
            if let Some(next) = chars.next() {
                literal.push(next);
            } else {
                literal.push(ch);
            }
        } else {
            literal.push(ch);
        }
    }
    if !literal.is_empty() {
        parts.push(BpLogPart::Literal(literal));
    }
    parts
}

fn dap_value_truthy(value: &str) -> bool {
    let text = value.trim().to_ascii_lowercase();
    !matches!(
        text.as_str(),
        "" | "0" | "false" | "none" | "null" | "nil" | "undefined" | "\"\"" | "''" | "[]" | "{}"
    )
}

fn hit_condition_met(spec: &str, hits: u64) -> bool {
    let spec = spec.trim();
    if spec.is_empty() {
        return true;
    }
    if let Ok(target) = spec.parse::<u64>() {
        return hits == target;
    }
    for op in [">=", "<=", "==", "!=", ">", "<", "=", "%"] {
        if let Some(rest) = spec.strip_prefix(op) {
            if let Ok(target) = rest.trim().parse::<u64>() {
                return match op {
                    ">=" => hits >= target,
                    "<=" => hits <= target,
                    "==" | "=" => hits == target,
                    "!=" => hits != target,
                    ">" => hits > target,
                    "<" => hits < target,
                    "%" => target > 0 && hits % target == 0,
                    _ => true,
                };
            }
        }
    }
    true
}
