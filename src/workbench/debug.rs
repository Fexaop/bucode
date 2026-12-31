//! Workbench side of the debugger: launch configuration selection, DAP
//! session lifecycle, breakpoints, call stack/variables, debug toolbar and
//! Debug Console output.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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
    load_launch_workspace, parse_configuration_value, resolve_launch_config, resolve_launch_value,
    substitute_launch_vars, substitute_launch_vars_with_inputs,
};
use crate::model::task::{
    TaskDefinition, TaskPlan, load_task_workspace, resolve_task_plan_tree_from_tasks,
    task_input_refs,
};
use crate::services::dap::{
    DapCallback, DapClient, DapEvent, DapResponse, DapReverseRequest, DapSpec,
    connect_server_async, decode_event_body,
};
use crate::services::exthost::{ExtDebugSession, ExtHostMessage};

use super::{
    FocusArea, InputPurpose, Overlay, PaletteMode, PalettePayload, PanelTab, SidebarView, Workbench,
};

const MAX_DEBUG_OUTPUT: usize = 2000;
const MAX_DEBUG_OUTPUT_LINE_BYTES: usize = 2048;
const MAX_DEBUG_OUTPUT_BYTES: usize = 256 * 1024;
const MAX_BREAKPOINT_LOG_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_WATCH_EXPRESSIONS: usize = 100;
const MAX_LOADED_SOURCES: usize = 2048;
const MAX_EXCEPTION_DETAIL_NODES: usize = 32;
const MAX_EXCEPTION_DETAIL_DEPTH: usize = 8;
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DapLoadedSource {
    pub name: String,
    pub path: Option<PathBuf>,
    pub source_reference: Option<i64>,
    pub origin: Option<String>,
    pub presentation_hint: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DapExceptionDetails {
    pub type_name: Option<String>,
    pub full_type_name: Option<String>,
    pub message: Option<String>,
    pub stack_trace: Option<String>,
    pub evaluate_name: Option<String>,
    pub inner: Vec<DapExceptionDetails>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DapExceptionInfo {
    pub exception_id: String,
    pub break_mode: String,
    pub description: Option<String>,
    pub details: Option<DapExceptionDetails>,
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

fn dap_line_number(line: usize) -> u32 {
    u32::try_from(line.saturating_add(1)).unwrap_or(u32::MAX)
}

fn dap_deprecated_line(line: usize) -> u64 {
    u64::try_from(line.saturating_add(1)).unwrap_or(u64::MAX)
}

fn dap_zero_based_line(line: u32) -> usize {
    usize::try_from(line)
        .unwrap_or(usize::MAX)
        .saturating_sub(1)
}

fn dap_usize_from_u64(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

fn dap_i64_from_u64(value: u64) -> Option<i64> {
    i64::try_from(value).ok()
}

fn dap_usize_from_u32(value: u32) -> Option<usize> {
    usize::try_from(value).ok()
}

fn dap_frame_id(frame_id: i64) -> Option<u64> {
    u64::try_from(frame_id).ok()
}

fn dap_thread_id(thread_id: i64) -> u64 {
    u64::try_from(thread_id).unwrap_or_default()
}

fn dap_variables_reference(reference: i64) -> Option<u32> {
    u32::try_from(reference)
        .ok()
        .filter(|reference| *reference > 0)
}

fn dap_scopes_args(frame_id: i64) -> Option<dapts::ScopesArguments> {
    Some(dapts::ScopesArguments {
        frame_id: dap_frame_id(frame_id)?,
    })
}

fn dap_stack_trace_args(thread_id: i64) -> dapts::StackTraceArguments {
    dapts::StackTraceArguments {
        format: None,
        levels: Some(20),
        start_frame: Some(0),
        thread_id: dap_thread_id(thread_id),
    }
}

fn dap_continue_args(thread_id: i64) -> dapts::ContinueArguments {
    dapts::ContinueArguments {
        single_thread: Some(false),
        thread_id: dap_thread_id(thread_id),
    }
}

fn dap_next_args(thread_id: i64) -> dapts::NextArguments {
    dapts::NextArguments {
        granularity: None,
        single_thread: None,
        thread_id: dap_thread_id(thread_id),
    }
}

fn dap_step_in_args(thread_id: i64) -> dapts::StepInArguments {
    dapts::StepInArguments {
        granularity: None,
        single_thread: None,
        target_id: None,
        thread_id: dap_thread_id(thread_id),
    }
}

fn dap_step_out_args(thread_id: i64) -> dapts::StepOutArguments {
    dapts::StepOutArguments {
        granularity: None,
        single_thread: None,
        thread_id: dap_thread_id(thread_id),
    }
}

fn dap_pause_args(thread_id: i64) -> dapts::PauseArguments {
    dapts::PauseArguments {
        thread_id: dap_thread_id(thread_id),
    }
}

fn dap_evaluate_args(
    expression: &str,
    context: dapts::EvaluateArgumentsContext,
    frame_id: Option<i64>,
) -> dapts::EvaluateArguments {
    dapts::EvaluateArguments {
        column: None,
        context: Some(context),
        expression: expression.to_string(),
        format: None,
        frame_id: frame_id.and_then(dap_frame_id),
        line: None,
        source: None,
    }
}

fn dap_completions_args(
    text: String,
    column: usize,
    frame_id: Option<i64>,
) -> dapts::CompletionsArguments {
    dapts::CompletionsArguments {
        column: u32::try_from(column).unwrap_or(u32::MAX),
        frame_id: frame_id.and_then(dap_frame_id),
        line: None,
        text,
    }
}

fn dap_set_variable_args(
    variables_reference: i64,
    name: &str,
    value: &str,
) -> Option<dapts::SetVariableArguments> {
    Some(dapts::SetVariableArguments {
        format: None,
        name: name.to_string(),
        value: value.to_string(),
        variables_reference: dap_variables_reference(variables_reference)?,
    })
}

fn dap_data_breakpoint_info_args(
    name: &str,
    variables_reference: Option<i64>,
) -> Option<dapts::DataBreakpointInfoArguments> {
    let variables_reference = match variables_reference {
        Some(reference) => Some(dap_variables_reference(reference)?),
        None => None,
    };
    Some(dapts::DataBreakpointInfoArguments {
        as_address: None,
        bytes: None,
        frame_id: None,
        mode: None,
        name: name.to_string(),
        variables_reference,
    })
}

fn dap_variables_args(reference: i64) -> Option<dapts::VariablesArguments> {
    Some(dapts::VariablesArguments {
        count: None,
        filter: None,
        format: None,
        start: None,
        variables_reference: dap_variables_reference(reference)?,
    })
}

fn dap_variables_page_args(
    reference: i64,
    start: usize,
    filter: VariableFilter,
) -> Option<dapts::VariablesArguments> {
    Some(dapts::VariablesArguments {
        count: Some(VARIABLE_PAGE_SIZE as u64),
        filter: Some(match filter {
            VariableFilter::Named => dapts::VariablesArgumentsFilter::Named,
            VariableFilter::Indexed => dapts::VariablesArgumentsFilter::Indexed,
        }),
        format: None,
        start: Some(u64::try_from(start).unwrap_or(u64::MAX)),
        variables_reference: dap_variables_reference(reference)?,
    })
}

fn dap_breakpoint_summary(bp: &dapts::Breakpoint) -> (bool, Option<i64>, Option<String>) {
    (
        bp.verified,
        bp.id.and_then(dap_i64_from_u64),
        bp.message.clone(),
    )
}

struct DapEvaluateResult {
    result: String,
    variables_reference: i64,
    indexed_variables: Option<usize>,
    named_variables: Option<usize>,
}

fn parse_dap_evaluate_result(resp: &DapResponse) -> DapEvaluateResult {
    match resp.decode_body::<dapts::request::Evaluate>() {
        Ok(response) => DapEvaluateResult {
            result: if response.result.is_empty() {
                parse_evaluate_result(&resp.body)
            } else {
                response.result
            },
            variables_reference: i64::from(response.variables_reference),
            indexed_variables: response.indexed_variables.and_then(dap_usize_from_u32),
            named_variables: response.named_variables.and_then(dap_usize_from_u32),
        },
        Err(_) => DapEvaluateResult {
            result: parse_evaluate_result(&resp.body),
            variables_reference: resp
                .body
                .get("variablesReference")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            indexed_variables: resp
                .body
                .get("indexedVariables")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok()),
            named_variables: resp
                .body
                .get("namedVariables")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok()),
        },
    }
}

fn parse_dap_set_variable(resp: &DapResponse) -> Option<(String, Option<i64>)> {
    if let Ok(response) = resp.decode_body::<dapts::request::SetVariable>() {
        return Some((response.value, response.variables_reference.map(i64::from)));
    }
    let value = resp.body.get("value")?;
    let value = value
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| value.to_string());
    let variables_reference = resp.body.get("variablesReference").and_then(Value::as_i64);
    Some((value, variables_reference))
}

fn parse_dap_variables(resp: &DapResponse) -> Vec<DapVariable> {
    let Ok(response) = resp.decode_body::<dapts::request::Variables>() else {
        return Vec::new();
    };
    response
        .variables
        .into_iter()
        .map(|var| DapVariable {
            name: var.name,
            value: var.value,
            kind: var.ty,
            variables_reference: i64::from(var.variables_reference),
            indexed_variables: var
                .indexed_variables
                .map(|v| dap_usize_from_u64(u64::from(v))),
            named_variables: var
                .named_variables
                .map(|v| dap_usize_from_u64(u64::from(v))),
        })
        .collect()
}

fn parse_dap_stack_frames(resp: &DapResponse) -> Vec<DapStackFrame> {
    let Ok(response) = resp.decode_body::<dapts::request::StackTrace>() else {
        return Vec::new();
    };
    response
        .stack_frames
        .into_iter()
        .map(|frame| DapStackFrame {
            id: i64::try_from(frame.id).unwrap_or(i64::MAX),
            name: frame.name,
            source: frame
                .source
                .and_then(|source| source.path)
                .filter(|path| !path.is_empty())
                .map(PathBuf::from),
            line: dap_zero_based_line(frame.line),
            column: dap_zero_based_line(frame.column),
        })
        .collect()
}

fn parse_dap_scopes(resp: &DapResponse) -> Vec<DapScope> {
    let Ok(response) = resp.decode_body::<dapts::request::Scopes>() else {
        return Vec::new();
    };
    response
        .scopes
        .into_iter()
        .map(|scope| DapScope {
            name: scope.name,
            variables_reference: i64::from(scope.variables_reference),
            expensive: scope.expensive,
            indexed_variables: scope
                .indexed_variables
                .map(|v| dap_usize_from_u64(u64::from(v))),
            named_variables: scope
                .named_variables
                .map(|v| dap_usize_from_u64(u64::from(v))),
        })
        .collect()
}

fn parse_dap_threads(resp: &DapResponse) -> Vec<DapThread> {
    let Ok(response) = resp.decode_body::<dapts::request::Threads>() else {
        return Vec::new();
    };
    response
        .threads
        .into_iter()
        .map(|thread| DapThread {
            id: i64::try_from(thread.id).unwrap_or(i64::MAX),
            name: thread.name,
        })
        .collect()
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

fn completion_kind_label(ty: Option<dapts::CompletionItemType>) -> String {
    use dapts::CompletionItemType as Kind;
    let label = match ty {
        Some(Kind::Method) => "method",
        Some(Kind::Function) => "function",
        Some(Kind::Constructor) => "constructor",
        Some(Kind::Field) => "field",
        Some(Kind::Variable) => "variable",
        Some(Kind::Class) => "class",
        Some(Kind::Interface) => "interface",
        Some(Kind::Module) => "module",
        Some(Kind::Property) => "property",
        Some(Kind::Unit) => "unit",
        Some(Kind::Value) => "value",
        Some(Kind::Enum) => "enum",
        Some(Kind::Keyword) => "keyword",
        Some(Kind::Snippet) => "snippet",
        Some(Kind::Text) => "text",
        Some(Kind::Color) => "color",
        Some(Kind::File) => "file",
        Some(Kind::Reference) => "reference",
        Some(Kind::Customcolor) => "customcolor",
        None => "",
    };
    label.to_string()
}

fn parse_console_completions(resp: &DapResponse) -> Vec<ConsoleCompletionItem> {
    let Ok(response) = resp.decode_body::<dapts::request::Completions>() else {
        return Vec::new();
    };
    response
        .targets
        .into_iter()
        .map(|target| {
            let label = target.label;
            let text = target
                .text
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| label.clone());
            ConsoleCompletionItem {
                label,
                text,
                kind: completion_kind_label(target.ty),
                detail: target.detail.unwrap_or_default(),
                start: target.start.map(dap_usize_from_u64),
                length: target.length.map(dap_usize_from_u64).unwrap_or(0),
                selection_start: target.selection_start.map(dap_usize_from_u64),
                selection_length: target.selection_length.map(dap_usize_from_u64).unwrap_or(0),
            }
        })
        .collect()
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

#[derive(Clone, Debug)]
struct PendingBreakpointRequest {
    path: PathBuf,
    breakpoints: Vec<crate::model::debug::Breakpoint>,
}

#[derive(Clone, Debug)]
struct PausedStateSnapshot {
    status: DebugStatus,
    stop_reason: Option<String>,
    active_thread: Option<i64>,
    stack: Vec<DapStackFrame>,
    selected_frame: Option<i64>,
    scopes: Vec<DapScope>,
    variables: HashMap<i64, Vec<DapVariable>>,
    expanded_vars: HashSet<i64>,
    variable_paging: HashMap<i64, VariablePaging>,
    stop_hit_ids: Vec<i64>,
    pending_bp_check: Option<PendingBreakpointCheck>,
    exception_info: Option<DapExceptionInfo>,
    watch: Option<Vec<WatchEntry>>,
}

#[derive(Clone, Debug)]
struct AdapterCapabilities {
    config_done: bool,
    completions: bool,
    completion_triggers: Vec<String>,
    function_breakpoints: bool,
    data_breakpoints: bool,
    conditional_breakpoints: bool,
    hit_conditional_breakpoints: bool,
    log_points: bool,
    exception_info: bool,
    loaded_sources: bool,
    step_back: bool,
    stepping_granularity: bool,
}

impl Default for AdapterCapabilities {
    fn default() -> Self {
        Self {
            config_done: false,
            completions: false,
            completion_triggers: vec![".".to_string()],
            function_breakpoints: false,
            data_breakpoints: false,
            conditional_breakpoints: false,
            hit_conditional_breakpoints: false,
            log_points: true,
            exception_info: false,
            loaded_sources: false,
            step_back: false,
            stepping_granularity: false,
        }
    }
}

impl AdapterCapabilities {
    fn from_capabilities(caps: &dapts::Capabilities) -> Self {
        let triggers: Vec<String> = caps
            .completion_trigger_characters
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect();
        Self {
            config_done: caps.supports_configuration_done_request.unwrap_or(false),
            completions: caps.supports_completions_request.unwrap_or(false),
            completion_triggers: if triggers.is_empty() {
                vec![".".to_string()]
            } else {
                triggers
            },
            function_breakpoints: caps.supports_function_breakpoints.unwrap_or(false),
            data_breakpoints: caps.supports_data_breakpoints.unwrap_or(false),
            conditional_breakpoints: caps.supports_conditional_breakpoints.unwrap_or(false),
            hit_conditional_breakpoints: caps.supports_hit_conditional_breakpoints.unwrap_or(false),
            // Preserve visible behavior for adapters that omit this optional
            // capability; only an explicit `false` disables log points.
            log_points: caps.supports_log_points.unwrap_or(true),
            exception_info: caps.supports_exception_info_request.unwrap_or(false),
            loaded_sources: caps.supports_loaded_sources_request.unwrap_or(false),
            step_back: caps.supports_step_back.unwrap_or(false),
            stepping_granularity: caps.supports_stepping_granularity.unwrap_or(false),
        }
    }
}

fn normalize_completion_triggers(triggers: Option<&[String]>) -> Vec<String> {
    let triggers: Vec<String> = triggers
        .unwrap_or(&[])
        .iter()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect();
    if triggers.is_empty() {
        vec![".".to_string()]
    } else {
        triggers
    }
}

/// Merge a `capabilities` event into the primary session, preserving fields
/// that the adapter omitted and the user's exception filter selection.
fn merge_primary_capabilities(state: &mut DebugState, caps: &dapts::Capabilities) {
    if let Some(v) = caps.supports_configuration_done_request {
        state.supports_config_done = v;
    }
    if let Some(v) = caps.supports_completions_request {
        state.supports_completions_request = v;
    }
    if let Some(triggers) = caps.completion_trigger_characters.as_deref() {
        state.console_completion_triggers = normalize_completion_triggers(Some(triggers));
    }
    if let Some(v) = caps.supports_function_breakpoints {
        state.supports_function_breakpoints = v;
    }
    if let Some(v) = caps.supports_data_breakpoints {
        state.supports_data_breakpoints = v;
    }
    if let Some(v) = caps.supports_conditional_breakpoints {
        state.supports_conditional_breakpoints = v;
    }
    if let Some(v) = caps.supports_hit_conditional_breakpoints {
        state.supports_hit_conditional_breakpoints = v;
    }
    if let Some(v) = caps.supports_log_points {
        state.supports_log_points = v;
    }
    if let Some(v) = caps.supports_exception_info_request {
        state.supports_exception_info_request = v;
    }
    if let Some(v) = caps.supports_loaded_sources_request {
        state.supports_loaded_sources_request = v;
    }
    if let Some(v) = caps.supports_step_back {
        state.supports_step_back = v;
    }
    if let Some(v) = caps.supports_stepping_granularity {
        state.supports_stepping_granularity = v;
    }
    if let Some(items) = caps.exception_breakpoint_filters.as_deref() {
        let previous = state.exception_filters.clone();
        state.exception_filters = parse_exception_filters(Some(items), &previous, &previous);
    }
}

/// Merge a `capabilities` event into a compound child without clearing
/// capabilities or exception filter selection from fields the event omits.
fn merge_child_capabilities(
    child: &mut CompoundChild,
    caps: &dapts::Capabilities,
    primary_filters: &[ExceptionFilter],
) {
    if let Some(v) = caps.supports_configuration_done_request {
        child.supports_config_done = v;
    }
    if let Some(v) = caps.supports_completions_request {
        child.supports_completions_request = v;
    }
    if let Some(triggers) = caps.completion_trigger_characters.as_deref() {
        child.console_completion_triggers = normalize_completion_triggers(Some(triggers));
    }
    if let Some(v) = caps.supports_function_breakpoints {
        child.supports_function_breakpoints = v;
    }
    if let Some(v) = caps.supports_data_breakpoints {
        child.supports_data_breakpoints = v;
    }
    if let Some(v) = caps.supports_conditional_breakpoints {
        child.supports_conditional_breakpoints = v;
    }
    if let Some(v) = caps.supports_hit_conditional_breakpoints {
        child.supports_hit_conditional_breakpoints = v;
    }
    if let Some(v) = caps.supports_log_points {
        child.supports_log_points = v;
    }
    if let Some(v) = caps.supports_exception_info_request {
        child.supports_exception_info_request = v;
    }
    if let Some(v) = caps.supports_loaded_sources_request {
        child.supports_loaded_sources_request = v;
    }
    if let Some(v) = caps.supports_step_back {
        child.supports_step_back = v;
    }
    if let Some(v) = caps.supports_stepping_granularity {
        child.supports_stepping_granularity = v;
    }
    if let Some(items) = caps.exception_breakpoint_filters.as_deref() {
        let previous = child.exception_filters.clone();
        child.exception_filters =
            parse_exception_filters(Some(items), primary_filters, &previous);
    }
}

fn bound_dap_string(value: &str) -> String {
    bound_debug_line(value)
}

fn parse_dap_exception_details(
    details: &dapts::ExceptionDetails,
    depth: usize,
    budget: &mut usize,
) -> Option<DapExceptionDetails> {
    if depth > MAX_EXCEPTION_DETAIL_DEPTH || *budget == 0 {
        return None;
    }
    *budget -= 1;
    let mut inner = Vec::new();
    if let Some(items) = details.inner_exception.as_deref() {
        for item in items {
            if *budget == 0 {
                break;
            }
            if let Some(parsed) = parse_dap_exception_details(item, depth + 1, budget) {
                inner.push(parsed);
            }
        }
    }
    let parse = |value: &Option<String>| value.as_deref().map(bound_dap_string);
    Some(DapExceptionDetails {
        type_name: parse(&details.type_name),
        full_type_name: parse(&details.full_type_name),
        message: parse(&details.message),
        stack_trace: parse(&details.stack_trace),
        evaluate_name: parse(&details.evaluate_name),
        inner,
    })
}

fn parse_dap_exception_info(resp: &DapResponse) -> Option<DapExceptionInfo> {
    let response = resp.decode_body::<dapts::request::ExceptionInfo>().ok()?;
    let break_mode = match response.break_mode {
        dapts::ExceptionBreakMode::Never => "never",
        dapts::ExceptionBreakMode::Always => "always",
        dapts::ExceptionBreakMode::Unhandled => "unhandled",
        dapts::ExceptionBreakMode::UserUnhandled => "userUnhandled",
    };
    let mut budget = MAX_EXCEPTION_DETAIL_NODES;
    let details = response
        .details
        .as_ref()
        .and_then(|details| parse_dap_exception_details(details, 0, &mut budget));
    Some(DapExceptionInfo {
        exception_id: bound_dap_string(&response.exception_id),
        break_mode: break_mode.to_string(),
        description: response.description.as_deref().map(bound_dap_string),
        details,
    })
}

fn format_exception_details(details: &DapExceptionDetails, lines: &mut Vec<String>, depth: usize) {
    if depth > MAX_EXCEPTION_DETAIL_DEPTH || lines.len() >= MAX_EXCEPTION_DETAIL_NODES {
        return;
    }
    let label = details
        .type_name
        .as_deref()
        .or(details.full_type_name.as_deref())
        .unwrap_or("Exception");
    let message = details.message.as_deref().unwrap_or("");
    if message.is_empty() {
        lines.push(bound_debug_line(&format!("  {label}")));
    } else {
        lines.push(bound_debug_line(&format!("  {label}: {message}")));
    }
    for inner in &details.inner {
        format_exception_details(inner, lines, depth + 1);
    }
}

fn format_dap_exception_info(info: &DapExceptionInfo) -> Vec<String> {
    let headline = info
        .description
        .as_deref()
        .filter(|text| !text.is_empty())
        .or_else(|| info.details.as_ref().and_then(|d| d.message.as_deref()))
        .unwrap_or(info.exception_id.as_str());
    let mut lines = vec![bound_debug_line(&format!(
        "[exception] {headline} (mode: {}, id: {})",
        info.break_mode, info.exception_id
    ))];
    if let Some(details) = info.details.as_ref() {
        format_exception_details(details, &mut lines, 0);
        if let Some(trace) = details.stack_trace.as_deref().filter(|s| !s.trim().is_empty()) {
            for line in trace.lines().take(8) {
                lines.push(bound_debug_line(&format!("  {line}")));
            }
        }
    }
    lines
}

fn parse_dap_loaded_sources(resp: &DapResponse) -> Vec<DapLoadedSource> {
    let Ok(response) = resp.decode_body::<dapts::request::LoadedSources>() else {
        return Vec::new();
    };
    response
        .sources
        .into_iter()
        .filter_map(loaded_source_from_dap)
        .take(MAX_LOADED_SOURCES)
        .collect()
}

fn loaded_source_from_dap(source: dapts::Source) -> Option<DapLoadedSource> {
    let path = source
        .path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    let name = source
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .or_else(|| {
            path.as_ref()
                .and_then(|path| path.file_name())
                .map(|name| name.to_string_lossy().into_owned())
        })
        .or_else(|| {
            source
                .source_reference
                .map(|reference| format!("source {reference}"))
        })?;
    let presentation_hint = source.presentation_hint.and_then(|hint| match hint {
        dapts::SourcePresentationHint::Normal => Some("normal".to_string()),
        dapts::SourcePresentationHint::Emphasize => Some("emphasize".to_string()),
        dapts::SourcePresentationHint::Deemphasize => Some("deemphasize".to_string()),
        dapts::SourcePresentationHint::Unknown => None,
    });
    Some(DapLoadedSource {
        name: bound_dap_string(&name),
        path,
        source_reference: source.source_reference.map(i64::from),
        origin: source.origin.as_deref().map(bound_dap_string),
        presentation_hint,
    })
}

fn loaded_source_matches(a: &DapLoadedSource, b: &DapLoadedSource) -> bool {
    match (&a.path, &b.path) {
        (Some(a_path), Some(b_path)) => {
            normalize_debug_path(a_path) == normalize_debug_path(b_path)
        }
        (None, None) => match (a.source_reference, b.source_reference) {
            (Some(a_ref), Some(b_ref)) => a_ref == b_ref,
            _ => a.name == b.name,
        },
        _ => false,
    }
}

fn upsert_loaded_source(sources: &mut Vec<DapLoadedSource>, source: DapLoadedSource) {
    if let Some(index) = sources
        .iter()
        .position(|existing| loaded_source_matches(existing, &source))
    {
        sources[index] = source;
        return;
    }
    if sources.len() >= MAX_LOADED_SOURCES {
        sources.remove(0);
    }
    sources.push(source);
}

fn apply_loaded_source_event(sources: &mut Vec<DapLoadedSource>, event: dapts::LoadedSourceEvent) {
    match event.reason {
        dapts::LoadedSourceEventReason::New | dapts::LoadedSourceEventReason::Changed => {
            if let Some(source) = loaded_source_from_dap(event.source) {
                upsert_loaded_source(sources, source);
            }
        }
        dapts::LoadedSourceEventReason::Removed => {
            if let Some(source) = loaded_source_from_dap(event.source) {
                sources.retain(|existing| !loaded_source_matches(existing, &source));
            }
        }
    }
}

fn parse_exception_filters(
    items: Option<&[dapts::ExceptionBreakpointsFilter]>,
    primary: &[ExceptionFilter],
    previous: &[ExceptionFilter],
) -> Vec<ExceptionFilter> {
    let Some(items) = items else {
        return Vec::new();
    };
    let primary_selected: HashMap<&str, bool> = primary
        .iter()
        .map(|filter| (filter.id.as_str(), filter.selected))
        .collect();
    let previous_selected: HashMap<&str, bool> = previous
        .iter()
        .map(|filter| (filter.id.as_str(), filter.selected))
        .collect();
    let mut filters = Vec::new();
    for item in items {
        let id = item.filter.trim();
        if id.is_empty() {
            continue;
        }
        let label = if item.label.is_empty() {
            id.to_string()
        } else {
            item.label.clone()
        };
        let default = item.default.unwrap_or(false);
        let selected = primary_selected
            .get(id)
            .copied()
            .or_else(|| previous_selected.get(id).copied())
            .unwrap_or(default);
        filters.push(ExceptionFilter {
            id: id.to_string(),
            label,
            default,
            selected,
            supports_condition: item.supports_condition.unwrap_or(false),
            condition_description: item.condition_description.clone(),
        });
    }
    filters
}

fn breakpoint_request_with_caps(
    store: &BreakpointStore,
    path: &Path,
    caps: &AdapterCapabilities,
) -> (dapts::SetBreakpointsArguments, PendingBreakpointRequest) {
    let path = normalize_debug_path(path);
    let entries = store.enabled_breakpoints(&path);
    let lines: Vec<u64> = entries
        .iter()
        .map(|bp| dap_deprecated_line(bp.line))
        .collect();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let breakpoints: Vec<dapts::SourceBreakpoint> = entries
        .iter()
        .map(|entry| dapts::SourceBreakpoint {
            line: dap_line_number(entry.line),
            column: entry.column.map(dap_line_number),
            condition: caps
                .conditional_breakpoints
                .then(|| {
                    entry
                        .condition
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .flatten(),
            hit_condition: caps
                .hit_conditional_breakpoints
                .then(|| {
                    entry
                        .hit_condition
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .flatten(),
            log_message: caps
                .log_points
                .then(|| {
                    entry
                        .log_message
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .flatten(),
            mode: None,
        })
        .collect();
    let source = dapts::Source {
        name: Some(name),
        path: Some(path.to_string_lossy().into_owned()),
        ..Default::default()
    };
    let args = dapts::SetBreakpointsArguments {
        breakpoints: Some(breakpoints),
        lines: Some(lines),
        source,
        source_modified: Some(false),
    };
    (
        args,
        PendingBreakpointRequest {
            path,
            breakpoints: entries,
        },
    )
}

fn function_breakpoint_args_with_caps(
    breakpoints: &[FunctionBreakpoint],
    caps: &AdapterCapabilities,
) -> dapts::SetFunctionBreakpointsArguments {
    let breakpoints = breakpoints
        .iter()
        .filter(|bp| bp.enabled)
        .map(|bp| dapts::FunctionBreakpoint {
            name: bp.name.clone(),
            condition: caps
                .conditional_breakpoints
                .then(|| {
                    bp.condition
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .flatten(),
            hit_condition: caps
                .hit_conditional_breakpoints
                .then(|| {
                    bp.hit_condition
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .flatten(),
        })
        .collect();
    dapts::SetFunctionBreakpointsArguments { breakpoints }
}

fn dap_data_access_type(value: &str) -> Option<dapts::DataBreakpointAccessType> {
    match value {
        "read" => Some(dapts::DataBreakpointAccessType::Read),
        "write" => Some(dapts::DataBreakpointAccessType::Write),
        "readWrite" => Some(dapts::DataBreakpointAccessType::ReadWrite),
        _ => None,
    }
}

fn dap_data_access_type_label(value: dapts::DataBreakpointAccessType) -> &'static str {
    match value {
        dapts::DataBreakpointAccessType::Read => "read",
        dapts::DataBreakpointAccessType::Write => "write",
        dapts::DataBreakpointAccessType::ReadWrite => "readWrite",
    }
}

fn data_breakpoint_args(breakpoints: &[DataBreakpoint]) -> dapts::SetDataBreakpointsArguments {
    let breakpoints = breakpoints
        .iter()
        .filter(|bp| bp.enabled)
        .map(|bp| dapts::DataBreakpoint {
            data_id: bp.data_id.clone(),
            access_type: bp.access_type.as_deref().and_then(dap_data_access_type),
            condition: None,
            hit_condition: None,
        })
        .collect();
    dapts::SetDataBreakpointsArguments { breakpoints }
}

fn exception_filter_args(filters: &[ExceptionFilter]) -> dapts::SetExceptionBreakpointsArguments {
    let selected: Vec<String> = filters
        .iter()
        .filter(|filter| filter.selected)
        .map(|filter| filter.id.clone())
        .collect();
    dapts::SetExceptionBreakpointsArguments {
        exception_options: None,
        filter_options: None,
        filters: selected,
    }
}

#[derive(Clone, Debug)]
struct DeferredPrimaryStart {
    remaining: Vec<LaunchConfig>,
    no_debug: bool,
    stop_all: bool,
}

#[derive(Clone, Debug)]
struct ReverseConnectContinuation {
    remaining: Vec<LaunchConfig>,
    no_debug: bool,
    stop_all: bool,
    response: PendingReverseResponse,
    start_index: usize,
}

#[derive(Clone, Debug)]
enum PendingServerConnectTarget {
    /// Primary session waiting for a TCP debug adapter connection.
    Primary {
        config: LaunchConfig,
        deferred: DeferredPrimaryStart,
        deferred_ext_ack: Option<i64>,
    },
    /// Compound child waiting for a TCP debug adapter connection.
    Child {
        config: LaunchConfig,
        no_debug: bool,
        generation: u64,
        reverse: Option<ReverseConnectContinuation>,
    },
}

#[derive(Clone, Debug)]
struct PendingServerConnect {
    target: PendingServerConnectTarget,
}

fn dispose_dap_client_later(client: DapClient, delay_ms: u64) {
    let fallback = client.clone();
    let spawned = std::thread::Builder::new()
        .name("bucode-dap-reap".into())
        .spawn(move || {
            if delay_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
            client.shutdown();
        });
    if spawned.is_err() {
        // Keep resource cleanup guaranteed even when the reaper thread cannot
        // be spawned (thread exhaustion); kill and reap inline.
        fallback.shutdown();
    }
}

fn teardown_dap_client_with_restart(client: DapClient, should_disconnect: bool, restart: bool) {
    if should_disconnect {
        client.request_typed::<dapts::request::Disconnect>(&dapts::DisconnectArguments {
            restart: Some(restart),
            suspend_debuggee: None,
            terminate_debuggee: Some(true),
        });
    }
    dispose_dap_client_later(client, 80);
}

fn teardown_dap_client(client: DapClient, should_disconnect: bool) {
    teardown_dap_client_with_restart(client, should_disconnect, false);
}

fn is_paused_scoped_pending(pending: &DapPending) -> bool {
    matches!(
        pending,
        DapPending::StackTrace
            | DapPending::Scopes
            | DapPending::Variables(_)
            | DapPending::VariablesPage(..)
            | DapPending::EvaluateWatch(..)
            | DapPending::EvaluateBpCondition
            | DapPending::EvaluateBpLog
            | DapPending::SetVariable
            | DapPending::ExceptionInfo
    )
}

/// Requests that belong to the previously selected frame's variables / watch
/// state and may be discarded when the user selects another frame. Active
/// breakpoint condition/logpoint requests are intentionally kept.
fn is_frame_selection_scoped_pending(pending: &DapPending) -> bool {
    matches!(
        pending,
        DapPending::Scopes
            | DapPending::Variables(_)
            | DapPending::VariablesPage(..)
            | DapPending::EvaluateWatch(..)
            | DapPending::SetVariable
    )
}

fn resolved_prelaunch_task_name(
    config: &LaunchConfig,
    resolved_inputs: &BTreeMap<String, String>,
    root: Option<&Path>,
    active_file: Option<&Path>,
) -> Option<String> {
    let task = config.pre_launch_task.as_deref()?.trim();
    if task.is_empty() {
        return None;
    }
    if config.is_variables_resolved() {
        Some(task.to_string())
    } else {
        Some(substitute_launch_vars_with_inputs(
            task,
            root,
            active_file,
            resolved_inputs,
        ))
    }
}

/// Explicit adapter commands that already carry resolved variables must be
/// launched verbatim. Setting/inferred adapter commands and unresolved configs
/// still expand launch variables.
fn adapter_command_should_substitute(config: &LaunchConfig, from_config: bool) -> bool {
    !(from_config && config.is_variables_resolved())
}

fn adapter_command_part(
    text: &str,
    substitute: bool,
    root: Option<&Path>,
    active_file: Option<&Path>,
) -> String {
    if substitute {
        substitute_launch_vars(text, root, active_file)
    } else {
        text.to_string()
    }
}

fn respond_reverse_cancelled(reverse: PendingReverseResponse, reason: &str) {
    reverse.client.respond(
        reverse.request_seq,
        &reverse.command,
        false,
        None,
        Some(reason),
    );
}

fn capture_primary_paused(debug: &DebugState) -> PausedStateSnapshot {
    PausedStateSnapshot {
        status: debug.status,
        stop_reason: debug.stop_reason.clone(),
        active_thread: debug.active_thread,
        stack: debug.stack.clone(),
        selected_frame: debug.selected_frame,
        scopes: debug.scopes.clone(),
        variables: debug.variables.clone(),
        expanded_vars: debug.expanded_vars.clone(),
        variable_paging: debug.variable_paging.clone(),
        stop_hit_ids: debug.stop_hit_ids.clone(),
        pending_bp_check: debug.pending_bp_check.clone(),
        exception_info: debug.exception_info.clone(),
        watch: Some(debug.watch.clone()),
    }
}

fn restore_primary_paused(debug: &mut DebugState, snapshot: PausedStateSnapshot) {
    debug.status = snapshot.status;
    debug.stop_reason = snapshot.stop_reason;
    debug.active_thread = snapshot.active_thread;
    debug.stack = snapshot.stack;
    debug.selected_frame = snapshot.selected_frame;
    debug.scopes = snapshot.scopes;
    debug.variables = snapshot.variables;
    debug.expanded_vars = snapshot.expanded_vars;
    debug.variable_paging = snapshot.variable_paging;
    debug.stop_hit_ids = snapshot.stop_hit_ids;
    debug.pending_bp_check = snapshot.pending_bp_check;
    debug.exception_info = snapshot.exception_info;
    if let Some(watch) = snapshot.watch {
        debug.watch = watch;
    }
}

fn capture_child_paused(child: &CompoundChild, watch: &[WatchEntry]) -> PausedStateSnapshot {
    PausedStateSnapshot {
        status: child.status,
        stop_reason: child.stop_reason.clone(),
        active_thread: child.active_thread,
        stack: child.stack.clone(),
        selected_frame: child.selected_frame,
        scopes: child.scopes.clone(),
        variables: child.variables.clone(),
        expanded_vars: child.expanded_vars.clone(),
        variable_paging: child.variable_paging.clone(),
        stop_hit_ids: child.stop_hit_ids.clone(),
        pending_bp_check: child.pending_bp_check.clone(),
        exception_info: child.exception_info.clone(),
        watch: Some(watch.to_vec()),
    }
}

fn restore_child_paused(
    child: &mut CompoundChild,
    watch: &mut Vec<WatchEntry>,
    snapshot: PausedStateSnapshot,
) {
    child.status = snapshot.status;
    child.stop_reason = snapshot.stop_reason;
    child.active_thread = snapshot.active_thread;
    child.stack = snapshot.stack;
    child.selected_frame = snapshot.selected_frame;
    child.scopes = snapshot.scopes;
    child.variables = snapshot.variables;
    child.expanded_vars = snapshot.expanded_vars;
    child.variable_paging = snapshot.variable_paging;
    child.stop_hit_ids = snapshot.stop_hit_ids;
    child.pending_bp_check = snapshot.pending_bp_check;
    child.exception_info = snapshot.exception_info;
    if let Some(saved_watch) = snapshot.watch {
        *watch = saved_watch;
    }
}

fn apply_function_breakpoint_response(
    breakpoints: &mut [FunctionBreakpoint],
    indices: &[usize],
    resp: &DapResponse,
) {
    let items = resp
        .decode_body::<dapts::request::SetFunctionBreakpoints>()
        .map(|response| response.breakpoints)
        .unwrap_or_default();
    for (pos, index) in indices.iter().enumerate() {
        let Some(bp) = breakpoints.get_mut(*index) else {
            continue;
        };
        if let Some(item) = items.get(pos) {
            let (verified, dap_id, message) = dap_breakpoint_summary(item);
            bp.verified = verified;
            bp.dap_id = dap_id;
            bp.message = message;
        } else {
            bp.verified = false;
            bp.dap_id = None;
            bp.message = None;
        }
    }
}

fn clear_function_breakpoints(breakpoints: &mut [FunctionBreakpoint], indices: &[usize]) {
    for index in indices {
        let Some(bp) = breakpoints.get_mut(*index) else {
            continue;
        };
        bp.verified = false;
        bp.dap_id = None;
        bp.message = None;
    }
}

fn apply_data_breakpoint_response(
    breakpoints: &mut [DataBreakpoint],
    indices: &[usize],
    resp: &DapResponse,
) {
    let items = resp
        .decode_body::<dapts::request::SetDataBreakpoints>()
        .map(|response| response.breakpoints)
        .unwrap_or_default();
    for (pos, index) in indices.iter().enumerate() {
        let Some(bp) = breakpoints.get_mut(*index) else {
            continue;
        };
        if let Some(item) = items.get(pos) {
            let (verified, dap_id, message) = dap_breakpoint_summary(item);
            bp.verified = verified;
            bp.dap_id = dap_id;
            bp.message = message;
        } else {
            bp.verified = false;
            bp.dap_id = None;
            bp.message = None;
        }
    }
}

fn clear_data_breakpoints(breakpoints: &mut [DataBreakpoint], indices: &[usize]) {
    for index in indices {
        let Some(bp) = breakpoints.get_mut(*index) else {
            continue;
        };
        bp.verified = false;
        bp.dap_id = None;
        bp.message = None;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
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
    EvaluateWatch(usize, String),
    EvaluateBpCondition,
    EvaluateBpLog,
    SetVariable,
    SetFunctionBreakpoints,
    SetDataBreakpoints,
    DataBreakpointInfo,
    ExceptionInfo,
    LoadedSources,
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
            TaskPlanState::Sequence { children, .. } | TaskPlanState::Parallel { children } => {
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
            TaskPlanState::Sequence { children, .. } | TaskPlanState::Parallel { children } => {
                for child in children {
                    child.collect_running_ids(out);
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DebugInputTarget {
    Launch,
    PreLaunch,
}

#[derive(Clone, Debug)]
pub struct PendingPreLaunch {
    pub config: LaunchConfig,
    pub resolved_inputs: BTreeMap<String, String>,
    /// Resolved `tasks.json` input values for the local preLaunched task plan.
    pub task_inputs: BTreeMap<String, String>,
    /// Remaining `tasks.json` inputs to prompt before the plan starts.
    pub task_input_queue: Vec<LaunchInput>,
    pub no_debug: bool,
    pub task_name: String,
    pub waiting_exit: bool,
    /// Local task plan with `dependsOrder` sequencing/parallel semantics.
    pub plan: Option<TaskPlanState>,
    /// Execution id for an extension-provider prelaunch task.
    pub provider_execution_id: Option<String>,
    /// The local task currently running (or the root/provider task name).
    pub active_task_name: String,
    /// Reverse `startDebugging` response deferred until the launch starts or
    /// fails/cancels.
    pub reverse: Option<PendingReverseResponse>,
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
    pub reverse: Option<PendingReverseResponse>,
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
    /// Reverse `startDebugging` response deferred until the descriptor target
    /// session(s) start or fail.
    pub reverse_response: Option<PendingReverseResponse>,
    /// Index in `compound_children` before reverse-started children; used to
    /// roll back only children started by this reverse request.
    pub reverse_start_index: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CompoundStartOutcome {
    Started,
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
    stop_hit_ids: Vec<i64>,
    pending_bp_check: Option<PendingBreakpointCheck>,
    pending_pause_rollbacks: HashMap<i64, PausedStateSnapshot>,
    pending_breakpoints: HashMap<i64, PendingBreakpointRequest>,
    pending_function_breakpoints: HashMap<i64, Vec<usize>>,
    pending_data_breakpoints: HashMap<i64, Vec<usize>>,
    initialized_sent: bool,
    launch_sent: bool,
    config_done_sent: bool,
    supports_config_done: bool,
    supports_function_breakpoints: bool,
    supports_data_breakpoints: bool,
    supports_conditional_breakpoints: bool,
    supports_hit_conditional_breakpoints: bool,
    supports_log_points: bool,
    supports_completions_request: bool,
    console_completion_triggers: Vec<String>,
    exception_filters: Vec<ExceptionFilter>,
    pub supports_exception_info_request: bool,
    pub supports_loaded_sources_request: bool,
    pub supports_step_back: bool,
    pub supports_stepping_granularity: bool,
    pub loaded_sources: Vec<DapLoadedSource>,
    pub exception_info: Option<DapExceptionInfo>,
}

impl CompoundChild {
    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            config_done: self.supports_config_done,
            completions: self.supports_completions_request,
            completion_triggers: self.console_completion_triggers.clone(),
            function_breakpoints: self.supports_function_breakpoints,
            data_breakpoints: self.supports_data_breakpoints,
            conditional_breakpoints: self.supports_conditional_breakpoints,
            hit_conditional_breakpoints: self.supports_hit_conditional_breakpoints,
            log_points: self.supports_log_points,
            exception_info: self.supports_exception_info_request,
            loaded_sources: self.supports_loaded_sources_request,
            step_back: self.supports_step_back,
            stepping_granularity: self.supports_stepping_granularity,
        }
    }

    fn clear_frames(&mut self) {
        self.stack.clear();
        self.selected_frame = None;
        self.scopes.clear();
        self.variables.clear();
        self.expanded_vars.clear();
        self.variable_paging.clear();
        self.pending
            .retain(|_, pending| !is_paused_scoped_pending(pending));
        self.pending_set_variables.clear();
        self.pending_bp_check = None;
        self.exception_info = None;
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
    pub pending_task_input_command: Option<(i64, String)>,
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
    /// Running sum of `output` line lengths, maintained incrementally so
    /// trimming does not re-scan the whole buffer on every log line.
    output_bytes: usize,
    /// True when the last debug output line was extended by `DebugConsole.append`
    /// and has not yet been terminated by a newline.
    console_partial: bool,
    /// Breakpoints with enabled/verified state, kept across sessions.
    pub breakpoints: BreakpointStore,
    pub function_breakpoints: Vec<FunctionBreakpoint>,
    pub data_breakpoints: Vec<DataBreakpoint>,
    pub exception_filters: Vec<ExceptionFilter>,
    pub loaded_sources: Vec<DapLoadedSource>,
    pub exception_info: Option<DapExceptionInfo>,
    pub supports_exception_info_request: bool,
    pub supports_loaded_sources_request: bool,
    pub supports_step_back: bool,
    pub supports_stepping_granularity: bool,
    pub supports_function_breakpoints: bool,
    pub supports_data_breakpoints: bool,
    supports_conditional_breakpoints: bool,
    supports_hit_conditional_breakpoints: bool,
    supports_log_points: bool,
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
    /// Extension `startDebugging` request awaiting a deferred success/failure
    /// ack after input prompts, provider resolution, preLaunchTask, or a
    /// descriptor round-trip complete.
    pub(crate) pending_ext_start_request: Option<i64>,
    client: Option<DapClient>,
    generation: u64,
    pending: HashMap<i64, DapPending>,
    pending_breakpoints: HashMap<i64, PendingBreakpointRequest>,
    pending_pause_rollbacks: HashMap<i64, PausedStateSnapshot>,
    pending_connects: HashMap<u64, PendingServerConnect>,
    next_connect_id: u64,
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
            pending_task_input_command: None,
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
            output_bytes: 0,
            console_partial: false,
            breakpoints: BreakpointStore::default(),
            function_breakpoints: Vec::new(),
            data_breakpoints: Vec::new(),
            exception_filters: Vec::new(),
            loaded_sources: Vec::new(),
            exception_info: None,
            supports_exception_info_request: false,
            supports_loaded_sources_request: false,
            supports_step_back: false,
            supports_stepping_granularity: false,
            supports_function_breakpoints: false,
            supports_data_breakpoints: false,
            supports_conditional_breakpoints: false,
            supports_hit_conditional_breakpoints: false,
            supports_log_points: true,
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
            pending_pause_rollbacks: HashMap::new(),
            pending_connects: HashMap::new(),
            next_connect_id: 1,
            pending_bp_check: None,
            stop_hit_ids: Vec::new(),
            initialized_sent: false,
            launch_sent: false,
            config_done_sent: false,
            supports_config_done: false,
            exthost_session_sent: None,
            exthost_breakpoints_sent: None,
            pending_ext_start_request: None,
        }
    }
}

impl DebugState {
    pub(crate) fn shutdown(&mut self) -> Vec<i64> {
        let active = self.is_active();
        if let Some(client) = self.client.take() {
            teardown_dap_client(client, active);
        }
        self.shutdown_compound_children();
        let deferred_acks = self.cancel_pending_reverse("debug session ended");
        self.pending_connects.clear();
        self.pending_descriptor = None;
        self.pending_provider = None;
        self.pending_prelaunch = None;
        self.pending_launch = None;
        self.pending_task_input_command = None;
        deferred_acks
    }

    pub(crate) fn shutdown_compound_children(&mut self) {
        for child in self.compound_children.drain(..) {
            let active = matches!(
                child.status,
                DebugStatus::Starting | DebugStatus::Running | DebugStatus::Paused
            );
            teardown_dap_client(child.client, active);
        }
        self.compound_stop_all = false;
        self.selected_session = None;
    }

    /// Cancel every in-flight launch/reverse request. Returns deferred
    /// extension `startDebugging` request ids that still need an error ack.
    fn cancel_pending_reverse(&mut self, reason: &str) -> Vec<i64> {
        let mut deferred_acks = Vec::new();
        if let Some(request_id) = self.pending_ext_start_request.take() {
            deferred_acks.push(request_id);
        }
        if let Some(pending) = self.pending_launch.take() {
            if let Some(reverse) = pending.reverse {
                respond_reverse_cancelled(reverse, reason);
            }
        }
        if let Some(pending) = self.pending_prelaunch.take() {
            if let Some(reverse) = pending.reverse {
                respond_reverse_cancelled(reverse, reason);
            }
        }
        if let Some(pending) = self.pending_provider.take() {
            if let Some(reverse) = pending.reverse {
                respond_reverse_cancelled(reverse, reason);
            }
        }
        if let Some(pending) = self.pending_descriptor.take() {
            if let Some(reverse) = pending.reverse_response {
                respond_reverse_cancelled(reverse, reason);
            }
        }
        for (_, pending) in self.pending_connects.drain() {
            match pending.target {
                PendingServerConnectTarget::Primary {
                    deferred_ext_ack: Some(request_id),
                    ..
                } => deferred_acks.push(request_id),
                PendingServerConnectTarget::Primary {
                    deferred_ext_ack: None,
                    ..
                } => {}
                PendingServerConnectTarget::Child {
                    reverse: Some(continuation),
                    ..
                } => respond_reverse_cancelled(continuation.response, reason),
                PendingServerConnectTarget::Child { reverse: None, .. } => {}
            }
        }
        deferred_acks
    }

    pub(crate) fn has_pending_start(&self) -> bool {
        self.pending_launch.is_some()
            || self.pending_launch_command.is_some()
            || self.pending_task_input_command.is_some()
            || self.pending_prelaunch.is_some()
            || self.pending_prelaunch_task_request.is_some()
            || self.pending_provider.is_some()
            || self.pending_descriptor.is_some()
            || !self.pending_connects.is_empty()
    }

    pub(crate) fn child_active(&self, index: usize) -> bool {
        self.compound_children.get(index).is_some_and(|child| {
            matches!(
                child.status,
                DebugStatus::Starting | DebugStatus::Running | DebugStatus::Paused
            )
        })
    }

    fn primary_capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            config_done: self.supports_config_done,
            completions: self.supports_completions_request,
            completion_triggers: self.console_completion_triggers.clone(),
            function_breakpoints: self.supports_function_breakpoints,
            data_breakpoints: self.supports_data_breakpoints,
            conditional_breakpoints: self.supports_conditional_breakpoints,
            hit_conditional_breakpoints: self.supports_hit_conditional_breakpoints,
            log_points: self.supports_log_points,
            exception_info: self.supports_exception_info_request,
            loaded_sources: self.supports_loaded_sources_request,
            step_back: self.supports_step_back,
            stepping_granularity: self.supports_stepping_granularity,
        }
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
        self.stack
            .iter()
            .find(|f| f.id == id)
            .or_else(|| self.stack.first())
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
        if expression.is_empty()
            || self.watch.len() >= MAX_WATCH_EXPRESSIONS
            || self.watch.iter().any(|w| w.expression == expression)
        {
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

    fn append_output_line(&mut self, line: String) {
        self.output_bytes = self.output_bytes.saturating_add(line.len());
        self.output.push(line);
    }

    fn append_to_last_output_line(&mut self, text: &str) {
        if let Some(last) = self.output.last_mut() {
            let before = last.len();
            append_bounded_line(last, text);
            self.output_bytes = self.output_bytes.saturating_add(last.len() - before);
        } else {
            self.append_output_line(bound_debug_line(text));
        }
    }

    pub(crate) fn clear_output(&mut self) {
        self.output.clear();
        self.output_bytes = 0;
        self.console_partial = false;
    }

    fn push_output(&mut self, text: &str) {
        let clean = strip_ansi(text).replace('\r', "");
        for line in clean.split('\n') {
            if line.is_empty() && clean.ends_with('\n') {
                continue;
            }
            let line = bound_debug_line(line);
            self.append_output_line(line);
        }
        self.trim_output();
        self.console_partial = false;
    }

    fn trim_output(&mut self) {
        if self.output.len() > MAX_DEBUG_OUTPUT {
            let drop = self.output.len() - MAX_DEBUG_OUTPUT;
            for line in self.output.drain(..drop) {
                self.output_bytes = self.output_bytes.saturating_sub(line.len());
            }
        }
        let mut drop = 0usize;
        while self.output_bytes > MAX_DEBUG_OUTPUT_BYTES && drop < self.output.len() {
            self.output_bytes = self.output_bytes.saturating_sub(self.output[drop].len());
            drop += 1;
        }
        if drop > 0 {
            self.output.drain(..drop);
        }
    }

    /// Append text from `vscode.debug.activeDebugConsole`: `appendLine` ends
    /// the current line (or extends an open `append` line), while `append`
    /// starts/continues the current partial line.
    pub(crate) fn push_console_append(&mut self, text: &str, newline: bool) {
        let clean = strip_ansi(text).replace('\r', "");
        if newline {
            if self.console_partial {
                self.append_to_last_output_line(&clean);
                self.console_partial = false;
                self.trim_output();
            } else {
                self.push_output(&format!("{clean}\n"));
            }
            return;
        }
        if clean.is_empty() {
            return;
        }
        if self.console_partial {
            self.append_to_last_output_line(&clean);
        } else {
            let line = bound_debug_line(&clean);
            self.append_output_line(line);
            self.console_partial = true;
        }
        self.trim_output();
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
        self.pending
            .retain(|_, pending| !is_paused_scoped_pending(pending));
        self.pending_set_variables.clear();
        self.pending_bp_check = None;
        self.exception_info = None;
        self.reset_watch_results();
    }

    fn clear_pending_requests(&mut self) {
        self.pending.clear();
        self.pending_breakpoints.clear();
        self.pending_pause_rollbacks.clear();
        self.pending_set_variables.clear();
        self.pending_function_breakpoints.clear();
        self.pending_data_breakpoints.clear();
        self.pending_data_breakpoint_requests.clear();
        self.pending_bp_check = None;
        self.stop_hit_ids.clear();
    }

    fn clear_session(&mut self) -> Vec<i64> {
        self.shutdown_compound_children();
        self.active_config = None;
        let deferred_acks = self.cancel_pending_reverse("debug session ended");
        self.pending_launch_command = None;
        self.pending_task_input_command = None;
        self.pending_prelaunch_task_request = None;
        self.selected_session = None;
        self.stack.clear();
        self.selected_frame = None;
        self.scopes.clear();
        self.variables.clear();
        self.variable_paging.clear();
        self.threads.clear();
        self.clear_pending_requests();
        self.function_condition_target = None;
        self.loaded_sources.clear();
        self.exception_info = None;
        self.supports_exception_info_request = false;
        self.supports_loaded_sources_request = false;
        self.supports_step_back = false;
        self.supports_stepping_granularity = false;
        self.supports_function_breakpoints = false;
        self.supports_data_breakpoints = false;
        self.supports_conditional_breakpoints = false;
        self.supports_hit_conditional_breakpoints = false;
        self.supports_log_points = true;
        self.expanded_vars.clear();
        self.set_variable_target = None;
        self.edit_watch_target = None;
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
        deferred_acks
    }
}

/// Append to a breakpoint logpoint expansion without letting a hostile
/// template or adapter consume unbounded memory before console trimming.
fn append_bounded_log_output(target: &mut String, text: &str) {
    if target.len() >= MAX_BREAKPOINT_LOG_OUTPUT_BYTES {
        return;
    }
    let room = MAX_BREAKPOINT_LOG_OUTPUT_BYTES - target.len();
    if text.len() <= room {
        target.push_str(text);
        return;
    }
    let mut end = room;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    target.push_str(&text[..end]);
}

/// Truncate a single debug console line on a UTF-8 boundary.
fn bound_debug_line(line: &str) -> String {
    if line.len() <= MAX_DEBUG_OUTPUT_LINE_BYTES {
        return line.to_string();
    }
    const MARKER: &str = "… [truncated]";
    let mut end = MAX_DEBUG_OUTPUT_LINE_BYTES.saturating_sub(MARKER.len());
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + MARKER.len());
    out.push_str(&line[..end]);
    out.push_str(MARKER);
    out
}

fn append_bounded_line(target: &mut String, text: &str) {
    if target.len() >= MAX_DEBUG_OUTPUT_LINE_BYTES {
        return;
    }
    if target.len() + text.len() <= MAX_DEBUG_OUTPUT_LINE_BYTES {
        target.push_str(text);
        return;
    }
    const MARKER: &str = "… [truncated]";
    let room = MAX_DEBUG_OUTPUT_LINE_BYTES.saturating_sub(target.len());
    if room <= MARKER.len() {
        let mut keep = MAX_DEBUG_OUTPUT_LINE_BYTES.saturating_sub(MARKER.len());
        while keep > 0 && !target.is_char_boundary(keep) {
            keep -= 1;
        }
        target.truncate(keep);
        target.push_str(MARKER);
        return;
    }
    let mut end = (room - MARKER.len()).min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    target.push_str(&text[..end]);
    target.push_str(MARKER);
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
            self.status_message =
                Some("Cannot set an inline breakpoint in an untitled buffer".into());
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
            format!(
                "Inline breakpoint added at line {}:{}",
                line + 1,
                column + 1
            )
        } else {
            format!(
                "Inline breakpoint removed at line {}:{}",
                line + 1,
                column + 1
            )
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

    pub(crate) fn debug_send_breakpoints_for(&mut self, path: &Path) {
        let path = normalize_debug_path(path);
        if let Some(client) = self.debug.client.clone() {
            if self.debug.config_done_sent {
                let caps = self.debug.primary_capabilities();
                let (args, snapshot) =
                    breakpoint_request_with_caps(&self.debug.breakpoints, &path, &caps);
                let seq = client.request_typed::<dapts::request::SetBreakpoints>(&args);
                self.debug.pending.insert(seq, DapPending::Ignore);
                self.debug.pending_breakpoints.insert(seq, snapshot);
            }
        }
        for index in 0..self.debug.compound_children.len() {
            if !self.debug.child_active(index) {
                continue;
            }
            if !self.debug.compound_children[index].config_done_sent {
                continue;
            }
            let caps = self.debug.compound_children[index].capabilities();
            let (args, snapshot) =
                breakpoint_request_with_caps(&self.debug.breakpoints, &path, &caps);
            let client = self.debug.compound_children[index].client.clone();
            let seq = client.request_typed::<dapts::request::SetBreakpoints>(&args);
            if let Some(child) = self.debug.compound_children.get_mut(index) {
                child.pending.insert(seq, DapPending::Ignore);
                child.pending_breakpoints.insert(seq, snapshot);
            }
        }
    }

    fn debug_send_all_breakpoints(&mut self) {
        for path in self.debug.breakpoints.paths() {
            self.debug_send_breakpoints_for(&path);
        }
    }

    fn debug_apply_breakpoint_response(
        &mut self,
        request: &PendingBreakpointRequest,
        resp: &DapResponse,
    ) {
        let items = resp
            .decode_body::<dapts::request::SetBreakpoints>()
            .map(|response| response.breakpoints)
            .unwrap_or_default();
        let mut updates: Vec<(usize, Option<usize>, bool)> = Vec::new();
        let mut ids: Vec<(usize, Option<usize>, i64)> = Vec::new();
        for (i, item) in items.iter().enumerate() {
            let requested = request.breakpoints.get(i);
            let line = requested
                .map(|bp| bp.line)
                .or_else(|| item.line.map(dap_zero_based_line));
            let Some(line) = line else {
                continue;
            };
            let column = match requested {
                Some(bp) => bp.column,
                None => item.column.map(dap_zero_based_line),
            };
            updates.push((line, column, item.verified));
            if let Some(id) = item.id.and_then(dap_i64_from_u64) {
                ids.push((line, column, id));
            }
        }
        self.debug
            .breakpoints
            .apply_verified_entries(&request.path, &updates);
        for (line, column, id) in ids {
            self.debug
                .breakpoints
                .set_dap_id_at(&request.path, line, column, id);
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
        if !self.debug.exception_filters.is_empty() {
            let args = exception_filter_args(&self.debug.exception_filters);
            let seq = client.request_typed::<dapts::request::SetExceptionBreakpoints>(&args);
            self.debug.pending.insert(seq, DapPending::Ignore);
        }
        if self.debug.supports_function_breakpoints {
            self.debug_send_function_breakpoints();
        }
        if self.debug.supports_data_breakpoints {
            self.debug_send_data_breakpoints();
        }
        self.debug_send_all_breakpoints();
        if self.debug.supports_config_done {
            let seq = client.request_typed::<dapts::request::ConfigurationDone>(
                &dapts::ConfigurationDoneArguments,
            );
            self.debug
                .pending
                .insert(seq, DapPending::ConfigurationDone);
        }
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

    fn debug_send_exception_breakpoints(&mut self) {
        for child in &mut self.debug.compound_children {
            for child_filter in &mut child.exception_filters {
                if let Some(primary) = self
                    .debug
                    .exception_filters
                    .iter()
                    .find(|filter| filter.id == child_filter.id)
                {
                    child_filter.selected = primary.selected;
                }
            }
        }
        if self.debug.config_done_sent
            && self.debug.client.is_some()
            && !self.debug.exception_filters.is_empty()
        {
            let args = exception_filter_args(&self.debug.exception_filters);
            if let Some(client) = self.debug.client.clone() {
                let seq = client.request_typed::<dapts::request::SetExceptionBreakpoints>(&args);
                self.debug.pending.insert(seq, DapPending::Ignore);
            }
        }
        for index in 0..self.debug.compound_children.len() {
            if !self.debug.child_active(index) {
                continue;
            }
            let child = &self.debug.compound_children[index];
            if !child.config_done_sent || child.exception_filters.is_empty() {
                continue;
            }
            let args = exception_filter_args(&child.exception_filters);
            let client = child.client.clone();
            let seq = client.request_typed::<dapts::request::SetExceptionBreakpoints>(&args);
            self.debug.compound_children[index]
                .pending
                .insert(seq, DapPending::Ignore);
        }
    }

    pub(crate) fn debug_toggle_exception_filter(&mut self, index: usize, cx: &mut Context<Self>) {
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

    fn debug_send_function_breakpoints(&mut self) {
        if !self.debug.supports_function_breakpoints {
            return;
        }
        let enabled_indices: Vec<usize> = self
            .debug
            .function_breakpoints
            .iter()
            .enumerate()
            .filter(|(_, bp)| bp.enabled)
            .map(|(index, _)| index)
            .collect();
        if self.debug.config_done_sent {
            let caps = self.debug.primary_capabilities();
            let args = function_breakpoint_args_with_caps(&self.debug.function_breakpoints, &caps);
            if let Some(client) = self.debug.client.clone() {
                let seq = client.request_typed::<dapts::request::SetFunctionBreakpoints>(&args);
                self.debug
                    .pending
                    .insert(seq, DapPending::SetFunctionBreakpoints);
                self.debug
                    .pending_function_breakpoints
                    .insert(seq, enabled_indices.clone());
            }
        }
        for index in 0..self.debug.compound_children.len() {
            if !self.debug.child_active(index) {
                continue;
            }
            let child = &self.debug.compound_children[index];
            if !child.config_done_sent || !child.supports_function_breakpoints {
                continue;
            }
            let caps = child.capabilities();
            let args = function_breakpoint_args_with_caps(&self.debug.function_breakpoints, &caps);
            let client = child.client.clone();
            let seq = client.request_typed::<dapts::request::SetFunctionBreakpoints>(&args);
            let child = &mut self.debug.compound_children[index];
            child
                .pending
                .insert(seq, DapPending::SetFunctionBreakpoints);
            child
                .pending_function_breakpoints
                .insert(seq, enabled_indices.clone());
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

    pub(crate) fn debug_add_function_breakpoint(&mut self, name: &str, cx: &mut Context<Self>) {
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
            self.status_message = Some(format!("Removed function breakpoint: {}", removed.name));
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

    pub(crate) fn debug_submit_function_condition(&mut self, value: &str, cx: &mut Context<Self>) {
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

    fn debug_send_data_breakpoints(&mut self) {
        if !self.debug.supports_data_breakpoints {
            return;
        }
        let enabled_indices: Vec<usize> = self
            .debug
            .data_breakpoints
            .iter()
            .enumerate()
            .filter(|(_, bp)| bp.enabled)
            .map(|(index, _)| index)
            .collect();
        if self.debug.config_done_sent {
            let args = data_breakpoint_args(&self.debug.data_breakpoints);
            if let Some(client) = self.debug.client.clone() {
                let seq = client.request_typed::<dapts::request::SetDataBreakpoints>(&args);
                self.debug
                    .pending
                    .insert(seq, DapPending::SetDataBreakpoints);
                self.debug
                    .pending_data_breakpoints
                    .insert(seq, enabled_indices.clone());
            }
        }
        for index in 0..self.debug.compound_children.len() {
            if !self.debug.child_active(index) {
                continue;
            }
            let child = &self.debug.compound_children[index];
            if !child.config_done_sent || !child.supports_data_breakpoints {
                continue;
            }
            let args = data_breakpoint_args(&self.debug.data_breakpoints);
            let client = child.client.clone();
            let seq = client.request_typed::<dapts::request::SetDataBreakpoints>(&args);
            let child = &mut self.debug.compound_children[index];
            child.pending.insert(seq, DapPending::SetDataBreakpoints);
            child
                .pending_data_breakpoints
                .insert(seq, enabled_indices.clone());
        }
    }

    pub(crate) fn debug_prompt_add_data_breakpoint(&mut self) {
        self.open_input(InputPurpose::DebugDataBreakpoint, "Add Data Breakpoint", "");
    }

    pub(crate) fn debug_add_data_breakpoint_by_name(&mut self, name: &str, cx: &mut Context<Self>) {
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
            self.status_message = Some("Data breakpoints are not supported by this adapter".into());
            cx.notify();
            return;
        }
        let Some(args) = dap_data_breakpoint_info_args(name, variables_reference) else {
            self.status_message = Some("Data breakpoint request has an invalid reference".into());
            cx.notify();
            return;
        };
        if let Some(index) = self.debug.selected_session {
            let Some(child) = self.debug.compound_children.get(index) else {
                return;
            };
            let client = child.client.clone();
            let seq = client.request_typed::<dapts::request::DataBreakpointInfo>(&args);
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
            let seq = client.request_typed::<dapts::request::DataBreakpointInfo>(&args);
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
        resp: &DapResponse,
        fallback_name: &str,
        cx: &mut Context<Self>,
    ) {
        let Ok(info) = resp.decode_body::<dapts::request::DataBreakpointInfo>() else {
            let msg = format!("Cannot set data breakpoint for {fallback_name}: invalid response");
            self.debug.push_output(&msg);
            self.status_message = Some(msg);
            return;
        };
        let data_id = info
            .data_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let Some(data_id) = data_id else {
            let detail = if info.description.trim().is_empty() {
                "data breakpoint is not available"
            } else {
                info.description.trim()
            };
            let msg = format!("Cannot set data breakpoint for {fallback_name}: {detail}");
            self.debug.push_output(&msg);
            self.status_message = Some(msg);
            return;
        };
        let description = if info.description.trim().is_empty() {
            format!("Data breakpoint {fallback_name}")
        } else {
            info.description.trim().to_string()
        };
        let access_types: Vec<String> = info
            .access_types
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .copied()
            .map(dap_data_access_type_label)
            .map(str::to_string)
            .collect();
        let access_type = if access_types.iter().any(|a| a == "write") {
            Some("write".to_string())
        } else if access_types.iter().any(|a| a == "readWrite") {
            Some("readWrite".to_string())
        } else {
            access_types.first().cloned()
        };
        if let Some(existing) = self
            .debug
            .data_breakpoints
            .iter_mut()
            .find(|bp| bp.data_id == data_id && bp.access_type == access_type)
        {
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

    pub(crate) fn debug_remove_data_breakpoint(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.debug.data_breakpoints.len() {
            let removed = self.debug.data_breakpoints.remove(index);
            self.status_message = Some(format!("Removed data breakpoint: {}", removed.description));
            self.debug_send_data_breakpoints();
            self.schedule_session_save();
        }
        cx.notify();
    }

    pub(crate) fn debug_toggle_data_breakpoint(&mut self, index: usize, cx: &mut Context<Self>) {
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

    /// `workbench.action.debug.selectandstart` with an optional debug type.
    /// bucode has no dynamic configuration provider `pick()` yet, so fall back
    /// to the debug configuration palette, preselecting a matching config.
    pub(crate) fn debug_select_and_start(&mut self, debug_type: Option<&str>) {
        self.debug_open_config_palette();
        let Some(debug_type) = debug_type else {
            return;
        };
        let matching = self
            .debug
            .configs
            .iter()
            .position(|config| config.kind.eq_ignore_ascii_case(debug_type))
            .or_else(|| {
                self.debug
                    .configs
                    .iter()
                    .position(|config| config.name.eq_ignore_ascii_case(debug_type))
            });
        let Some(config_idx) = matching else {
            return;
        };
        let Overlay::Palette(state) = &mut self.overlay else {
            return;
        };
        if let Some(pos) = state.items.iter().position(|item| {
            matches!(&item.payload, PalettePayload::DebugConfig(idx) if *idx == config_idx)
        }) {
            state.selected = pos;
        }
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
        let Some(args) = dap_variables_page_args(variables_reference, start, filter) else {
            return false;
        };
        let seq = client.request_typed::<dapts::request::Variables>(&args);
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
        let Some(args) = dap_variables_page_args(variables_reference, start, filter) else {
            return false;
        };
        let seq = client.request_typed::<dapts::request::Variables>(&args);
        if let Some(child) = self.debug.compound_children.get_mut(index) {
            child.pending.insert(
                seq,
                DapPending::VariablesPage(variables_reference, start, filter),
            );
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
                if paged
                    && !self
                        .debug
                        .variable_paging
                        .contains_key(&variables_reference)
                {
                    paged = false;
                }
                if !paged {
                    if let Some(client) = self.debug.client.clone() {
                        if let Some(args) = dap_variables_args(variables_reference) {
                            let seq = client.request_typed::<dapts::request::Variables>(&args);
                            self.debug
                                .pending
                                .insert(seq, DapPending::Variables(variables_reference));
                        }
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
                    if let Some(args) = dap_variables_args(variables_reference) {
                        let seq = client.request_typed::<dapts::request::Variables>(&args);
                        if let Some(child) = self.debug.compound_children.get_mut(index) {
                            child
                                .pending
                                .insert(seq, DapPending::Variables(variables_reference));
                        }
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

    pub fn debug_load_more_variables(&mut self, variables_reference: i64, cx: &mut Context<Self>) {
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
                self.debug_child_request_variable_page(index, variables_reference, start, filter);
            }
            cx.notify();
            return;
        }
        let Some(paging) = self
            .debug
            .variable_paging
            .get(&variables_reference)
            .cloned()
        else {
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
        self.open_input(
            InputPurpose::DebugEditWatch,
            "Edit Watch Expression",
            expression,
        );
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
            let Some(args) = dap_set_variable_args(variables_reference, name, value) else {
                self.status_message = Some("Set variable has an invalid reference".into());
                cx.notify();
                return;
            };
            let client = child.client.clone();
            let seq = client.request_typed::<dapts::request::SetVariable>(&args);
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
        let Some(args) = dap_set_variable_args(variables_reference, name, value) else {
            self.status_message = Some("Set variable has an invalid reference".into());
            cx.notify();
            return;
        };
        let seq = client.request_typed::<dapts::request::SetVariable>(&args);
        self.debug.pending.insert(seq, DapPending::SetVariable);
        self.debug
            .pending_set_variables
            .insert(seq, (variables_reference, name.to_string()));
        cx.notify();
    }

    pub(crate) fn debug_submit_set_variable(&mut self, value: &str, cx: &mut Context<Self>) {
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
            self.debug.push_output(&format!(
                "[debug] provideDebugConfigurations failed: {error}"
            ));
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

    pub(crate) fn debug_open_launch_json(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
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
    pub(crate) fn start_debugging_selected(&mut self, no_debug: bool, cx: &mut Context<Self>) {
        let Some(config) = self.debug.config().cloned() else {
            self.sidebar = SidebarView::Run;
            self.sidebar_visible = true;
            self.focus = FocusArea::Explorer;
            let msg = match &self.debug.config_error {
                Some(err) => format!("Run and Debug: invalid launch.json ({err})"),
                None => {
                    "Run and Debug: no launch configuration. Add .vscode/launch.json.".to_string()
                }
            };
            self.status_message = Some(msg);
            cx.notify();
            return;
        };
        self.debug_begin_launch(config, no_debug, cx);
    }

    fn debug_show_launch_error(&mut self, msg: String, cx: &mut Context<Self>) {
        self.debug.push_output(&msg);
        self.status_message = Some(msg.clone());
        self.sidebar = SidebarView::Run;
        self.sidebar_visible = true;
        if let Some(request_id) = self.debug.pending_ext_start_request.take() {
            self.sync_exthost_debug();
            self.send_debug_ack(request_id, false, Some(msg), None);
        }
        cx.notify();
    }

    fn debug_request_provider_resolution(
        &mut self,
        configuration: Value,
        folder: Option<PathBuf>,
        substituted: bool,
        stage: ProviderResolveStage,
        reverse: Option<PendingReverseResponse>,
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
        self.debug.pending_provider = Some(PendingProviderResolve {
            request_id,
            stage,
            reverse,
        });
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
        let reverse = pending.reverse;
        if let Some(error) = error {
            let message = format!("Debug configuration provider failed: {error}");
            if let Some(reverse) = reverse {
                self.debug_fail_reverse_launch(reverse, message, cx);
            } else {
                self.debug_show_launch_error(message, cx);
            }
            return;
        }
        let Some(value) = configuration else {
            if let Some(reverse) = reverse {
                self.debug_fail_reverse_launch(
                    reverse,
                    "Debug configuration was cancelled".into(),
                    cx,
                );
            } else {
                let message = "Debug configuration was cancelled".to_string();
                self.status_message = Some(message.clone());
                self.sidebar = SidebarView::Run;
                self.sidebar_visible = true;
                if let Some(request_id) = self.debug.pending_ext_start_request.take() {
                    self.sync_exthost_debug();
                    self.send_debug_ack(request_id, false, Some(message), None);
                }
                cx.notify();
            }
            return;
        };
        match pending.stage {
            ProviderResolveStage::Raw { config, no_debug } => {
                let Some(resolved) = parse_configuration_value(&value, config.source.as_deref())
                else {
                    let message = "Debug configuration provider returned an invalid configuration";
                    if let Some(reverse) = reverse {
                        self.debug_fail_reverse_launch(reverse, message.into(), cx);
                    } else {
                        self.debug_show_launch_error(message.into(), cx);
                    }
                    return;
                };
                if let Some(reverse) = reverse {
                    self.debug_reverse_begin_resolved(reverse, resolved, no_debug, false, cx);
                } else {
                    self.debug_begin_launch_resolved(resolved, no_debug, false, cx);
                }
            }
            ProviderResolveStage::Substituted {
                resolved_inputs,
                no_debug,
            } => {
                let Some(mut resolved) = parse_configuration_value(&value, None) else {
                    let message = "Debug configuration provider returned an invalid configuration";
                    if let Some(reverse) = reverse {
                        self.debug_fail_reverse_launch(reverse, message.into(), cx);
                    } else {
                        self.debug_show_launch_error(message.into(), cx);
                    }
                    return;
                };
                resolved.mark_variables_resolved();
                if let Some(reverse) = reverse {
                    self.debug_reverse_execute_launch_after_substitution(
                        reverse,
                        resolved,
                        resolved_inputs,
                        no_debug,
                        cx,
                    );
                } else {
                    self.debug_execute_launch_after_substitution(
                        resolved,
                        resolved_inputs,
                        no_debug,
                        cx,
                    );
                }
            }
        }
    }

    fn debug_begin_launch(&mut self, config: LaunchConfig, no_debug: bool, cx: &mut Context<Self>) {
        if !config.is_compound() && self.exthost_ready {
            let root = self.workspace.root.clone();
            let stage = ProviderResolveStage::Raw {
                config: config.clone(),
                no_debug,
            };
            if self.debug_request_provider_resolution(config.raw.clone(), root, false, stage, None)
            {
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
                self.debug_execute_launch_after_substitution(config, BTreeMap::new(), no_debug, cx);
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

    fn debug_fail_reverse_launch(
        &mut self,
        reverse: PendingReverseResponse,
        message: String,
        cx: &mut Context<Self>,
    ) {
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
        cx.notify();
    }

    fn debug_reverse_begin_resolved(
        &mut self,
        reverse: PendingReverseResponse,
        config: LaunchConfig,
        no_debug: bool,
        skip_provider_hooks: bool,
        cx: &mut Context<Self>,
    ) {
        let mut source_configs = Vec::new();
        if config.is_compound() {
            if config.compound.is_empty() {
                self.debug_fail_reverse_launch(
                    reverse,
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
                        self.debug_fail_reverse_launch(
                            reverse,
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
                    self.debug_fail_reverse_launch(
                        reverse,
                        format!("Launch input '{id}' is not defined in launch.json"),
                        cx,
                    );
                    return;
                }
            }
        }
        if queue.is_empty() {
            if skip_provider_hooks {
                self.debug_reverse_execute_launch_after_substitution(
                    reverse,
                    config,
                    BTreeMap::new(),
                    no_debug,
                    cx,
                );
            } else {
                self.debug_reverse_execute_launch(reverse, config, BTreeMap::new(), no_debug, cx);
            }
            return;
        }
        self.debug.pending_launch = Some(PendingLaunch {
            config,
            no_debug,
            queue,
            resolved: BTreeMap::new(),
            reverse: Some(reverse),
            skip_provider_hooks,
        });
        self.debug_prompt_next_launch_input(cx);
    }

    fn debug_reverse_execute_launch(
        &mut self,
        reverse: PendingReverseResponse,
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
                Some(reverse.clone()),
            ) {
                self.status_message =
                    Some(format!("Resolving debug configuration '{}'", config.name));
                cx.notify();
                return;
            }
        }
        self.debug_reverse_execute_launch_after_substitution(
            reverse,
            config,
            resolved_inputs,
            no_debug,
            cx,
        );
    }

    fn debug_reverse_execute_launch_after_substitution(
        &mut self,
        reverse: PendingReverseResponse,
        config: LaunchConfig,
        resolved_inputs: BTreeMap<String, String>,
        no_debug: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(task_name) = resolved_prelaunch_task_name(
            &config,
            &resolved_inputs,
            self.workspace.root.as_deref(),
            self.active_doc().and_then(|o| o.doc.path.as_deref()),
        ) {
            if self.debug.pending_prelaunch.is_some() {
                self.debug_fail_reverse_launch(
                    reverse,
                    "another pre-launch task is already running".into(),
                    cx,
                );
                return;
            }
            self.debug.pending_prelaunch = Some(PendingPreLaunch {
                config,
                resolved_inputs,
                task_inputs: BTreeMap::new(),
                task_input_queue: Vec::new(),
                no_debug,
                task_name: task_name.clone(),
                waiting_exit: false,
                plan: None,
                provider_execution_id: None,
                active_task_name: task_name.clone(),
                reverse: Some(reverse),
            });
            self.debug_prelaunch_start_task(&task_name, cx);
            return;
        }
        self.debug_start_reverse_targets(reverse, config, resolved_inputs, no_debug, cx);
    }

    fn debug_start_reverse_targets(
        &mut self,
        reverse: PendingReverseResponse,
        config: LaunchConfig,
        resolved_inputs: BTreeMap<String, String>,
        no_debug: bool,
        cx: &mut Context<Self>,
    ) {
        let root = self.workspace.root.clone();
        let active_file = self.active_doc().and_then(|o| o.doc.path.clone());
        let (targets, stop_all) = if config.is_compound() {
            let mut members = Vec::new();
            if config.compound.is_empty() {
                self.debug_fail_reverse_launch(
                    reverse,
                    format!("Compound '{}' has no configurations", config.name),
                    cx,
                );
                return;
            }
            for name in &config.compound {
                let Some(member) = self
                    .debug
                    .configs
                    .iter()
                    .find(|cfg| cfg.name == *name && !cfg.is_compound())
                    .cloned()
                else {
                    self.debug_fail_reverse_launch(
                        reverse,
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
            (members, config.stop_all)
        } else {
            (
                vec![resolve_launch_config(
                    &config,
                    root.as_deref(),
                    active_file.as_deref(),
                    &resolved_inputs,
                )],
                false,
            )
        };
        if targets.is_empty() {
            self.debug_fail_reverse_launch(
                reverse,
                format!("Compound '{}' has no configurations", config.name),
                cx,
            );
            return;
        }
        let start_index = self.debug.compound_children.len();
        self.debug_start_reverse_child_sequence(
            reverse,
            targets,
            no_debug,
            stop_all,
            start_index,
            cx,
        );
    }

    fn debug_start_reverse_child_sequence(
        &mut self,
        response: PendingReverseResponse,
        mut members: Vec<LaunchConfig>,
        no_debug: bool,
        stop_all: bool,
        start_index: usize,
        cx: &mut Context<Self>,
    ) {
        if members.is_empty() {
            if stop_all {
                self.debug.compound_stop_all = true;
            }
            response
                .client
                .respond(response.request_seq, &response.command, true, None, None);
            cx.notify();
            return;
        }
        let first = members.remove(0);
        let continuation = ReverseConnectContinuation {
            remaining: members,
            no_debug,
            stop_all,
            response,
            start_index,
        };
        if self.exthost_ready
            && self.debug_request_reverse_descriptor(
                first.clone(),
                no_debug,
                continuation.clone(),
                cx,
            )
        {
            self.status_message = Some(format!("Resolving debug adapter for '{}'", first.name));
            cx.notify();
            return;
        }
        match self.debug_adapter_spec(&first) {
            Ok(spec) => {
                let _ = self.start_compound_child_with_spec(
                    first,
                    no_debug,
                    spec,
                    Some(continuation),
                    cx,
                );
            }
            Err(message) => {
                let message = format!("[{}] {message}", first.name);
                self.debug_fail_reverse_continuation(continuation, message, cx);
            }
        }
    }

    fn debug_advance_reverse_continuation(
        &mut self,
        continuation: ReverseConnectContinuation,
        cx: &mut Context<Self>,
    ) {
        if continuation.remaining.is_empty() {
            if continuation.stop_all {
                self.debug.compound_stop_all = true;
            }
            continuation.response.client.respond(
                continuation.response.request_seq,
                &continuation.response.command,
                true,
                None,
                None,
            );
            cx.notify();
            return;
        }
        self.debug_start_reverse_child_sequence(
            continuation.response,
            continuation.remaining,
            continuation.no_debug,
            continuation.stop_all,
            continuation.start_index,
            cx,
        );
    }

    fn debug_rollback_reverse_children(&mut self, start_index: usize) {
        while self.debug.compound_children.len() > start_index {
            if let Some(child) = self.debug.compound_children.pop() {
                let active = matches!(
                    child.status,
                    DebugStatus::Starting | DebugStatus::Running | DebugStatus::Paused
                );
                teardown_dap_client(child.client, active);
            }
        }
        if self
            .debug
            .selected_session
            .is_some_and(|selected| selected >= self.debug.compound_children.len())
        {
            self.debug.selected_session = None;
        }
    }

    fn debug_fail_reverse_continuation(
        &mut self,
        continuation: ReverseConnectContinuation,
        message: String,
        cx: &mut Context<Self>,
    ) {
        self.debug_rollback_reverse_children(continuation.start_index);
        self.debug
            .push_output(&format!("[startDebugging] {message}"));
        self.status_message = Some(message.clone());
        continuation.response.client.respond(
            continuation.response.request_seq,
            &continuation.response.command,
            false,
            None,
            Some(&message),
        );
        cx.notify();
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
                    if pending.skip_provider_hooks {
                        self.debug_reverse_execute_launch_after_substitution(
                            reverse,
                            pending.config,
                            pending.resolved,
                            pending.no_debug,
                            cx,
                        );
                    } else {
                        self.debug_reverse_execute_launch(
                            reverse,
                            pending.config,
                            pending.resolved,
                            pending.no_debug,
                            cx,
                        );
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
        let resolved_inputs = self
            .debug
            .pending_launch
            .as_ref()
            .map(|pending| pending.resolved.clone())
            .unwrap_or_default();
        self.debug_present_input(
            input,
            DebugInputTarget::Launch,
            &resolved_inputs,
            cx,
        );
    }

    fn debug_prompt_next_prelaunch_input(&mut self, cx: &mut Context<Self>) {
        let Some(input) = self
            .debug
            .pending_prelaunch
            .as_ref()
            .and_then(|pending| pending.task_input_queue.first())
            .cloned()
        else {
            self.debug_prelaunch_drive(cx);
            return;
        };
        let resolved_inputs = self
            .debug
            .pending_prelaunch
            .as_ref()
            .map(|pending| pending.task_inputs.clone())
            .unwrap_or_default();
        self.debug_present_input(
            input,
            DebugInputTarget::PreLaunch,
            &resolved_inputs,
            cx,
        );
    }

    fn debug_present_input(
        &mut self,
        input: LaunchInput,
        target: DebugInputTarget,
        resolved_inputs: &BTreeMap<String, String>,
        cx: &mut Context<Self>,
    ) {
        let root = self.workspace.root.clone();
        let active_file = self.active_doc().and_then(|o| o.doc.path.clone());
        let sub = |text: &str| {
            substitute_launch_vars_with_inputs(
                text,
                root.as_deref(),
                active_file.as_deref(),
                resolved_inputs,
            )
        };
        let label = match target {
            DebugInputTarget::Launch => "Launch input",
            DebugInputTarget::PreLaunch => "Task input",
        };
        match input.kind.as_str() {
            "promptString" => {
                let title = input
                    .description
                    .clone()
                    .filter(|text| !text.is_empty())
                    .unwrap_or_else(|| input.id.clone());
                let default = input.default.as_deref().map(sub).unwrap_or_default();
                let placeholder = input
                    .description
                    .clone()
                    .filter(|text| !text.is_empty())
                    .unwrap_or_else(|| "Type a value and press Enter".to_string());
                self.cancel_ext_ui_prompts();
                let cursor = default.chars().count();
                self.overlay = Overlay::Input(super::InputState {
                    title,
                    value: default,
                    cursor,
                    anchor: None,
                    placeholder,
                    purpose: InputPurpose::DebugLaunchInput,
                    password: input.password,
                    validation_message: None,
                });
                self.focus = FocusArea::Input;
            }
            "pickString" => {
                if input.options.is_empty() {
                    self.debug_fail_input(
                        target,
                        format!("{label} '{}' has no options", input.id),
                        cx,
                    );
                    return;
                }
                self.open_palette(PaletteMode::DebugInputPick);
                if let Some(default) = input.default.as_deref() {
                    let default_value = sub(default);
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
                    self.debug_fail_input(
                        target,
                        format!("{label} '{}' is missing a command", input.id),
                        cx,
                    );
                    return;
                };
                let command = sub(command);
                let args_value = resolve_launch_value(
                    &input.args,
                    root.as_deref(),
                    active_file.as_deref(),
                    resolved_inputs,
                );
                let args = match args_value {
                    Value::Array(items) => items,
                    Value::Null => Vec::new(),
                    other => vec![other],
                };
                match self.request_extension_command_value(&command, args) {
                    Some(request_id) => {
                        match target {
                            DebugInputTarget::Launch => {
                                self.debug.pending_launch_command =
                                    Some((request_id, input.id.clone()));
                            }
                            DebugInputTarget::PreLaunch => {
                                self.debug.pending_task_input_command =
                                    Some((request_id, input.id.clone()));
                            }
                        }
                        self.status_message = Some(match target {
                            DebugInputTarget::Launch => {
                                format!("Running launch input command: {command}")
                            }
                            DebugInputTarget::PreLaunch => {
                                format!("Running task input command: {command}")
                            }
                        });
                    }
                    None => {
                        self.debug_fail_input(
                            target,
                            format!(
                                "{label} '{}' requires extension command '{}', but the extension host is not ready",
                                input.id, command
                            ),
                            cx,
                        );
                        return;
                    }
                }
            }
            other => {
                self.debug_fail_input(
                    target,
                    format!("{label} '{}' has unsupported type '{other}'", input.id),
                    cx,
                );
                return;
            }
        }
        cx.notify();
    }

    fn debug_fail_input(
        &mut self,
        target: DebugInputTarget,
        message: String,
        cx: &mut Context<Self>,
    ) {
        match target {
            DebugInputTarget::Launch => self.debug_fail_pending_launch(message, cx),
            DebugInputTarget::PreLaunch => self.debug_prelaunch_task_failed(message, cx),
        }
    }

    pub(crate) fn debug_cancel_pending_launch(&mut self) {
        self.debug.pending_launch_command = None;
        let task_input_pending = self.debug.pending_task_input_command.is_some()
            || self
                .debug
                .pending_prelaunch
                .as_ref()
                .is_some_and(|pending| !pending.task_input_queue.is_empty());
        self.debug.pending_task_input_command = None;
        let mut cancelled = false;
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
            cancelled = true;
        }
        if task_input_pending {
            if let Some(pending) = self.debug.pending_prelaunch.take() {
                if let Some(reverse) = pending.reverse {
                    reverse.client.respond(
                        reverse.request_seq,
                        &reverse.command,
                        false,
                        None,
                        Some("preLaunchTask cancelled"),
                    );
                }
                self.status_message = Some("Task input cancelled".into());
                cancelled = true;
            }
        }
        if cancelled || self.debug.pending_ext_start_request.is_some() {
            if let Some(request_id) = self.debug.pending_ext_start_request.take() {
                self.sync_exthost_debug();
                self.send_debug_ack(
                    request_id,
                    false,
                    Some("startDebugging cancelled".into()),
                    None,
                );
            }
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

    fn debug_command_result_string(result: Option<Value>) -> String {
        match result {
            Some(Value::String(text)) => text,
            Some(Value::Number(number)) => number.to_string(),
            Some(Value::Bool(flag)) => flag.to_string(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        }
    }

    pub(crate) fn debug_command_input_result(
        &mut self,
        request_id: i64,
        ok: bool,
        error: Option<String>,
        result: Option<Value>,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some((pending_id, input_id)) = self.debug.pending_launch_command.clone() {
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
            let value = Self::debug_command_result_string(result);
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
            return true;
        }
        let Some((pending_id, input_id)) = self.debug.pending_task_input_command.clone() else {
            return false;
        };
        if pending_id != request_id {
            return false;
        }
        self.debug.pending_task_input_command = None;
        if !ok {
            let msg = error.unwrap_or_else(|| "unknown error".into());
            self.debug_prelaunch_task_failed(
                format!("Task input '{input_id}' command failed: {msg}"),
                cx,
            );
            return true;
        }
        let value = Self::debug_command_result_string(result);
        let matches_front = self
            .debug
            .pending_prelaunch
            .as_ref()
            .and_then(|pending| pending.task_input_queue.first())
            .is_some_and(|input| input.id == input_id);
        if !matches_front {
            self.debug_cancel_pending_launch();
            return true;
        }
        self.debug_submit_launch_input(&value, cx);
        true
    }

    pub(crate) fn debug_submit_launch_input(&mut self, value: &str, cx: &mut Context<Self>) {
        if self
            .debug
            .pending_launch
            .as_ref()
            .is_some_and(|pending| !pending.queue.is_empty())
        {
            let Some(pending) = self.debug.pending_launch.as_mut() else {
                return;
            };
            let Some(input) = pending.queue.first().cloned() else {
                return;
            };
            pending.resolved.insert(input.id, value.to_string());
            pending.queue.remove(0);
            self.debug_prompt_next_launch_input(cx);
            return;
        }
        if self
            .debug
            .pending_prelaunch
            .as_ref()
            .is_some_and(|pending| !pending.task_input_queue.is_empty())
        {
            let Some(pending) = self.debug.pending_prelaunch.as_mut() else {
                return;
            };
            let Some(input) = pending.task_input_queue.first().cloned() else {
                return;
            };
            pending.task_inputs.insert(input.id, value.to_string());
            pending.task_input_queue.remove(0);
            self.debug_prompt_next_prelaunch_input(cx);
        }
    }

    pub(crate) fn debug_submit_launch_pick(&mut self, option_index: usize, cx: &mut Context<Self>) {
        if self
            .debug
            .pending_launch
            .as_ref()
            .is_some_and(|pending| !pending.queue.is_empty())
        {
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
            return;
        }
        if self
            .debug
            .pending_prelaunch
            .as_ref()
            .is_some_and(|pending| !pending.task_input_queue.is_empty())
        {
            let Some(pending) = self.debug.pending_prelaunch.as_mut() else {
                return;
            };
            let Some(input) = pending.task_input_queue.first().cloned() else {
                return;
            };
            let Some(option) = input.options.get(option_index).cloned() else {
                return;
            };
            pending.task_inputs.insert(input.id, option.value);
            pending.task_input_queue.remove(0);
            self.debug_prompt_next_prelaunch_input(cx);
        }
    }

    pub(crate) fn debug_active_input(&self) -> Option<&LaunchInput> {
        self.debug
            .pending_launch
            .as_ref()
            .and_then(|pending| pending.queue.first())
            .or_else(|| {
                self.debug
                    .pending_prelaunch
                    .as_ref()
                    .and_then(|pending| pending.task_input_queue.first())
            })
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
                None,
            ) {
                self.status_message =
                    Some(format!("Resolving debug configuration '{}'", config.name));
                cx.notify();
                return;
            }
        }
        self.debug_execute_launch_after_substitution(config, resolved_inputs, no_debug, cx);
    }

    fn debug_execute_launch_after_substitution(
        &mut self,
        config: LaunchConfig,
        resolved_inputs: BTreeMap<String, String>,
        no_debug: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(task_name) = resolved_prelaunch_task_name(
            &config,
            &resolved_inputs,
            self.workspace.root.as_deref(),
            self.active_doc().and_then(|o| o.doc.path.as_deref()),
        ) {
            self.debug.pending_prelaunch = Some(PendingPreLaunch {
                config,
                resolved_inputs,
                task_inputs: BTreeMap::new(),
                task_input_queue: Vec::new(),
                no_debug,
                task_name: task_name.clone(),
                waiting_exit: false,
                plan: None,
                provider_execution_id: None,
                active_task_name: task_name.clone(),
                reverse: None,
            });
            self.debug_prelaunch_start_task(&task_name, cx);
            return;
        }
        self.debug_start_launch_now(config, resolved_inputs, no_debug, cx);
    }

    fn debug_prelaunch_start_task(&mut self, task_name: &str, cx: &mut Context<Self>) {
        let root = self.workspace.root.clone();
        if let Some(root) = root.as_deref() {
            let workspace = match load_task_workspace(root) {
                Ok(workspace) => workspace,
                Err(error) => {
                    self.debug_prelaunch_task_failed(
                        format!("preLaunchTask '{task_name}' is invalid: {error}"),
                        cx,
                    );
                    return;
                }
            };
            match resolve_task_plan_tree_from_tasks(&workspace.tasks, task_name) {
                Ok(Some(plan)) => {
                    let mut tasks = Vec::new();
                    plan.flatten(&mut tasks);
                    let state = TaskPlanState::from_plan(plan);
                    if state.is_done() {
                        self.status_message =
                            Some(format!("Pre-launch task '{task_name}' completed"));
                        self.debug_prelaunch_task_succeeded(cx);
                        return;
                    }
                    let mut input_ids = Vec::new();
                    let mut seen = BTreeSet::new();
                    for task in &tasks {
                        for id in task_input_refs(task) {
                            if seen.insert(id.clone()) {
                                input_ids.push(id);
                            }
                        }
                    }
                    let mut queue = Vec::new();
                    for id in input_ids {
                        match workspace.inputs.iter().find(|input| input.id == id).cloned() {
                            Some(input) => queue.push(input),
                            None => {
                                self.debug_prelaunch_task_failed(
                                    format!(
                                        "preLaunchTask '{task_name}' requires input '{id}', but it is not defined in tasks.json"
                                    ),
                                    cx,
                                );
                                return;
                            }
                        }
                    }
                    if let Some(pending) = self.debug.pending_prelaunch.as_mut() {
                        pending.plan = Some(state);
                        pending.task_inputs.clear();
                        pending.task_input_queue = queue;
                        pending.active_task_name = task_name.to_string();
                        pending.waiting_exit = false;
                    }
                    if self
                        .debug
                        .pending_prelaunch
                        .as_ref()
                        .is_some_and(|pending| !pending.task_input_queue.is_empty())
                    {
                        self.debug_prompt_next_prelaunch_input(cx);
                    } else {
                        self.debug_prelaunch_drive(cx);
                    }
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
        self.debug_prelaunch_task_failed(format!("preLaunchTask '{task_name}' not found"), cx);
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
        let mut inputs = pending.resolved_inputs.clone();
        inputs.extend(pending.task_inputs.clone());
        let mut failure: Option<String> = None;
        let mut running: Vec<String> = Vec::new();
        'drive: loop {
            let mut ready = Vec::new();
            plan.advance(&mut self.ext_request_counter, &mut ready);
            if ready.is_empty() {
                break;
            }
            for (execution_id, task) in ready {
                let label = task.label.clone();
                let Some(root) = root.as_deref() else {
                    failure = Some(format!(
                        "preLaunchTask '{label}' requires a workspace folder"
                    ));
                    break 'drive;
                };
                let execution =
                    self.debug_resolve_local_task(task, root, active_file.as_deref(), &inputs);
                let background = execution.is_background;
                pending.active_task_name = label.clone();
                match self.start_extension_task(execution_id.clone(), execution, cx) {
                    Ok(()) => {
                        if background {
                            plan.mark_exit(&execution_id);
                        } else if !running.contains(&label) {
                            running.push(label);
                        }
                    }
                    Err(error) => {
                        failure =
                            Some(format!("preLaunchTask '{label}' failed to start: {error}"));
                        break 'drive;
                    }
                }
            }
        }
        if let Some(message) = failure {
            let mut running_ids = Vec::new();
            plan.collect_running_ids(&mut running_ids);
            let reverse = pending.reverse.take();
            drop(plan);
            drop(pending);
            self.debug.pending_prelaunch_task_request = None;
            for execution_id in running_ids {
                self.terminate_task_execution(&execution_id, cx);
            }
            self.debug_prelaunch_fail_with_reverse(message, reverse, cx);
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
            self.status_message = Some(format!("Running preLaunchTask '{}'", pending.task_name));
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
        let sub =
            |text: &str| substitute_launch_vars_with_inputs(text, Some(root), active_file, inputs);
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
            problem_matchers,
            problem_matcher_defs: task.problem_matchers,
        }
    }

    fn debug_prelaunch_fail_with_reverse(
        &mut self,
        message: String,
        reverse: Option<PendingReverseResponse>,
        cx: &mut Context<Self>,
    ) {
        self.debug.pending_prelaunch = None;
        self.debug.pending_task_input_command = None;
        self.debug.pending_prelaunch_task_request = None;
        if let Some(reverse) = reverse {
            self.debug_fail_reverse_launch(reverse, message, cx);
        } else {
            self.debug_show_launch_error(message, cx);
        }
    }

    pub(crate) fn debug_prelaunch_task_succeeded(&mut self, cx: &mut Context<Self>) {
        self.debug.pending_prelaunch_task_request = None;
        self.debug.pending_task_input_command = None;
        let Some(pending) = self.debug.pending_prelaunch.take() else {
            return;
        };
        self.status_message = Some(format!("Pre-launch task '{}' completed", pending.task_name));
        if let Some(reverse) = pending.reverse {
            self.debug_start_reverse_targets(
                reverse,
                pending.config,
                pending.resolved_inputs,
                pending.no_debug,
                cx,
            );
        } else {
            self.debug_start_launch_now(
                pending.config,
                pending.resolved_inputs,
                pending.no_debug,
                cx,
            );
        }
    }

    pub(crate) fn debug_prelaunch_task_failed(&mut self, message: String, cx: &mut Context<Self>) {
        let reverse = self
            .debug
            .pending_prelaunch
            .take()
            .and_then(|pending| pending.reverse);
        self.debug_prelaunch_fail_with_reverse(message, reverse, cx);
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
                let reverse = pending.reverse.take();
                drop(plan);
                drop(pending);
                self.debug.pending_prelaunch_task_request = None;
                for running_id in running_ids {
                    self.terminate_task_execution(&running_id, cx);
                }
                self.debug_prelaunch_fail_with_reverse(
                    format!("preLaunchTask '{label}' exited with code {code}"),
                    reverse,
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
            self.debug_start_primary(primary, no_debug, Some(display_name), members, stop_all, cx);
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

    /// Settle an in-flight descriptor request before replacing it so a
    /// reverse `startDebugging` response never hangs and its children (if any)
    /// are not left dangling.
    fn settle_pending_descriptor(&mut self, reason: &str) {
        if let Some(pending) = self.debug.pending_descriptor.take() {
            if let Some(reverse) = pending.reverse_response {
                if let Some(start_index) = pending.reverse_start_index {
                    self.debug_rollback_reverse_children(start_index);
                }
                respond_reverse_cancelled(reverse, reason);
            }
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
        self.settle_pending_descriptor("superseded by a newer debug launch");
        self.debug.pending_descriptor = Some(PendingDescriptorLaunch {
            request_id,
            config,
            no_debug,
            display_name,
            is_primary,
            remaining,
            stop_all,
            reverse_response: None,
            reverse_start_index: None,
        });
        true
    }

    fn debug_request_reverse_descriptor(
        &mut self,
        config: LaunchConfig,
        no_debug: bool,
        continuation: ReverseConnectContinuation,
        _cx: &mut Context<Self>,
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
        self.settle_pending_descriptor("superseded by a newer debug launch");
        self.debug.pending_descriptor = Some(PendingDescriptorLaunch {
            request_id,
            config,
            no_debug,
            display_name: None,
            is_primary: false,
            remaining: continuation.remaining,
            stop_all: continuation.stop_all,
            reverse_response: Some(continuation.response),
            reverse_start_index: Some(continuation.start_index),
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
                .ok_or_else(|| "DebugAdapterServer descriptor requires a valid port".to_string())?
                as u16;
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
            return Err(format!(
                "Unsupported debug adapter descriptor kind '{kind}'"
            ));
        }
        let raw_command = obj
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|command| !command.is_empty())
            .ok_or_else(|| {
                "Debug adapter executable descriptor is missing a command".to_string()
            })?;
        let root = self.workspace.root.clone();
        let active_file = self.active_doc().and_then(|o| o.doc.path.clone());
        let substitute = !config.is_variables_resolved();
        let sub = |text: &str| {
            adapter_command_part(
                text,
                substitute,
                root.as_deref(),
                active_file.as_deref(),
            )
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
        let PendingDescriptorLaunch {
            config,
            no_debug,
            display_name,
            is_primary,
            remaining,
            stop_all,
            reverse_response,
            reverse_start_index,
            ..
        } = pending;
        let spec = if let Some(error) = error {
            Err(format!("Debug adapter descriptor factory failed: {error}"))
        } else if let Some(descriptor) = descriptor {
            self.debug_parse_descriptor_spec(&config, &descriptor)
        } else {
            self.debug_adapter_spec(&config)
        };
        let spec = match spec {
            Ok(spec) => spec,
            Err(message) => {
                if is_primary {
                    self.debug_show_launch_error(message.clone(), cx);
                } else if let Some(response) = reverse_response {
                    let start_index =
                        reverse_start_index.unwrap_or(self.debug.compound_children.len());
                    let continuation = ReverseConnectContinuation {
                        remaining,
                        no_debug,
                        stop_all,
                        response,
                        start_index,
                    };
                    let message = format!("[{}] {message}", config.name);
                    self.debug_fail_reverse_continuation(continuation, message, cx);
                } else {
                    let message = format!("[{}] {message}", config.name);
                    self.debug.push_output(&message);
                    self.status_message = Some(message);
                    if !remaining.is_empty() {
                        self.debug_start_compound_children(remaining, no_debug, cx);
                    }
                    cx.notify();
                }
                return;
            }
        };
        if is_primary {
            let deferred = DeferredPrimaryStart {
                remaining,
                no_debug,
                stop_all,
            };
            self.start_single_session_with_spec(
                config,
                no_debug,
                display_name,
                spec,
                deferred,
                cx,
            );
            return;
        }
        if let Some(response) = reverse_response {
            let start_index = reverse_start_index.unwrap_or(self.debug.compound_children.len());
            let continuation = ReverseConnectContinuation {
                remaining,
                no_debug,
                stop_all,
                response,
                start_index,
            };
            let _ = self.start_compound_child_with_spec(
                config,
                no_debug,
                spec,
                Some(continuation),
                cx,
            );
            return;
        }
        if let Err(message) =
            self.start_compound_child_with_spec(config, no_debug, spec, None, cx)
        {
            self.debug.push_output(&message);
            self.status_message = Some(message);
        }
        if !remaining.is_empty() {
            self.debug_start_compound_children(remaining, no_debug, cx);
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
            self.status_message = Some(format!("Resolving debug adapter for '{}'", config.name));
            cx.notify();
            return;
        }
        match self.debug_adapter_spec(&config) {
            Ok(spec) => {
                let deferred = DeferredPrimaryStart {
                    remaining,
                    no_debug,
                    stop_all,
                };
                self.start_single_session_with_spec(
                    config,
                    no_debug,
                    display_name,
                    spec,
                    deferred,
                    cx,
                );
            }
            Err(message) => {
                self.debug.status = DebugStatus::Idle;
                self.debug.no_debug = no_debug;
                self.debug.session_name = None;
                self.debug.session_type = None;
                let deferred_acks = self.debug.clear_session();
                self.debug.push_output(&message);
                self.status_message = Some(message.clone());
                self.sync_exthost_debug();
                for request_id in deferred_acks {
                    self.send_debug_ack(request_id, false, Some(message.clone()), None);
                }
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
                self.status_message = Some(format!("Resolving debug adapter for '{}'", first.name));
                cx.notify();
                return;
            }
            match self.debug_adapter_spec(&first) {
                Ok(spec) => {
                    if let Err(message) =
                        self.start_compound_child_with_spec(first, no_debug, spec, None, cx)
                    {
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
        let (command, from_config) = if !config.adapter_command.is_empty() {
            (config.adapter_command.clone(), true)
        } else if let Some(cmd) = self
            .settings
            .debug_adapters
            .get(&config.kind)
            .filter(|cmd| !cmd.is_empty())
        {
            (cmd.clone(), false)
        } else {
            (infer_adapter_command(&config.kind).ok()?, false)
        };
        let root = self.workspace.root.clone();
        let active_file = self.active_doc().and_then(|o| o.doc.path.clone());
        let substitute = adapter_command_should_substitute(config, from_config);
        let command = command
            .into_iter()
            .map(|part| {
                adapter_command_part(
                    &part,
                    substitute,
                    root.as_deref(),
                    active_file.as_deref(),
                )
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

    fn debug_initialize_args(kind: &str) -> dapts::InitializeRequestArguments {
        dapts::InitializeRequestArguments {
            adapter_id: kind.to_string(),
            client_id: Some("bucode".to_string()),
            client_name: Some("bucode".to_string()),
            columns_start_at1: Some(true),
            lines_start_at1: Some(true),
            locale: Some("en-US".to_string()),
            path_format: Some(dapts::InitializeRequestArgumentsPathFormat::Path),
            supports_ansistyling: None,
            supports_args_can_be_interpreted_by_shell: None,
            supports_invalidated_event: Some(false),
            supports_memory_event: None,
            supports_memory_references: Some(false),
            supports_progress_reporting: Some(false),
            supports_run_in_terminal_request: Some(true),
            supports_start_debugging_request: Some(true),
            supports_variable_paging: Some(true),
            supports_variable_type: Some(true),
        }
    }

    fn start_single_session_with_spec(
        &mut self,
        config: LaunchConfig,
        no_debug: bool,
        display_name: Option<String>,
        spec: DapSpec,
        deferred: DeferredPrimaryStart,
        cx: &mut Context<Self>,
    ) -> bool {
        let old_active = self.debug.is_active();
        if let Some(old) = self.debug.client.take() {
            teardown_dap_client(old, old_active);
        }
        self.debug.generation += 1;
        let generation = self.debug.generation;
        let deferred_ext_ack = self.debug.pending_ext_start_request.take();
        let stale_acks = self.debug.clear_session();
        for request_id in stale_acks {
            self.send_debug_ack(
                request_id,
                false,
                Some("superseded by a newer debug launch".into()),
                None,
            );
        }
        self.debug.breakpoints.reset_hits();
        self.debug.status = DebugStatus::Starting;
        self.debug.active_config = Some(config.clone());
        self.debug.session_name = Some(display_name.unwrap_or_else(|| config.name.clone()));
        self.debug.session_type = Some(config.kind.clone());
        self.debug.no_debug = no_debug;
        self.debug.clear_output();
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
        if let Some((host, port)) = spec.server.clone() {
            let connect_id = self.debug.next_connect_id;
            self.debug.next_connect_id = self.debug.next_connect_id.wrapping_add(1);
            self.debug.pending_connects.insert(
                connect_id,
                PendingServerConnect {
                    target: PendingServerConnectTarget::Primary {
                        config,
                        deferred,
                        deferred_ext_ack,
                    },
                },
            );
            let sender = cx.ui_sender();
            let weak = cx.weak_entity();
            let spawned = connect_server_async(host.clone(), port, callback, move |result| {
                let _ = sender.send(move |app| {
                    weak.update(app, |wb, cx| {
                        wb.finish_server_connect(connect_id, result, cx);
                        cx.notify();
                    });
                });
            });
            if let Err(error) = spawned {
                self.finish_server_connect(connect_id, Err(error), cx);
                return false;
            }
            cx.notify();
            return true;
        }
        match DapClient::start(&spec, callback) {
            Ok(client) => {
                self.apply_primary_dap_connected(
                    config,
                    deferred,
                    deferred_ext_ack,
                    client,
                    cx,
                )
            }
            Err(e) => self.fail_primary_dap_start(deferred_ext_ack, e, cx),
        }
    }

    fn apply_primary_dap_connected(
        &mut self,
        config: LaunchConfig,
        deferred: DeferredPrimaryStart,
        deferred_ext_ack: Option<i64>,
        client: DapClient,
        cx: &mut Context<Self>,
    ) -> bool {
        self.debug.client = Some(client.clone());
        self.debug.push_output(&format!(
            "Debug adapter '{}' started for {}",
            config.kind, config.name
        ));
        let init_args = Self::debug_initialize_args(&config.kind);
        let seq = client.request_typed::<dapts::request::Initialize>(&init_args);
        self.debug.pending.insert(seq, DapPending::Initialize);
        self.debug.initialized_sent = false;
        self.status_message = Some(format!(
            "Launching {}",
            self.debug
                .session_name
                .clone()
                .unwrap_or_else(|| config.name.clone())
        ));
        if let Some(request_id) = deferred_ext_ack {
            self.sync_exthost_debug();
            self.send_debug_ack(request_id, true, None, None);
        }
        self.debug.compound_stop_all = deferred.stop_all;
        if !deferred.remaining.is_empty() {
            self.debug_start_compound_children(deferred.remaining, deferred.no_debug, cx);
        }
        cx.notify();
        true
    }

    fn fail_primary_dap_start(
        &mut self,
        deferred_ext_ack: Option<i64>,
        error: String,
        cx: &mut Context<Self>,
    ) -> bool {
        self.debug.status = DebugStatus::Idle;
        self.debug.session_name = None;
        self.debug.session_type = None;
        for request_id in self.debug.clear_session() {
            self.send_debug_ack(
                request_id,
                false,
                Some("debug launch failed".into()),
                None,
            );
        }
        self.debug.push_output(&format!("Debug adapter error: {error}"));
        self.status_message = Some(format!("Debug adapter failed: {error}"));
        if let Some(request_id) = deferred_ext_ack {
            self.sync_exthost_debug();
            self.send_debug_ack(request_id, false, self.status_message.clone(), None);
        }
        cx.notify();
        false
    }

    fn finish_server_connect(
        &mut self,
        connect_id: u64,
        result: Result<DapClient, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.debug.pending_connects.remove(&connect_id) else {
            // The launch was cancelled or superseded while connecting; dropping
            // the client closes any transport that was established.
            return;
        };
        match pending.target {
            PendingServerConnectTarget::Primary {
                config,
                deferred,
                deferred_ext_ack,
                ..
            } => match result {
                Ok(client) => {
                    self.apply_primary_dap_connected(
                        config,
                        deferred,
                        deferred_ext_ack,
                        client,
                        cx,
                    );
                }
                Err(error) => {
                    self.fail_primary_dap_start(deferred_ext_ack, error, cx);
                }
            },
            PendingServerConnectTarget::Child {
                config,
                no_debug,
                generation,
                reverse,
            } => match result {
                Ok(client) => {
                    self.apply_child_dap_connected(
                        config,
                        no_debug,
                        generation,
                        client,
                        reverse,
                        cx,
                    );
                }
                Err(error) => {
                    let message = format!("[{}] Debug adapter error: {error}", config.name);
                    if let Some(continuation) = reverse {
                        self.debug_fail_reverse_continuation(continuation, message, cx);
                    } else {
                        self.debug.push_output(&message);
                        self.status_message = Some(message);
                        cx.notify();
                    }
                }
            },
        }
        cx.notify();
    }

    fn start_compound_child_with_spec(
        &mut self,
        config: LaunchConfig,
        no_debug: bool,
        spec: DapSpec,
        reverse: Option<ReverseConnectContinuation>,
        cx: &mut Context<Self>,
    ) -> Result<CompoundStartOutcome, String> {
        self.debug.next_child_generation = self.debug.next_child_generation.wrapping_add(1);
        let child_generation = COMPOUND_GENERATION_BIT | self.debug.next_child_generation;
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
        if let Some((host, port)) = spec.server.clone() {
            let connect_id = self.debug.next_connect_id;
            self.debug.next_connect_id = self.debug.next_connect_id.wrapping_add(1);
            self.debug.pending_connects.insert(
                connect_id,
                PendingServerConnect {
                    target: PendingServerConnectTarget::Child {
                        config: config.clone(),
                        no_debug,
                        generation: child_generation,
                        reverse: reverse.clone(),
                    },
                },
            );
            let sender = cx.ui_sender();
            let weak = cx.weak_entity();
            let spawned = connect_server_async(host, port, callback, move |result| {
                let _ = sender.send(move |app| {
                    weak.update(app, |wb, cx| {
                        wb.finish_server_connect(connect_id, result, cx);
                        cx.notify();
                    });
                });
            });
            if let Err(error) = spawned {
                self.debug.pending_connects.remove(&connect_id);
                let message = format!("[{}] Debug adapter error: {error}", config.name);
                if let Some(continuation) = reverse {
                    self.debug_fail_reverse_continuation(continuation, message.clone(), cx);
                }
                return Err(message);
            }
            cx.notify();
            return Ok(CompoundStartOutcome::Started);
        }
        match DapClient::start(&spec, callback) {
            Ok(client) => {
                self.apply_child_dap_connected(
                    config,
                    no_debug,
                    child_generation,
                    client,
                    reverse,
                    cx,
                );
                Ok(CompoundStartOutcome::Started)
            }
            Err(e) => {
                let message = format!("[{}] Debug adapter error: {e}", config.name);
                if let Some(continuation) = reverse {
                    self.debug_fail_reverse_continuation(continuation, message.clone(), cx);
                }
                Err(message)
            }
        }
    }

    fn apply_child_dap_connected(
        &mut self,
        config: LaunchConfig,
        no_debug: bool,
        child_generation: u64,
        client: DapClient,
        reverse: Option<ReverseConnectContinuation>,
        cx: &mut Context<Self>,
    ) {
        let init_args = Self::debug_initialize_args(&config.kind);
        let seq = client.request_typed::<dapts::request::Initialize>(&init_args);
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
            stop_hit_ids: Vec::new(),
            pending_bp_check: None,
            pending_pause_rollbacks: HashMap::new(),
            pending_breakpoints: HashMap::new(),
            pending_function_breakpoints: HashMap::new(),
            pending_data_breakpoints: HashMap::new(),
            initialized_sent: false,
            launch_sent: false,
            config_done_sent: false,
            supports_config_done: false,
            supports_function_breakpoints: false,
            supports_data_breakpoints: false,
            supports_conditional_breakpoints: false,
            supports_hit_conditional_breakpoints: false,
            supports_log_points: true,
            supports_completions_request: false,
            console_completion_triggers: vec![".".to_string()],
            exception_filters: Vec::new(),
            supports_exception_info_request: false,
            supports_loaded_sources_request: false,
            supports_step_back: false,
            supports_stepping_granularity: false,
            loaded_sources: Vec::new(),
            exception_info: None,
        });
        self.debug.push_output(&format!(
            "Debug adapter '{}' started for {} (compound)",
            kind, name
        ));
        self.debug_autosave();
        if let Some(continuation) = reverse {
            self.debug_advance_reverse_continuation(continuation, cx);
        }
        cx.notify();
    }

    fn debug_evaluate_watches(&mut self) {
        let (client, frame_id, child_index) = if let Some(index) = self.debug.selected_session {
            let Some(child) = self.debug.compound_children.get(index) else {
                return;
            };
            if child.status != DebugStatus::Paused {
                return;
            }
            (child.client.clone(), child.selected_frame, Some(index))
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
            let args = dap_evaluate_args(
                &expression,
                dapts::EvaluateArgumentsContext::Watch,
                frame_id,
            );
            let seq = client.request_typed::<dapts::request::Evaluate>(&args);
            if let Some(child_index) = child_index {
                if let Some(child) = self.debug.compound_children.get_mut(child_index) {
                    child
                        .pending
                        .insert(seq, DapPending::EvaluateWatch(index, expression));
                }
            } else {
                self.debug
                    .pending
                    .insert(seq, DapPending::EvaluateWatch(index, expression));
            }
        }
    }

    fn debug_reveal_frame(&mut self, frame: &DapStackFrame) {
        self.with_cursor_history(|this| {
            let Some(path) = frame.source.clone() else {
                return;
            };
            let target = normalize_debug_path(&path);
            let is_open = this.docs.iter().any(|open| {
                open.doc
                    .path
                    .as_deref()
                    .is_some_and(|p| normalize_debug_path(p) == target)
            });
            if !is_open && path.is_file() {
                this.load_file(&path);
            }
            if let Some(idx) = this.docs.iter().position(|open| {
                open.doc
                    .path
                    .as_deref()
                    .is_some_and(|p| normalize_debug_path(p) == target)
            }) {
                if this.active != Some(idx) {
                    this.load_file(&path);
                }
                if let Some(idx) = this.active {
                    if this.docs[idx]
                        .doc
                        .path
                        .as_deref()
                        .is_some_and(|p| normalize_debug_path(p) == target)
                    {
                        let doc = &mut this.docs[idx].doc;
                        let line = frame.line.min(doc.line_count().saturating_sub(1));
                        let col = frame.column.min(doc.line_len(line));
                        doc.set_cursor(Position::new(line, col), false);
                        this.ensure_cursor_visible();
                    }
                }
            }
        });
    }

    fn debug_select_frame_state(&mut self, frame_id: i64) {
        let frame = self.debug.stack.iter().find(|f| f.id == frame_id).cloned();
        self.debug.scopes.clear();
        self.debug.variables.clear();
        self.debug.expanded_vars.clear();
        self.debug.variable_paging.clear();
        self.debug.pending_set_variables.clear();
        self.debug
            .pending
            .retain(|_, pending| !is_frame_selection_scoped_pending(pending));
        self.debug.reset_watch_results();
        if let Some(frame) = frame {
            self.debug_reveal_frame(&frame);
        }
        if let Some(client) = self.debug.client.clone() {
            if let Some(args) = dap_scopes_args(frame_id) {
                let seq = client.request_typed::<dapts::request::Scopes>(&args);
                self.debug.pending.insert(seq, DapPending::Scopes);
            }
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
            // `parse_dap_stack_frames` already normalizes lines/columns to the
            // model's 0-based convention.
            if let Some(bp) =
                self.debug
                    .breakpoints
                    .at_position(path, frame.line, Some(frame.column))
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
        let hits = self
            .debug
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
                let args = dap_evaluate_args(
                    &condition,
                    dapts::EvaluateArgumentsContext::Watch,
                    Some(frame.id),
                );
                let seq = client.request_typed::<dapts::request::Evaluate>(&args);
                self.debug
                    .pending
                    .insert(seq, DapPending::EvaluateBpCondition);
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
                                append_bounded_log_output(&mut check.log_output, &text);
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
                        let args = dap_evaluate_args(
                            &expr,
                            dapts::EvaluateArgumentsContext::Watch,
                            Some(frame_id),
                        );
                        let seq = client.request_typed::<dapts::request::Evaluate>(&args);
                        self.debug.pending.insert(seq, DapPending::EvaluateBpLog);
                        return;
                    }
                    if let Some(check) = self.debug.pending_bp_check.as_mut() {
                        append_bounded_log_output(&mut check.log_output, "<no-client>");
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
        let snapshot = capture_primary_paused(&self.debug);
        self.debug.pending_bp_check = None;
        self.debug.stop_hit_ids.clear();
        self.debug.status = DebugStatus::Running;
        self.debug.stop_reason = None;
        self.debug.clear_frames();
        self.status_message = None;
        if let Some(client) = self.debug.client.clone() {
            let args = dap_continue_args(thread_id);
            let seq = client.request_typed::<dapts::request::Continue>(&args);
            self.debug.pending.insert(seq, DapPending::Continue);
            self.debug.pending_pause_rollbacks.insert(seq, snapshot);
        }
    }

    fn child_breakpoint_for_stop(
        &self,
        index: usize,
        frame: &DapStackFrame,
    ) -> Option<crate::model::debug::Breakpoint> {
        let child = self.debug.compound_children.get(index)?;
        if child.stop_reason.as_deref() != Some("breakpoint") {
            return None;
        }
        if let Some(path) = frame.source.as_deref() {
            // Stack frames are already normalized to 0-based lines/columns.
            if let Some(bp) =
                self.debug
                    .breakpoints
                    .at_position(path, frame.line, Some(frame.column))
            {
                if bp.enabled {
                    return Some(bp);
                }
            }
        }
        for id in &child.stop_hit_ids {
            if let Some(bp) = self.debug.breakpoints.by_dap_id(*id) {
                if bp.enabled {
                    return Some(bp);
                }
            }
        }
        None
    }

    fn debug_select_child_frame_state(&mut self, index: usize, frame: &DapStackFrame) {
        let Some(client) = self
            .debug
            .compound_children
            .get(index)
            .map(|child| child.client.clone())
        else {
            return;
        };
        if let Some(child) = self.debug.compound_children.get_mut(index) {
            child.selected_frame = Some(frame.id);
            child.scopes.clear();
            child.variables.clear();
            child.expanded_vars.clear();
            child.variable_paging.clear();
            child
                .pending
                .retain(|_, pending| !is_frame_selection_scoped_pending(pending));
            child.pending_set_variables.clear();
        }
        let selected = self.debug.selected_session == Some(index);
        if selected {
            self.debug_reveal_frame(frame);
        }
        if let Some(args) = dap_scopes_args(frame.id) {
            let seq = client.request_typed::<dapts::request::Scopes>(&args);
            if let Some(child) = self.debug.compound_children.get_mut(index) {
                child.pending.insert(seq, DapPending::Scopes);
            }
        }
        if selected {
            self.debug.reset_watch_results();
            self.debug_evaluate_watches();
            self.debug_autosave();
        }
    }

    fn begin_child_breakpoint_check(
        &mut self,
        index: usize,
        bp: crate::model::debug::Breakpoint,
        frame: &DapStackFrame,
        thread_id: i64,
    ) {
        if self.debug.compound_children.get(index).is_none() {
            return;
        }
        let condition = bp.condition.filter(|s| !s.trim().is_empty());
        let hit_condition = bp.hit_condition.filter(|s| !s.trim().is_empty());
        let log_message = bp.log_message.filter(|s| !s.trim().is_empty());
        let hits = self
            .debug
            .breakpoints
            .record_hit_at(&bp.path, bp.line, bp.column);
        let check = PendingBreakpointCheck {
            frame_id: frame.id,
            thread_id,
            condition: condition.clone(),
            hit_condition,
            log_message,
            log_parts: Vec::new(),
            log_index: 0,
            log_output: String::new(),
            hits,
        };
        let client = {
            let child = &mut self.debug.compound_children[index];
            child.pending_bp_check = Some(check);
            child.client.clone()
        };
        if let Some(condition) = condition {
            let args = dap_evaluate_args(
                &condition,
                dapts::EvaluateArgumentsContext::Watch,
                Some(frame.id),
            );
            let seq = client.request_typed::<dapts::request::Evaluate>(&args);
            if let Some(child) = self.debug.compound_children.get_mut(index) {
                child.pending.insert(seq, DapPending::EvaluateBpCondition);
            }
        } else {
            self.advance_child_breakpoint_check(index);
        }
    }

    fn advance_child_breakpoint_check(&mut self, index: usize) {
        let Some((frame_id, thread_id)) =
            self.debug.compound_children.get(index).and_then(|child| {
                child
                    .pending_bp_check
                    .as_ref()
                    .map(|check| (check.frame_id, check.thread_id))
            })
        else {
            return;
        };
        let hit_failed = self
            .debug
            .compound_children
            .get(index)
            .and_then(|child| child.pending_bp_check.as_ref())
            .is_some_and(|check| {
                check
                    .hit_condition
                    .as_deref()
                    .is_some_and(|spec| !hit_condition_met(spec, check.hits))
            });
        if hit_failed {
            self.ignore_child_breakpoint_stop(index, thread_id);
            return;
        }
        let (log_template, client) = {
            let Some(child) = self.debug.compound_children.get_mut(index) else {
                return;
            };
            let Some(check) = child.pending_bp_check.as_mut() else {
                return;
            };
            check.hit_condition = None;
            (check.log_message.take(), child.client.clone())
        };
        let has_log = log_template.is_some()
            || self
                .debug
                .compound_children
                .get(index)
                .and_then(|child| child.pending_bp_check.as_ref())
                .is_some_and(|check| !check.log_parts.is_empty());
        if has_log {
            if let Some(template) = log_template {
                let parts = parse_bp_log_template(&template);
                if let Some(check) = self
                    .debug
                    .compound_children
                    .get_mut(index)
                    .and_then(|child| child.pending_bp_check.as_mut())
                {
                    check.log_parts = parts;
                    check.log_index = 0;
                    check.log_output.clear();
                }
            }
            loop {
                let mut next_expr = None;
                let mut done = false;
                {
                    let Some(child) = self.debug.compound_children.get_mut(index) else {
                        return;
                    };
                    let Some(check) = child.pending_bp_check.as_mut() else {
                        return;
                    };
                    while check.log_index < check.log_parts.len() {
                        match &check.log_parts[check.log_index] {
                            BpLogPart::Literal(text) => {
                                let text = text.clone();
                                append_bounded_log_output(&mut check.log_output, &text);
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
                }
                if let Some(expr) = next_expr {
                    let args = dap_evaluate_args(
                        &expr,
                        dapts::EvaluateArgumentsContext::Watch,
                        Some(frame_id),
                    );
                    let seq = client.request_typed::<dapts::request::Evaluate>(&args);
                    if let Some(child) = self.debug.compound_children.get_mut(index) {
                        child.pending.insert(seq, DapPending::EvaluateBpLog);
                    }
                    return;
                }
                if done {
                    break;
                }
            }
            let (output, name) = self
                .debug
                .compound_children
                .get(index)
                .map(|child| {
                    (
                        child
                            .pending_bp_check
                            .as_ref()
                            .map(|check| check.log_output.clone())
                            .unwrap_or_default(),
                        child.name.clone(),
                    )
                })
                .unwrap_or_default();
            if !output.is_empty() {
                self.debug.push_output(&format!("[{name}] {output}"));
            }
            self.ignore_child_breakpoint_stop(index, thread_id);
            return;
        }
        if let Some(child) = self.debug.compound_children.get_mut(index) {
            child.pending_bp_check = None;
        }
        let frame = self.debug.compound_children.get(index).and_then(|child| {
            child
                .stack
                .iter()
                .find(|frame| frame.id == frame_id)
                .cloned()
        });
        if let Some(frame) = frame {
            self.debug_select_child_frame_state(index, &frame);
        }
    }

    fn ignore_child_breakpoint_stop(&mut self, index: usize, thread_id: i64) {
        let Some(snapshot) = self
            .debug
            .compound_children
            .get(index)
            .map(|child| capture_child_paused(child, &self.debug.watch))
        else {
            return;
        };
        let Some(client) = self
            .debug
            .compound_children
            .get(index)
            .map(|child| child.client.clone())
        else {
            return;
        };
        if let Some(child) = self.debug.compound_children.get_mut(index) {
            child.pending_bp_check = None;
            child.stop_hit_ids.clear();
            child.status = DebugStatus::Running;
            child.stop_reason = None;
            child.clear_frames();
        }
        if self.debug.selected_session == Some(index) {
            self.status_message = None;
        }
        let args = dap_continue_args(thread_id);
        let seq = client.request_typed::<dapts::request::Continue>(&args);
        if let Some(child) = self.debug.compound_children.get_mut(index) {
            child.pending.insert(seq, DapPending::Continue);
            child.pending_pause_rollbacks.insert(seq, snapshot);
        }
    }

    fn debug_tracker_session_id(&self) -> String {
        format!("bucode-debug-{}", self.debug.session_generation())
    }

    fn debug_cancel_pending_requests(&mut self, reason: &str) {
        let deferred_acks = self.debug.cancel_pending_reverse(reason);
        self.debug.clear_pending_requests();
        for request_id in deferred_acks {
            self.send_debug_ack(request_id, false, Some(reason.to_string()), None);
        }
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
                        self.debug
                            .push_output(&format!("[adapter exited with code {code}]"));
                    }
                    self.debug.status = DebugStatus::Terminated;
                    self.debug.clear_frames();
                    self.debug_cancel_pending_requests("debug session ended");
                    if let Some(client) = self.debug.client.take() {
                        dispose_dap_client_later(client, 0);
                    }
                }
            }
            DapEvent::Response(resp) => {
                let pending_bp = self.debug.pending_breakpoints.remove(&resp.request_seq);
                let pending_fn = self
                    .debug
                    .pending_function_breakpoints
                    .remove(&resp.request_seq);
                let pending_data = self
                    .debug
                    .pending_data_breakpoints
                    .remove(&resp.request_seq);
                let pending_data_req = self
                    .debug
                    .pending_data_breakpoint_requests
                    .remove(&resp.request_seq);
                let pending_set_variable =
                    self.debug.pending_set_variables.remove(&resp.request_seq);
                let pause_rollback = self.debug.pending_pause_rollbacks.remove(&resp.request_seq);
                let pending = self
                    .debug
                    .pending
                    .remove(&resp.request_seq)
                    .unwrap_or(DapPending::Ignore);
                if !resp.success {
                    if let Some(request) = pending_bp.as_ref() {
                        self.debug
                            .breakpoints
                            .apply_verified_entries(&request.path, &[]);
                    }
                    if let Some(indices) = pending_fn.as_ref() {
                        clear_function_breakpoints(&mut self.debug.function_breakpoints, indices);
                    }
                    if let Some(indices) = pending_data.as_ref() {
                        clear_data_breakpoints(&mut self.debug.data_breakpoints, indices);
                    }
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
                        DapPending::EvaluateWatch(index, expression) => {
                            if let Some(entry) = self.debug.watch.get_mut(index) {
                                if entry.expression == expression {
                                    entry.value = Some(msg);
                                    entry.error = true;
                                    entry.variables_reference = 0;
                                    entry.indexed_variables = None;
                                    entry.named_variables = None;
                                }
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
                                append_bounded_log_output(
                                    &mut check.log_output,
                                    &format!("<error: {msg}>"),
                                );
                                check.log_index += 1;
                            }
                            self.advance_breakpoint_check();
                        }
                        DapPending::SetVariable => {
                            self.status_message = Some(format!("Set variable failed: {msg}"));
                            self.debug
                                .push_output(&format!("[setVariable] error: {msg}"));
                        }
                        DapPending::Initialize
                        | DapPending::Launch
                        | DapPending::ConfigurationDone => {
                            self.debug.status = DebugStatus::Terminated;
                            self.debug.clear_frames();
                            self.debug_cancel_pending_requests("debug adapter error");
                            if let Some(client) = self.debug.client.take() {
                                dispose_dap_client_later(client, 0);
                            }
                            self.status_message = Some(format!("Debug adapter error: {msg}"));
                        }
                        DapPending::Pause => {
                            self.debug.push_output(&format!("< {msg}"));
                            self.status_message = Some(msg);
                        }
                        DapPending::Continue
                        | DapPending::Next
                        | DapPending::StepIn
                        | DapPending::StepOut => {
                            self.debug.push_output(&format!("< {msg}"));
                            self.status_message = Some(msg);
                            if let Some(snapshot) = pause_rollback {
                                restore_primary_paused(&mut self.debug, snapshot);
                            }
                        }
                        _ => {}
                    }
                    return;
                }
                if let Some(request) = pending_bp.as_ref() {
                    self.debug_apply_breakpoint_response(request, &resp);
                }
                match pending {
                    DapPending::Initialize => {
                        let capabilities = resp
                            .decode_body::<dapts::request::Initialize>()
                            .unwrap_or_default();
                        let caps = AdapterCapabilities::from_capabilities(&capabilities);
                        self.debug.supports_config_done = caps.config_done;
                        self.debug.supports_completions_request = caps.completions;
                        self.debug.console_completion_triggers = caps.completion_triggers;
                        self.debug.supports_function_breakpoints = caps.function_breakpoints;
                        self.debug.supports_data_breakpoints = caps.data_breakpoints;
                        self.debug.supports_conditional_breakpoints = caps.conditional_breakpoints;
                        self.debug.supports_hit_conditional_breakpoints =
                            caps.hit_conditional_breakpoints;
                        self.debug.supports_log_points = caps.log_points;
                        self.debug.supports_exception_info_request = caps.exception_info;
                        self.debug.supports_loaded_sources_request = caps.loaded_sources;
                        self.debug.supports_step_back = caps.step_back;
                        self.debug.supports_stepping_granularity = caps.stepping_granularity;
                        let previous = self.debug.exception_filters.clone();
                        self.debug.exception_filters = parse_exception_filters(
                            capabilities.exception_breakpoint_filters.as_deref(),
                            &[],
                            &previous,
                        );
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
                            let seq = client.request_typed::<dapts::request::Threads>(&());
                            self.debug.pending.insert(seq, DapPending::Threads);
                            if self.debug.supports_loaded_sources_request {
                                let seq = client.request_typed::<dapts::request::LoadedSources>(
                                    &dapts::LoadedSourcesArguments,
                                );
                                self.debug.pending.insert(seq, DapPending::LoadedSources);
                            }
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
                        self.debug.stack = parse_dap_stack_frames(&resp);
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
                        self.debug.scopes = parse_dap_scopes(&resp);
                        let scopes = self.debug.scopes.clone();
                        for scope in scopes {
                            if scope.variables_reference <= 0 || scope.expensive {
                                continue;
                            }
                            if self.debug_begin_variable_paging(scope.variables_reference) {
                                continue;
                            }
                            if let Some(client) = self.debug.client.clone() {
                                if let Some(args) = dap_variables_args(scope.variables_reference) {
                                    let seq =
                                        client.request_typed::<dapts::request::Variables>(&args);
                                    self.debug.pending.insert(
                                        seq,
                                        DapPending::Variables(scope.variables_reference),
                                    );
                                }
                            }
                        }
                    }
                    DapPending::Variables(scope_ref) => {
                        let vars = parse_dap_variables(&resp);
                        if let Some(paging) = self.debug.variable_paging.get_mut(&scope_ref) {
                            paging.loading = false;
                        }
                        self.debug.variables.insert(scope_ref, vars);
                    }
                    DapPending::VariablesPage(reference, start, filter) => {
                        let vars = parse_dap_variables(&resp);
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
                                    if paging.named_loaded >= paging.named_total.unwrap_or(0)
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
                        self.debug.threads = parse_dap_threads(&resp);
                        if self.debug.status == DebugStatus::Paused && self.debug.stack.is_empty() {
                            if let Some(thread) = self.debug.threads.first() {
                                let thread_id = thread.id;
                                self.debug.active_thread = Some(thread_id);
                                if let Some(client) = self.debug.client.clone() {
                                    let args = dap_stack_trace_args(thread_id);
                                    let seq =
                                        client.request_typed::<dapts::request::StackTrace>(&args);
                                    self.debug.pending.insert(seq, DapPending::StackTrace);
                                }
                            }
                        }
                    }
                    DapPending::Evaluate => {
                        let result = parse_dap_evaluate_result(&resp).result;
                        self.debug.push_output(&format!("> {result}"));
                    }
                    DapPending::EvaluateConsole => {
                        let result = parse_dap_evaluate_result(&resp).result;
                        self.debug.push_output(&result);
                    }
                    DapPending::Completions(token) => {
                        if token == self.debug.console_completion_token {
                            if self.focus != FocusArea::DebugConsole {
                                self.debug.console_completions = None;
                            } else {
                                let items = parse_console_completions(&resp);
                                if items.is_empty() {
                                    self.debug.console_completions = None;
                                } else {
                                    let filtered = (0..items.len()).collect();
                                    self.debug.console_completions = Some(ConsoleCompletionState {
                                        items,
                                        filtered,
                                        selected: 0,
                                        query: String::new(),
                                        request_text: self.debug.console_input.clone(),
                                    });
                                }
                            }
                        }
                    }
                    DapPending::EvaluateWatch(index, expression) => {
                        let evaluated = parse_dap_evaluate_result(&resp);
                        let result = evaluated.result;
                        let variables_reference = evaluated.variables_reference;
                        let indexed_variables = evaluated.indexed_variables;
                        let named_variables = evaluated.named_variables;
                        if let Some(entry) = self.debug.watch.get_mut(index) {
                            if entry.expression == expression {
                                entry.value = Some(result);
                                entry.error = false;
                                entry.variables_reference = variables_reference;
                                entry.indexed_variables = indexed_variables;
                                entry.named_variables = named_variables;
                            }
                        }
                    }
                    DapPending::EvaluateBpCondition => {
                        let value = parse_dap_evaluate_result(&resp).result;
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
                        let result = parse_dap_evaluate_result(&resp).result;
                        if let Some(check) = self.debug.pending_bp_check.as_mut() {
                            append_bounded_log_output(&mut check.log_output, &result);
                            check.log_index += 1;
                        }
                        self.advance_breakpoint_check();
                    }
                    DapPending::SetVariable => {
                        if let Some((variables_ref, name)) = pending_set_variable {
                            let (new_value, new_ref) =
                                parse_dap_set_variable(&resp).unwrap_or_default();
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
                        let indices = pending_fn.unwrap_or_default();
                        apply_function_breakpoint_response(
                            &mut self.debug.function_breakpoints,
                            &indices,
                            &resp,
                        );
                    }
                    DapPending::SetDataBreakpoints => {
                        let indices = pending_data.unwrap_or_default();
                        apply_data_breakpoint_response(
                            &mut self.debug.data_breakpoints,
                            &indices,
                            &resp,
                        );
                    }
                    DapPending::DataBreakpointInfo => {
                        let fallback = pending_data_req.unwrap_or_default();
                        self.debug_apply_data_breakpoint_info(&resp, &fallback, cx);
                    }
                    DapPending::ExceptionInfo => {
                        if let Some(info) = parse_dap_exception_info(&resp) {
                            let lines = format_dap_exception_info(&info);
                            for line in &lines {
                                self.debug.push_output(line);
                            }
                            if let Some(headline) = lines.first() {
                                self.status_message = Some(headline.clone());
                            }
                            self.debug.exception_info = Some(info);
                        }
                    }
                    DapPending::LoadedSources => {
                        self.debug.loaded_sources = parse_dap_loaded_sources(&resp);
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
                    let is_exception = reason == "exception";
                    self.debug.pending_bp_check = None;
                    self.debug.stop_hit_ids = body
                        .get("hitBreakpointIds")
                        .and_then(Value::as_array)
                        .map(|ids| ids.iter().filter_map(Value::as_i64).collect::<Vec<i64>>())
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
                            let args = dap_stack_trace_args(thread_id);
                            let seq = client.request_typed::<dapts::request::StackTrace>(&args);
                            self.debug.pending.insert(seq, DapPending::StackTrace);
                            if is_exception && self.debug.supports_exception_info_request {
                                let args = dapts::ExceptionInfoArguments {
                                    thread_id: dap_thread_id(thread_id),
                                };
                                let seq =
                                    client.request_typed::<dapts::request::ExceptionInfo>(&args);
                                self.debug.pending.insert(seq, DapPending::ExceptionInfo);
                            }
                        }
                    } else if let Some(client) = self.debug.client.clone() {
                        let seq = client.request_typed::<dapts::request::Threads>(&());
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
                        let category = body.get("category").and_then(|v| v.as_str()).unwrap_or("");
                        if category != "telemetry" {
                            self.debug.push_output(text);
                        }
                    }
                }
                "exited" => {
                    let code = body.get("exitCode").and_then(|v| v.as_i64());
                    if let Some(code) = code {
                        self.debug
                            .push_output(&format!("[process exited with code {code}]"));
                    }
                    self.debug.status = DebugStatus::Terminated;
                    self.debug.clear_frames();
                    self.debug_cancel_pending_requests("debug session ended");
                    if let Some(client) = self.debug.client.take() {
                        dispose_dap_client_later(client, 0);
                    }
                    if self.debug.compound_stop_all && !self.debug.compound_children.is_empty() {
                        self.debug_stop(cx);
                        return;
                    }
                    self.status_message = Some("Debug session ended".into());
                }
                "terminated" => {
                    if self.debug.status != DebugStatus::Terminated {
                        self.debug.status = DebugStatus::Terminated;
                        self.debug.clear_frames();
                        self.debug_cancel_pending_requests("debug session ended");
                        if let Some(client) = self.debug.client.take() {
                            dispose_dap_client_later(client, 0);
                        }
                        if self.debug.compound_stop_all && !self.debug.compound_children.is_empty()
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
                "capabilities" => {
                    if let Ok(event) = decode_event_body::<dapts::event::Capabilities>(&body) {
                        merge_primary_capabilities(&mut self.debug, &event.capabilities);
                    }
                }
                "loadedSource" => {
                    if let Ok(event) = decode_event_body::<dapts::event::LoadedSource>(&body) {
                        apply_loaded_source_event(&mut self.debug.loaded_sources, event);
                    }
                }
                "module" | "thread" | "process" | "memory" | "invalidated" => {}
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
        if let Some(index) = child_index {
            if !self.debug.child_active(index) {
                return;
            }
        }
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
                    client.respond(request.seq, &request.command, false, None, Some(&message));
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
                    Ok(()) => {}
                    Err(message) => {
                        self.debug
                            .push_output(&format!("[startDebugging] {message}"));
                        client.respond(request.seq, &request.command, false, None, Some(&message));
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
    ) -> Result<(), String> {
        // A reverse start arrives from an already-running adapter; reject it
        // while any other launch is resolving so pending state and responses
        // cannot be clobbered.
        if self.debug.has_pending_start() || self.debug.pending_ext_start_request.is_some() {
            return Err("startDebugging: another debug launch is already in progress".into());
        }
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
            find_existing(name)
                .ok_or_else(|| format!("startDebugging: no launch configuration named '{name}'"))?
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
                    parse_configuration_value(&Value::Object(compound_map), None).ok_or_else(
                        || "startDebugging: invalid compound configuration".to_string(),
                    )?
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
                        "name"
                            | "type"
                            | "request"
                            | "configurations"
                            | "stopAll"
                            | "preLaunchTask"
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
            return Err(
                "startDebugging: compound request requires a compound configuration".into(),
            );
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
                    return Err(format!("Launch input '{id}' is not defined in launch.json"));
                }
            }
        }
        let reverse = PendingReverseResponse {
            client: response_client.clone(),
            request_seq,
            command: request_command.to_string(),
        };
        if queue.is_empty() {
            if !config.is_compound() && self.exthost_ready {
                let root = self.workspace.root.clone();
                let stage = ProviderResolveStage::Raw {
                    config: config.clone(),
                    no_debug: false,
                };
                if self.debug_request_provider_resolution(
                    config.raw.clone(),
                    root,
                    false,
                    stage,
                    Some(reverse.clone()),
                ) {
                    self.status_message =
                        Some(format!("Resolving debug configuration '{}'", config.name));
                    cx.notify();
                    return Ok(());
                }
            }
            self.debug_reverse_begin_resolved(reverse, config, false, false, cx);
            return Ok(());
        }
        if self.debug.pending_launch.is_some() {
            return Err("startDebugging: another launch is already waiting for input".into());
        }
        self.debug.pending_launch = Some(PendingLaunch {
            config,
            no_debug: false,
            queue,
            resolved: BTreeMap::new(),
            reverse: Some(reverse),
            skip_provider_hooks: false,
        });
        self.debug_prompt_next_launch_input(cx);
        Ok(())
    }

    fn on_compound_dap_event(&mut self, generation: u64, event: DapEvent, cx: &mut Context<Self>) {
        let Some(index) = self
            .debug
            .compound_children
            .iter()
            .position(|child| child.generation == generation)
        else {
            return;
        };
        // Ignore late events/responses from children that already terminated.
        if !self.debug.child_active(index) {
            return;
        }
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
                        self.debug
                            .push_output(&format!("[{name}] [adapter exited with code {code}]"));
                    }
                    let client = self.debug.compound_children[index].client.clone();
                    if let Some(child) = self.debug.compound_children.get_mut(index) {
                        child.status = DebugStatus::Terminated;
                        child.clear_frames();
                        child.pending.clear();
                        child.pending_set_variables.clear();
                        child.pending_data_breakpoint_requests.clear();
                        child.pending_breakpoints.clear();
                        child.pending_function_breakpoints.clear();
                        child.pending_data_breakpoints.clear();
                        child.pending_pause_rollbacks.clear();
                    }
                    dispose_dap_client_later(client, 0);
                    if self.debug.compound_stop_all {
                        self.debug_stop(cx);
                        return;
                    }
                }
            }
            DapEvent::Response(resp) => {
                let (
                    pending,
                    active,
                    pending_set,
                    pending_data_req,
                    pause_rollback,
                    pending_bp,
                    pending_fn,
                    pending_data,
                ) = {
                    let child = &mut self.debug.compound_children[index];
                    let pending = child
                        .pending
                        .remove(&resp.request_seq)
                        .unwrap_or(DapPending::Ignore);
                    let pending_set = child.pending_set_variables.remove(&resp.request_seq);
                    let pending_data_req = child
                        .pending_data_breakpoint_requests
                        .remove(&resp.request_seq);
                    let pause_rollback = child.pending_pause_rollbacks.remove(&resp.request_seq);
                    let pending_bp = child.pending_breakpoints.remove(&resp.request_seq);
                    let pending_fn = child.pending_function_breakpoints.remove(&resp.request_seq);
                    let pending_data = child.pending_data_breakpoints.remove(&resp.request_seq);
                    let active = matches!(
                        child.status,
                        DebugStatus::Starting | DebugStatus::Running | DebugStatus::Paused
                    );
                    (
                        pending,
                        active,
                        pending_set,
                        pending_data_req,
                        pause_rollback,
                        pending_bp,
                        pending_fn,
                        pending_data,
                    )
                };
                if !resp.success {
                    if let Some(request) = pending_bp.as_ref() {
                        self.debug
                            .breakpoints
                            .apply_verified_entries(&request.path, &[]);
                    }
                    if let Some(indices) = pending_fn.as_ref() {
                        clear_function_breakpoints(&mut self.debug.function_breakpoints, indices);
                    }
                    if let Some(indices) = pending_data.as_ref() {
                        clear_data_breakpoints(&mut self.debug.data_breakpoints, indices);
                    }
                    let msg = resp
                        .message
                        .clone()
                        .unwrap_or_else(|| "request failed".to_string());
                    if active
                        && !matches!(&pending, DapPending::Completions(_))
                        && !matches!(&pending, DapPending::Initialize)
                    {
                        self.debug
                            .push_output(&format!("[{name}] [{}] error: {msg}", resp.command));
                    }
                    match pending {
                        DapPending::Completions(token) => {
                            if token == self.debug.console_completion_token {
                                self.debug.console_completions = None;
                            }
                        }
                        DapPending::EvaluateWatch(watch_index, expression) => {
                            if let Some(entry) = self.debug.watch.get_mut(watch_index) {
                                if entry.expression == expression {
                                    entry.value = Some(msg);
                                    entry.error = true;
                                    entry.variables_reference = 0;
                                    entry.indexed_variables = None;
                                    entry.named_variables = None;
                                }
                            }
                        }
                        DapPending::VariablesPage(reference, _, _) => {
                            if let Some(child) = self.debug.compound_children.get_mut(index) {
                                if let Some(paging) = child.variable_paging.get_mut(&reference) {
                                    paging.loading = false;
                                }
                            }
                        }
                        DapPending::EvaluateConsole => {
                            self.debug.push_output(&format!("[{name}] < {msg}"));
                        }
                        DapPending::EvaluateBpCondition => {
                            self.debug.push_output(&format!(
                                "[{name}] [breakpoint] condition error: {msg}"
                            ));
                            if let Some(thread_id) = self
                                .debug
                                .compound_children
                                .get(index)
                                .and_then(|child| child.pending_bp_check.as_ref())
                                .map(|check| check.thread_id)
                            {
                                self.ignore_child_breakpoint_stop(index, thread_id);
                            }
                        }
                        DapPending::EvaluateBpLog => {
                            if let Some(check) = self
                                .debug
                                .compound_children
                                .get_mut(index)
                                .and_then(|child| child.pending_bp_check.as_mut())
                            {
                                append_bounded_log_output(
                                    &mut check.log_output,
                                    &format!("<error: {msg}>"),
                                );
                                check.log_index += 1;
                            }
                            self.advance_child_breakpoint_check(index);
                        }
                        DapPending::SetVariable => {
                            self.status_message = Some(format!("Set variable failed: {msg}"));
                            self.debug
                                .push_output(&format!("[{name}] [setVariable] error: {msg}"));
                        }
                        DapPending::Initialize
                        | DapPending::Launch
                        | DapPending::ConfigurationDone => {
                            let client = self.debug.compound_children[index].client.clone();
                            if let Some(child) = self.debug.compound_children.get_mut(index) {
                                child.status = DebugStatus::Terminated;
                                child.clear_frames();
                                child.pending.clear();
                                child.pending_set_variables.clear();
                                child.pending_data_breakpoint_requests.clear();
                                child.pending_breakpoints.clear();
                                child.pending_function_breakpoints.clear();
                                child.pending_data_breakpoints.clear();
                                child.pending_pause_rollbacks.clear();
                            }
                            dispose_dap_client_later(client, 0);
                            let message = format!("[{name}] Debug adapter error: {msg}");
                            self.debug.push_output(&message);
                            if self.debug.selected_session == Some(index) {
                                self.status_message = Some(message);
                            }
                            if self.debug.compound_stop_all {
                                self.debug_stop(cx);
                            }
                        }
                        DapPending::Pause => {
                            self.debug.push_output(&format!("[{name}] < {msg}"));
                            if self.debug.selected_session == Some(index) {
                                self.status_message = Some(msg);
                            }
                        }
                        DapPending::Continue
                        | DapPending::Next
                        | DapPending::StepIn
                        | DapPending::StepOut => {
                            self.debug.push_output(&format!("[{name}] < {msg}"));
                            if self.debug.selected_session == Some(index) {
                                self.status_message = Some(msg);
                            }
                            if let Some(snapshot) = pause_rollback {
                                let child = &mut self.debug.compound_children[index];
                                let watch = &mut self.debug.watch;
                                restore_child_paused(child, watch, snapshot);
                            }
                        }
                        _ => {}
                    }
                    return;
                }
                if let Some(request) = pending_bp.as_ref() {
                    self.debug_apply_breakpoint_response(request, &resp);
                }
                match pending {
                    DapPending::Initialize => {
                        let capabilities = resp
                            .decode_body::<dapts::request::Initialize>()
                            .unwrap_or_default();
                        let caps = AdapterCapabilities::from_capabilities(&capabilities);
                        let primary_filters = self.debug.exception_filters.clone();
                        let child = &mut self.debug.compound_children[index];
                        child.supports_config_done = caps.config_done;
                        child.supports_completions_request = caps.completions;
                        child.console_completion_triggers = caps.completion_triggers;
                        child.supports_function_breakpoints = caps.function_breakpoints;
                        child.supports_data_breakpoints = caps.data_breakpoints;
                        child.supports_conditional_breakpoints = caps.conditional_breakpoints;
                        child.supports_hit_conditional_breakpoints =
                            caps.hit_conditional_breakpoints;
                        child.supports_log_points = caps.log_points;
                        child.supports_exception_info_request = caps.exception_info;
                        child.supports_loaded_sources_request = caps.loaded_sources;
                        child.supports_step_back = caps.step_back;
                        child.supports_stepping_granularity = caps.stepping_granularity;
                        let previous_filters = child.exception_filters.clone();
                        child.exception_filters = parse_exception_filters(
                            capabilities.exception_breakpoint_filters.as_deref(),
                            &primary_filters,
                            &previous_filters,
                        );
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
                    DapPending::Launch => {
                        let (client, request_loaded) = {
                            let child = &mut self.debug.compound_children[index];
                            if child.status == DebugStatus::Starting {
                                child.status = DebugStatus::Running;
                            }
                            (
                                child.client.clone(),
                                child.supports_loaded_sources_request,
                            )
                        };
                        if request_loaded {
                            let seq = client.request_typed::<dapts::request::LoadedSources>(
                                &dapts::LoadedSourcesArguments,
                            );
                            if let Some(child) = self.debug.compound_children.get_mut(index) {
                                child.pending.insert(seq, DapPending::LoadedSources);
                            }
                        }
                    }
                    DapPending::ConfigurationDone => {
                        let child = &mut self.debug.compound_children[index];
                        if child.status == DebugStatus::Starting {
                            child.status = DebugStatus::Running;
                        }
                    }
                    DapPending::StackTrace => {
                        let frames = parse_dap_stack_frames(&resp);
                        let first = frames.first().cloned();
                        {
                            let child = &mut self.debug.compound_children[index];
                            child.stack = frames;
                            child.selected_frame = first.as_ref().map(|frame| frame.id);
                        }
                        if let Some(frame) = first {
                            if let Some(bp) = self.child_breakpoint_for_stop(index, &frame) {
                                if Self::breakpoint_needs_check(&bp) {
                                    let thread_id = self
                                        .debug
                                        .compound_children
                                        .get(index)
                                        .and_then(|child| {
                                            child.active_thread.or_else(|| {
                                                child.threads.first().map(|thread| thread.id)
                                            })
                                        })
                                        .unwrap_or(1);
                                    self.begin_child_breakpoint_check(index, bp, &frame, thread_id);
                                    return;
                                }
                            }
                            self.debug_select_child_frame_state(index, &frame);
                        } else {
                            let selected = self.debug.selected_session == Some(index);
                            if let Some(child) = self.debug.compound_children.get_mut(index) {
                                child.selected_frame = None;
                                child.scopes.clear();
                                child.variables.clear();
                                child.expanded_vars.clear();
                                child.variable_paging.clear();
                            }
                            if selected {
                                self.debug.reset_watch_results();
                                self.debug_evaluate_watches();
                            }
                        }
                    }
                    DapPending::Scopes => {
                        let scopes = parse_dap_scopes(&resp);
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
                            if let Some(args) = dap_variables_args(scope.variables_reference) {
                                let seq = client.request_typed::<dapts::request::Variables>(&args);
                                if let Some(child) = self.debug.compound_children.get_mut(index) {
                                    child.pending.insert(
                                        seq,
                                        DapPending::Variables(scope.variables_reference),
                                    );
                                }
                            }
                        }
                    }
                    DapPending::Variables(reference) => {
                        let vars = parse_dap_variables(&resp);
                        let child = &mut self.debug.compound_children[index];
                        if let Some(paging) = child.variable_paging.get_mut(&reference) {
                            paging.loading = false;
                        }
                        child.variables.insert(reference, vars);
                    }
                    DapPending::VariablesPage(reference, start, filter) => {
                        let vars = parse_dap_variables(&resp);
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
                                        if paging.named_loaded >= paging.named_total.unwrap_or(0)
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
                            let (new_value, new_ref) =
                                parse_dap_set_variable(&resp).unwrap_or_default();
                            let child = &mut self.debug.compound_children[index];
                            if let Some(vars) = child.variables.get_mut(&variables_ref) {
                                if let Some(var) = vars.iter_mut().find(|var| var.name == var_name)
                                {
                                    var.value = new_value.clone();
                                    if let Some(new_ref) = new_ref {
                                        var.variables_reference = new_ref;
                                    }
                                }
                            }
                            self.status_message = Some(format!("Set {var_name} = {new_value}"));
                        }
                    }
                    DapPending::Evaluate => {
                        let result = parse_dap_evaluate_result(&resp).result;
                        self.debug.push_output(&format!("> {result}"));
                    }
                    DapPending::EvaluateConsole => {
                        let result = parse_dap_evaluate_result(&resp).result;
                        self.debug.push_output(&result);
                    }
                    DapPending::DataBreakpointInfo => {
                        let fallback = pending_data_req.unwrap_or_default();
                        self.debug_apply_data_breakpoint_info(&resp, &fallback, cx);
                    }
                    DapPending::Completions(token) => {
                        if token == self.debug.console_completion_token {
                            if self.focus != FocusArea::DebugConsole {
                                self.debug.console_completions = None;
                            } else {
                                let items = parse_console_completions(&resp);
                                if items.is_empty() {
                                    self.debug.console_completions = None;
                                } else {
                                    let filtered = (0..items.len()).collect();
                                    self.debug.console_completions = Some(ConsoleCompletionState {
                                        items,
                                        filtered,
                                        selected: 0,
                                        query: String::new(),
                                        request_text: self.debug.console_input.clone(),
                                    });
                                }
                            }
                        }
                    }
                    DapPending::EvaluateWatch(watch_index, expression) => {
                        let evaluated = parse_dap_evaluate_result(&resp);
                        let result = evaluated.result;
                        let variables_reference = evaluated.variables_reference;
                        let indexed_variables = evaluated.indexed_variables;
                        let named_variables = evaluated.named_variables;
                        if let Some(entry) = self.debug.watch.get_mut(watch_index) {
                            if entry.expression == expression {
                                entry.value = Some(result);
                                entry.error = false;
                                entry.variables_reference = variables_reference;
                                entry.indexed_variables = indexed_variables;
                                entry.named_variables = named_variables;
                            }
                        }
                    }
                    DapPending::EvaluateBpCondition => {
                        let value = parse_dap_evaluate_result(&resp).result;
                        let truthy = dap_value_truthy(&value);
                        if let Some(check) = self
                            .debug
                            .compound_children
                            .get_mut(index)
                            .and_then(|child| child.pending_bp_check.as_mut())
                        {
                            check.condition = None;
                        }
                        if truthy {
                            self.advance_child_breakpoint_check(index);
                        } else if let Some(thread_id) = self
                            .debug
                            .compound_children
                            .get(index)
                            .and_then(|child| child.pending_bp_check.as_ref())
                            .map(|check| check.thread_id)
                        {
                            self.ignore_child_breakpoint_stop(index, thread_id);
                        }
                    }
                    DapPending::EvaluateBpLog => {
                        let result = parse_dap_evaluate_result(&resp).result;
                        if let Some(check) = self
                            .debug
                            .compound_children
                            .get_mut(index)
                            .and_then(|child| child.pending_bp_check.as_mut())
                        {
                            append_bounded_log_output(&mut check.log_output, &result);
                            check.log_index += 1;
                        }
                        self.advance_child_breakpoint_check(index);
                    }
                    DapPending::SetFunctionBreakpoints => {
                        let indices = pending_fn.unwrap_or_default();
                        apply_function_breakpoint_response(
                            &mut self.debug.function_breakpoints,
                            &indices,
                            &resp,
                        );
                    }
                    DapPending::SetDataBreakpoints => {
                        let indices = pending_data.unwrap_or_default();
                        apply_data_breakpoint_response(
                            &mut self.debug.data_breakpoints,
                            &indices,
                            &resp,
                        );
                    }
                    DapPending::ExceptionInfo => {
                        if let Some(info) = parse_dap_exception_info(&resp) {
                            let lines = format_dap_exception_info(&info);
                            for line in &lines {
                                self.debug.push_output(&format!("[{name}] {line}"));
                            }
                            if self.debug.selected_session == Some(index) {
                                if let Some(headline) = lines.first() {
                                    self.status_message = Some(format!("{name}: {headline}"));
                                }
                            }
                            if let Some(child) = self.debug.compound_children.get_mut(index) {
                                child.exception_info = Some(info);
                            }
                        }
                    }
                    DapPending::LoadedSources => {
                        let sources = parse_dap_loaded_sources(&resp);
                        if let Some(child) = self.debug.compound_children.get_mut(index) {
                            child.loaded_sources = sources;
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
                    let launch_needed = !self.debug.compound_children[index].launch_sent;
                    let client = self.debug.compound_children[index].client.clone();
                    let child_config = self.debug.compound_children[index].config.clone();
                    let child_no_debug = self.debug.compound_children[index].no_debug;
                    let child_caps = self.debug.compound_children[index].capabilities();
                    let path_requests: Vec<(
                        dapts::SetBreakpointsArguments,
                        PendingBreakpointRequest,
                    )> = self
                        .debug
                        .breakpoints
                        .paths()
                        .iter()
                        .map(|path| {
                            breakpoint_request_with_caps(&self.debug.breakpoints, path, &child_caps)
                        })
                        .collect();
                    let exception_args = exception_filter_args(
                        &self.debug.compound_children[index].exception_filters,
                    );
                    let has_exception_filters = !self.debug.compound_children[index]
                        .exception_filters
                        .is_empty();
                    let enabled_function_indices: Vec<usize> = self
                        .debug
                        .function_breakpoints
                        .iter()
                        .enumerate()
                        .filter(|(_, bp)| bp.enabled)
                        .map(|(index, _)| index)
                        .collect();
                    let function_args = function_breakpoint_args_with_caps(
                        &self.debug.function_breakpoints,
                        &child_caps,
                    );
                    let enabled_data_indices: Vec<usize> = self
                        .debug
                        .data_breakpoints
                        .iter()
                        .enumerate()
                        .filter(|(_, bp)| bp.enabled)
                        .map(|(index, _)| index)
                        .collect();
                    let data_args = data_breakpoint_args(&self.debug.data_breakpoints);
                    let supports_function =
                        self.debug.compound_children[index].supports_function_breakpoints;
                    let supports_data =
                        self.debug.compound_children[index].supports_data_breakpoints;
                    let supports_config_done =
                        self.debug.compound_children[index].supports_config_done;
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
                    if has_exception_filters {
                        let seq = client.request_typed::<dapts::request::SetExceptionBreakpoints>(
                            &exception_args,
                        );
                        child.pending.insert(seq, DapPending::Ignore);
                    }
                    if supports_function {
                        let seq = client.request_typed::<dapts::request::SetFunctionBreakpoints>(
                            &function_args,
                        );
                        child
                            .pending
                            .insert(seq, DapPending::SetFunctionBreakpoints);
                        child
                            .pending_function_breakpoints
                            .insert(seq, enabled_function_indices);
                    }
                    if supports_data {
                        let seq =
                            client.request_typed::<dapts::request::SetDataBreakpoints>(&data_args);
                        child.pending.insert(seq, DapPending::SetDataBreakpoints);
                        child
                            .pending_data_breakpoints
                            .insert(seq, enabled_data_indices);
                    }
                    for (args, snapshot) in path_requests {
                        let seq = client.request_typed::<dapts::request::SetBreakpoints>(&args);
                        child.pending.insert(seq, DapPending::Ignore);
                        child.pending_breakpoints.insert(seq, snapshot);
                    }
                    if supports_config_done {
                        let seq = client.request_typed::<dapts::request::ConfigurationDone>(
                            &dapts::ConfigurationDoneArguments,
                        );
                        child.pending.insert(seq, DapPending::ConfigurationDone);
                    }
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
                    let is_exception = reason == "exception";
                    let desc = body
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("Paused on breakpoint")
                        .to_string();
                    let thread_id = body
                        .get("threadId")
                        .and_then(Value::as_i64)
                        .or_else(|| self.debug.compound_children[index].active_thread)
                        .or_else(|| {
                            self.debug.compound_children[index]
                                .threads
                                .first()
                                .map(|thread| thread.id)
                        })
                        .unwrap_or(1);
                    let hit_ids: Vec<i64> = body
                        .get("hitBreakpointIds")
                        .and_then(Value::as_array)
                        .map(|ids| ids.iter().filter_map(Value::as_i64).collect())
                        .unwrap_or_default();
                    let client = self.debug.compound_children[index].client.clone();
                    {
                        let child = &mut self.debug.compound_children[index];
                        child.status = DebugStatus::Paused;
                        child.active_thread = Some(thread_id);
                        child.stop_reason = Some(reason);
                        child.clear_frames();
                        child.pending_bp_check = None;
                        child.stop_hit_ids = hit_ids;
                        let args = dap_stack_trace_args(thread_id);
                        let seq = client.request_typed::<dapts::request::StackTrace>(&args);
                        child.pending.insert(seq, DapPending::StackTrace);
                    }
                    if is_exception
                        && self.debug.compound_children[index].supports_exception_info_request
                    {
                        let client = self.debug.compound_children[index].client.clone();
                        let args = dapts::ExceptionInfoArguments {
                            thread_id: dap_thread_id(thread_id),
                        };
                        let seq = client.request_typed::<dapts::request::ExceptionInfo>(&args);
                        if let Some(child) = self.debug.compound_children.get_mut(index) {
                            child.pending.insert(seq, DapPending::ExceptionInfo);
                        }
                    }
                    if self.debug.selected_session == Some(index) {
                        self.status_message = Some(format!("{name}: {desc}"));
                    }
                }
                "continued" => {
                    if let Some(child) = self.debug.compound_children.get_mut(index) {
                        child.status = DebugStatus::Running;
                        child.stop_reason = None;
                        child.pending_bp_check = None;
                        child.stop_hit_ids.clear();
                        child.clear_frames();
                    }
                }
                "output" => {
                    if let Some(text) = body.get("output").and_then(Value::as_str) {
                        let category = body.get("category").and_then(Value::as_str).unwrap_or("");
                        if category != "telemetry" && self.debug.child_active(index) {
                            self.debug.push_output(&format!("[{name}] {text}"));
                        }
                    }
                }
                "exited" => {
                    let code = body.get("exitCode").and_then(Value::as_i64);
                    if self.debug.child_active(index) {
                        if let Some(code) = code {
                            self.debug.push_output(&format!(
                                "[{name}] [process exited with code {code}]"
                            ));
                        }
                        let client = self.debug.compound_children[index].client.clone();
                        if let Some(child) = self.debug.compound_children.get_mut(index) {
                            child.status = DebugStatus::Terminated;
                            child.clear_frames();
                            child.pending.clear();
                            child.pending_set_variables.clear();
                            child.pending_data_breakpoint_requests.clear();
                            child.pending_breakpoints.clear();
                            child.pending_function_breakpoints.clear();
                            child.pending_data_breakpoints.clear();
                            child.pending_pause_rollbacks.clear();
                        }
                        dispose_dap_client_later(client, 0);
                        if self.debug.compound_stop_all {
                            self.debug_stop(cx);
                        }
                    }
                }
                "terminated" => {
                    let already_terminated =
                        self.debug.compound_children[index].status == DebugStatus::Terminated;
                    if !already_terminated {
                        let client = self.debug.compound_children[index].client.clone();
                        if let Some(child) = self.debug.compound_children.get_mut(index) {
                            child.status = DebugStatus::Terminated;
                            child.clear_frames();
                            child.pending.clear();
                            child.pending_set_variables.clear();
                            child.pending_data_breakpoint_requests.clear();
                            child.pending_breakpoints.clear();
                            child.pending_function_breakpoints.clear();
                            child.pending_data_breakpoints.clear();
                            child.pending_pause_rollbacks.clear();
                        }
                        dispose_dap_client_later(client, 0);
                    }
                    if self.debug.compound_stop_all {
                        self.debug_stop(cx);
                    }
                }
                "capabilities" => {
                    if let Ok(event) = decode_event_body::<dapts::event::Capabilities>(&body) {
                        let primary_filters = self.debug.exception_filters.clone();
                        if let Some(child) = self.debug.compound_children.get_mut(index) {
                            merge_child_capabilities(
                                child,
                                &event.capabilities,
                                &primary_filters,
                            );
                        }
                    }
                }
                "loadedSource" => {
                    if let Ok(event) = decode_event_body::<dapts::event::LoadedSource>(&body) {
                        if let Some(child) = self.debug.compound_children.get_mut(index) {
                            apply_loaded_source_event(&mut child.loaded_sources, event);
                        }
                    }
                }
                _ => {}
            },
        }
    }

    pub(crate) fn debug_continue(&mut self, cx: &mut Context<Self>) {
        if let Some(index) = self.debug.selected_session {
            let (thread_id, client, snapshot) = {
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
                (
                    thread_id,
                    child.client.clone(),
                    capture_child_paused(child, &self.debug.watch),
                )
            };
            let args = dap_continue_args(thread_id);
            let seq = client.request_typed::<dapts::request::Continue>(&args);
            if let Some(child) = self.debug.compound_children.get_mut(index) {
                child.pending.insert(seq, DapPending::Continue);
                child.pending_pause_rollbacks.insert(seq, snapshot);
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
        let snapshot = capture_primary_paused(&self.debug);
        let args = dap_continue_args(thread_id);
        let seq = client.request_typed::<dapts::request::Continue>(&args);
        self.debug.pending.insert(seq, DapPending::Continue);
        self.debug.pending_pause_rollbacks.insert(seq, snapshot);
        self.debug.status = DebugStatus::Running;
        self.debug.stop_reason = None;
        self.debug.clear_frames();
        self.status_message = None;
        cx.notify();
    }

    fn debug_step_command(&mut self, pending: DapPending, cx: &mut Context<Self>) {
        fn send_step(client: &DapClient, thread_id: i64, pending: &DapPending) -> i64 {
            match pending {
                DapPending::Next => {
                    let args = dap_next_args(thread_id);
                    client.request_typed::<dapts::request::Next>(&args)
                }
                DapPending::StepIn => {
                    let args = dap_step_in_args(thread_id);
                    client.request_typed::<dapts::request::StepIn>(&args)
                }
                DapPending::StepOut => {
                    let args = dap_step_out_args(thread_id);
                    client.request_typed::<dapts::request::StepOut>(&args)
                }
                _ => {
                    let args = dap_continue_args(thread_id);
                    client.request_typed::<dapts::request::Continue>(&args)
                }
            }
        }
        if let Some(index) = self.debug.selected_session {
            let (thread_id, client, snapshot) = {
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
                (
                    thread_id,
                    child.client.clone(),
                    capture_child_paused(child, &self.debug.watch),
                )
            };
            let seq = send_step(&client, thread_id, &pending);
            if let Some(child) = self.debug.compound_children.get_mut(index) {
                child.pending.insert(seq, pending);
                child.pending_pause_rollbacks.insert(seq, snapshot);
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
        let snapshot = capture_primary_paused(&self.debug);
        let seq = send_step(&client, thread_id, &pending);
        self.debug.pending.insert(seq, pending);
        self.debug.pending_pause_rollbacks.insert(seq, snapshot);
        self.debug.status = DebugStatus::Running;
        self.debug.stop_reason = None;
        self.debug.clear_frames();
        self.status_message = None;
        cx.notify();
    }

    pub(crate) fn debug_step_over(&mut self, cx: &mut Context<Self>) {
        self.debug_step_command(DapPending::Next, cx);
    }

    pub(crate) fn debug_step_into(&mut self, cx: &mut Context<Self>) {
        self.debug_step_command(DapPending::StepIn, cx);
    }

    pub(crate) fn debug_step_out(&mut self, cx: &mut Context<Self>) {
        self.debug_step_command(DapPending::StepOut, cx);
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
            let args = dap_pause_args(thread_id);
            let seq = client.request_typed::<dapts::request::Pause>(&args);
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
        let args = dap_pause_args(thread_id);
        let seq = client.request_typed::<dapts::request::Pause>(&args);
        self.debug.pending.insert(seq, DapPending::Pause);
        cx.notify();
    }

    pub(crate) fn debug_stop(&mut self, cx: &mut Context<Self>) {
        let had_session = self.debug.is_active()
            || self.debug.client.is_some()
            || !self.debug.pending_connects.is_empty();
        let was_active = self.debug.is_active();
        let tracker_session_id = self.debug_tracker_session_id();
        self.debug_cancel_pending_requests("debug session stopped");
        self.debug.generation = self.debug.generation.wrapping_add(1);
        if was_active {
            self.debug_tracker_exit(None, tracker_session_id);
        }
        if let Some(client) = self.debug.client.take() {
            teardown_dap_client(client, was_active);
        }
        self.debug.status = DebugStatus::Terminated;
        let deferred_acks = self.debug.clear_session();
        self.sync_exthost_debug();
        for request_id in deferred_acks {
            self.send_debug_ack(
                request_id,
                false,
                Some("debug session stopped".into()),
                None,
            );
        }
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
        self.debug_cancel_pending_requests("debug session restarted");
        self.debug.generation = self.debug.generation.wrapping_add(1);
        if let Some(client) = self.debug.client.take() {
            teardown_dap_client_with_restart(client, was_active, true);
        }
        self.debug.status = DebugStatus::Idle;
        let deferred_acks = self.debug.clear_session();
        self.sync_exthost_debug();
        for request_id in deferred_acks {
            self.send_debug_ack(
                request_id,
                false,
                Some("debug session restarted".into()),
                None,
            );
        }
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
            let Some(frame) = self.debug.compound_children.get(index).and_then(|child| {
                child
                    .stack
                    .iter()
                    .find(|frame| frame.id == frame_id)
                    .cloned()
            }) else {
                return;
            };
            self.debug_select_child_frame_state(index, &frame);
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
            let args = dap_evaluate_args(expr, dapts::EvaluateArgumentsContext::Repl, frame_id);
            let seq = client.request_typed::<dapts::request::Evaluate>(&args);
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
        let args = dap_evaluate_args(expr, dapts::EvaluateArgumentsContext::Repl, frame_id);
        let seq = client.request_typed::<dapts::request::Evaluate>(&args);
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
        let (client, child_index, frame_id) = if let Some(index) = self.debug.selected_session {
            let Some(child) = self.debug.compound_children.get(index) else {
                return false;
            };
            let frame_id = if child.status == DebugStatus::Paused {
                child.selected_frame
            } else {
                None
            };
            (child.client.clone(), Some(index), frame_id)
        } else {
            let Some(client) = self.debug.client.clone() else {
                return false;
            };
            let frame_id = if self.debug.is_paused() {
                self.debug.selected_frame
            } else {
                None
            };
            (client, None, frame_id)
        };
        let args = dap_completions_args(text, column, frame_id);
        self.debug.console_completions = None;
        self.debug.console_completion_token = self.debug.console_completion_token.wrapping_add(1);
        let token = self.debug.console_completion_token;
        let seq = client.request_typed::<dapts::request::Completions>(&args);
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
        // The caret always sits at the end of the console input, so accepting a
        // completion replaces from its (clamped) start offset through the end
        // of the current input with the item's insert text.
        let input = &self.debug.console_input;
        let char_count = input.chars().count();
        let request_len = state.request_text.chars().count().min(char_count);
        let start = item
            .start
            .unwrap_or_else(|| request_len.saturating_sub(item.length))
            .min(char_count);
        let prefix_bytes = input
            .char_indices()
            .nth(start)
            .map_or(input.len(), |(byte, _)| byte);
        let mut next = String::with_capacity(prefix_bytes + item.text.len());
        next.push_str(&input[..prefix_bytes]);
        next.push_str(&item.text);
        self.debug.console_input = next;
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
            let args =
                dap_evaluate_args(&expression, dapts::EvaluateArgumentsContext::Repl, frame_id);
            let seq = client.request_typed::<dapts::request::Evaluate>(&args);
            if let Some(child) = self.debug.compound_children.get_mut(index) {
                child.pending.insert(seq, DapPending::EvaluateConsole);
            }
            return;
        }
        let Some(client) = self.debug.client.clone() else {
            self.debug.push_output("< debug session is not active >");
            return;
        };
        let frame_id = if self.debug.is_paused() {
            self.debug.selected_frame
        } else {
            None
        };
        let args = dap_evaluate_args(&expression, dapts::EvaluateArgumentsContext::Repl, frame_id);
        let seq = client.request_typed::<dapts::request::Evaluate>(&args);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_selection_purge_keeps_breakpoint_checks_and_unrelated_requests() {
        for pending in [
            DapPending::Scopes,
            DapPending::Variables(4),
            DapPending::VariablesPage(4, 100, VariableFilter::Named),
            DapPending::EvaluateWatch(0, "x".into()),
            DapPending::SetVariable,
        ] {
            assert!(is_frame_selection_scoped_pending(&pending), "{pending:?}");
        }
        for pending in [
            DapPending::StackTrace,
            DapPending::EvaluateBpCondition,
            DapPending::EvaluateBpLog,
            DapPending::Evaluate,
            DapPending::Continue,
        ] {
            assert!(!is_frame_selection_scoped_pending(&pending), "{pending:?}");
        }
    }

    #[test]
    fn clear_pending_requests_clears_primary_session_state() {
        let mut state = DebugState::default();
        state.pending.insert(7, DapPending::StackTrace);
        state.pending_breakpoints.insert(
            1,
            PendingBreakpointRequest {
                path: PathBuf::from("/tmp/a.rs"),
                breakpoints: Vec::new(),
            },
        );
        let snapshot = capture_primary_paused(&state);
        state.pending_pause_rollbacks.insert(2, snapshot);
        state.pending_set_variables.insert(3, (4, "x".into()));
        state.pending_function_breakpoints.insert(5, vec![0]);
        state.pending_data_breakpoints.insert(6, vec![1]);
        state
            .pending_data_breakpoint_requests
            .insert(8, "data-id".into());
        state.pending_bp_check = Some(PendingBreakpointCheck {
            frame_id: 10,
            thread_id: 11,
            condition: Some("x > 1".into()),
            hit_condition: None,
            log_message: None,
            log_parts: Vec::new(),
            log_index: 0,
            log_output: String::new(),
            hits: 1,
        });
        state.stop_hit_ids.push(12);

        state.clear_pending_requests();

        assert!(state.pending.is_empty());
        assert!(state.pending_breakpoints.is_empty());
        assert!(state.pending_pause_rollbacks.is_empty());
        assert!(state.pending_set_variables.is_empty());
        assert!(state.pending_function_breakpoints.is_empty());
        assert!(state.pending_data_breakpoints.is_empty());
        assert!(state.pending_data_breakpoint_requests.is_empty());
        assert!(state.pending_bp_check.is_none());
        assert!(state.stop_hit_ids.is_empty());
    }

    #[test]
    fn resolved_prelaunch_task_names_are_not_substituted_twice() {
        let mut config = parse_configuration_value(
            &json!({
                "name": "App",
                "type": "mock",
                "request": "launch",
                "preLaunchTask": " ${workspaceFolder}/build-${input:target} "
            }),
            None,
        )
        .unwrap();
        let mut inputs = BTreeMap::new();
        inputs.insert("target".to_string(), "release".to_string());
        let root = Path::new("/tmp/workspace");
        let file = Path::new("/tmp/workspace/src/main.rs");
        assert_eq!(
            resolved_prelaunch_task_name(&config, &inputs, Some(root), Some(file)).as_deref(),
            Some("/tmp/workspace/build-release")
        );

        config.mark_variables_resolved();
        assert_eq!(
            resolved_prelaunch_task_name(&config, &inputs, Some(Path::new("/other")), None)
                .as_deref(),
            Some("${workspaceFolder}/build-${input:target}")
        );

        let mut blank = parse_configuration_value(
            &json!({
                "name": "Blank",
                "type": "mock",
                "request": "launch",
                "preLaunchTask": "   "
            }),
            None,
        )
        .unwrap();
        blank.mark_variables_resolved();
        assert_eq!(
            resolved_prelaunch_task_name(&blank, &inputs, Some(root), None),
            None
        );
    }

    #[test]
    fn resolved_adapter_commands_preserve_launch_variables_only_from_config() {
        let mut config = parse_configuration_value(
            &json!({
                "name": "App",
                "type": "mock",
                "request": "launch"
            }),
            None,
        )
        .unwrap();
        assert!(adapter_command_should_substitute(&config, true));
        assert!(adapter_command_should_substitute(&config, false));

        config.mark_variables_resolved();
        assert!(!adapter_command_should_substitute(&config, true));
        assert!(adapter_command_should_substitute(&config, false));

        let root = Path::new("/tmp/workspace");
        let file = Path::new("/tmp/workspace/src/main.rs");
        let literal = "${workspaceFolder}/adapter ${input:target}";
        assert_eq!(
            adapter_command_part(literal, false, Some(root), Some(file)),
            literal
        );
        assert_eq!(
            adapter_command_part(literal, true, Some(root), Some(file)),
            "/tmp/workspace/adapter ${input:target}"
        );
    }

    #[test]
    fn debug_output_bounds_lines_and_total_bytes() {
        let mut state = DebugState::default();
        let huge = "x".repeat(MAX_DEBUG_OUTPUT_LINE_BYTES * 4);
        state.push_output(&huge);
        assert_eq!(state.output.len(), 1);
        assert!(state.output[0].len() <= MAX_DEBUG_OUTPUT_LINE_BYTES);
        assert!(state.output[0].ends_with("[truncated]"));

        // Many large lines are evicted oldest-first to keep the total bounded.
        for i in 0..400 {
            state.push_output(&format!("line-{i}-{}", "y".repeat(2000)));
        }
        let total: usize = state.output.iter().map(String::len).sum();
        assert!(total <= MAX_DEBUG_OUTPUT_BYTES);
        assert!(state.output.len() <= MAX_DEBUG_OUTPUT);
        assert!(state.output.last().unwrap().starts_with("line-399-"));
    }

    #[test]
    fn adapter_capabilities_parse_exception_info_loaded_sources_and_stepping() {
        let caps = dapts::Capabilities {
            supports_configuration_done_request: Some(true),
            supports_exception_info_request: Some(true),
            supports_loaded_sources_request: Some(true),
            supports_step_back: Some(true),
            supports_stepping_granularity: Some(true),
            ..Default::default()
        };
        let parsed = AdapterCapabilities::from_capabilities(&caps);
        assert!(parsed.config_done);
        assert!(parsed.exception_info);
        assert!(parsed.loaded_sources);
        assert!(parsed.step_back);
        assert!(parsed.stepping_granularity);
        assert!(parsed.log_points, "omitted logPoints should remain enabled");

        let mut state = DebugState::default();
        state.supports_function_breakpoints = true;
        state.supports_conditional_breakpoints = true;
        state.console_completion_triggers = vec![".".to_string()];
        state.exception_filters = parse_exception_filters(
            Some(&[
                dapts::ExceptionBreakpointsFilter {
                    filter: "all".into(),
                    label: "All".into(),
                    default: Some(false),
                    condition_description: None,
                    description: None,
                    supports_condition: Some(false),
                },
                dapts::ExceptionBreakpointsFilter {
                    filter: "uncaught".into(),
                    label: "Uncaught".into(),
                    default: Some(true),
                    condition_description: None,
                    description: None,
                    supports_condition: Some(false),
                },
            ]),
            &[],
            &[],
        );
        state.exception_filters[0].selected = true;
        let update = dapts::Capabilities {
            supports_exception_info_request: Some(true),
            supports_loaded_sources_request: Some(true),
            completion_trigger_characters: Some(vec!["[".into()]),
            exception_breakpoint_filters: Some(vec![
                dapts::ExceptionBreakpointsFilter {
                    filter: "all".into(),
                    label: "All Updated".into(),
                    default: Some(false),
                    condition_description: None,
                    description: None,
                    supports_condition: Some(true),
                },
                dapts::ExceptionBreakpointsFilter {
                    filter: "raised".into(),
                    label: "Raised".into(),
                    default: Some(true),
                    condition_description: None,
                    description: None,
                    supports_condition: Some(false),
                },
            ]),
            ..Default::default()
        };
        merge_primary_capabilities(&mut state, &update);
        assert!(state.supports_function_breakpoints);
        assert!(state.supports_conditional_breakpoints);
        assert!(state.supports_exception_info_request);
        assert!(state.supports_loaded_sources_request);
        assert!(!state.supports_step_back, "omitted caps must not be cleared");
        assert_eq!(state.console_completion_triggers, vec!["[".to_string()]);
        assert_eq!(
            state
                .exception_filters
                .iter()
                .map(|f| (f.id.as_str(), f.selected, f.label.as_str()))
                .collect::<Vec<_>>(),
            vec![("all", true, "All Updated"), ("raised", true, "Raised")]
        );
    }

    #[test]
    fn exception_info_parses_and_bounds_details_for_output() {
        let deep = "d".repeat(MAX_DEBUG_OUTPUT_LINE_BYTES * 2);
        let body = json!({
            "exceptionId": "MockError",
            "description": "Mock exception description",
            "breakMode": "always",
            "details": {
                "typeName": "MockError",
                "fullTypeName": "mock.MockError",
                "message": deep,
                "stackTrace": "  at main (mock.py:2)\n  at helper (mock.py:4)",
                "evaluateName": "exc",
                "innerException": [{
                    "typeName": "RootError",
                    "message": "root cause",
                    "innerException": [{
                        "typeName": "DeepError",
                        "message": "deep"
                    }]
                }]
            }
        });
        let resp = DapResponse {
            request_seq: 1,
            command: "exceptionInfo".into(),
            success: true,
            message: None,
            body,
        };
        let info = parse_dap_exception_info(&resp).expect("exception info");
        assert_eq!(info.exception_id, "MockError");
        assert_eq!(info.break_mode, "always");
        assert_eq!(info.description.as_deref(), Some("Mock exception description"));
        let details = info.details.as_ref().expect("details");
        assert_eq!(details.type_name.as_deref(), Some("MockError"));
        assert!(
            details.message.as_deref().unwrap().len() <= MAX_DEBUG_OUTPUT_LINE_BYTES
        );
        assert_eq!(details.inner.len(), 1);
        assert_eq!(details.inner[0].type_name.as_deref(), Some("RootError"));
        assert_eq!(details.inner[0].inner.len(), 1);
        let lines = format_dap_exception_info(&info);
        assert!(lines[0].contains("Mock exception description"));
        assert!(lines[0].contains("always"));
        assert!(lines.iter().any(|line| line.contains("RootError: root cause")));
        assert!(lines.iter().any(|line| line.contains("at helper")));
    }

    #[test]
    fn loaded_sources_response_and_events_update_bounded_list() {
        let resp = DapResponse {
            request_seq: 1,
            command: "loadedSources".into(),
            success: true,
            message: None,
            body: json!({
                "sources": [
                    { "name": "main.py", "path": "/tmp/main.py", "origin": "app" },
                    { "name": "generated", "sourceReference": 42, "presentationHint": "deemphasize" }
                ]
            }),
        };
        let mut sources = parse_dap_loaded_sources(&resp);
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].name, "main.py");
        assert_eq!(sources[0].path.as_deref(), Some(Path::new("/tmp/main.py")));
        assert_eq!(sources[1].source_reference, Some(42));
        assert_eq!(sources[1].presentation_hint.as_deref(), Some("deemphasize"));

        let event = |value: Value| -> dapts::LoadedSourceEvent {
            serde_json::from_value(value).unwrap()
        };
        apply_loaded_source_event(
            &mut sources,
            event(json!({
                "reason": "changed",
                "source": { "name": "main.py", "path": "/tmp/main.py", "origin": "updated" }
            })),
        );
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].origin.as_deref(), Some("updated"));
        apply_loaded_source_event(
            &mut sources,
            event(json!({
                "reason": "new",
                "source": { "name": "lib.py", "path": "/tmp/lib.py" }
            })),
        );
        assert_eq!(sources.len(), 3);
        apply_loaded_source_event(
            &mut sources,
            event(json!({
                "reason": "removed",
                "source": { "name": "generated", "sourceReference": 42 }
            })),
        );
        assert_eq!(sources.len(), 2);
        assert!(sources.iter().all(|s| s.name != "generated"));

        let mut bounded: Vec<DapLoadedSource> =
            (0..MAX_LOADED_SOURCES).map(|i| DapLoadedSource {
                name: format!("s{i}"),
                path: Some(PathBuf::from(format!("/tmp/s{i}.py"))),
                source_reference: None,
                origin: None,
                presentation_hint: None,
            }).collect();
        upsert_loaded_source(
            &mut bounded,
            DapLoadedSource {
                name: "overflow".into(),
                path: Some(PathBuf::from("/tmp/overflow.py")),
                source_reference: None,
                origin: None,
                presentation_hint: None,
            },
        );
        assert_eq!(bounded.len(), MAX_LOADED_SOURCES);
        assert!(bounded.iter().any(|s| s.name == "overflow"));
        assert!(bounded.iter().all(|s| s.name != "s0"));
    }

    #[test]
    fn debug_console_append_preserves_partial_line_within_caps() {
        let mut state = DebugState::default();
        state.push_console_append("first ", false);
        state.push_console_append("second", true);
        assert_eq!(state.output, vec!["first second".to_string()]);
        assert!(!state.console_partial);

        state.push_console_append(&"z".repeat(MAX_DEBUG_OUTPUT_LINE_BYTES * 2), false);
        assert_eq!(state.output.len(), 2);
        assert!(state.output[1].len() <= MAX_DEBUG_OUTPUT_LINE_BYTES);
        assert!(state.console_partial);
    }

    #[test]
    fn breakpoint_log_output_and_watch_list_are_bounded() {
        let mut output = String::new();
        let chunk = "x".repeat(1024);
        for _ in 0..200 {
            append_bounded_log_output(&mut output, &chunk);
        }
        assert!(output.len() <= MAX_BREAKPOINT_LOG_OUTPUT_BYTES);
        append_bounded_log_output(&mut output, "日本語");
        assert!(output.len() <= MAX_BREAKPOINT_LOG_OUTPUT_BYTES);

        let mut state = DebugState::default();
        for i in 0..MAX_WATCH_EXPRESSIONS {
            assert!(state.add_watch(&format!("value_{i}")));
        }
        assert!(!state.add_watch("value_over_limit"));
        assert_eq!(state.watch.len(), MAX_WATCH_EXPRESSIONS);
    }

    #[test]
    fn debug_output_running_total_stays_consistent() {
        let mut state = DebugState::default();
        state.push_output(&"a".repeat(100));
        state.push_console_append("tail", false);
        state.push_console_append("more", true);
        let total: usize = state.output.iter().map(String::len).sum();
        assert_eq!(state.output_bytes, total);
        state.clear_output();
        assert_eq!(state.output_bytes, 0);
        assert!(state.output.is_empty());
        assert!(!state.console_partial);
    }

    #[test]
    fn shutdown_and_clear_session_return_deferred_extension_acks() {
        let mut state = DebugState::default();
        state.pending_ext_start_request = Some(42);
        assert!(state.has_pending_start() == false);
        let acks = state.shutdown();
        assert_eq!(acks, vec![42]);
        assert!(state.pending_ext_start_request.is_none());

        state.pending_ext_start_request = Some(7);
        state.pending_descriptor = Some(PendingDescriptorLaunch {
            request_id: 1,
            config: parse_configuration_value(
                &json!({"name":"A","type":"mock","request":"launch"}),
                None,
            )
            .unwrap(),
            no_debug: false,
            display_name: None,
            is_primary: true,
            remaining: Vec::new(),
            stop_all: false,
            reverse_response: None,
            reverse_start_index: None,
        });
        assert!(state.has_pending_start());
        let acks = state.clear_session();
        assert_eq!(acks, vec![7]);
        assert!(state.pending_descriptor.is_none());
    }

    #[test]
    fn select_and_start_preselects_matching_config() {
        let base = std::env::temp_dir().join(format!(
            "bucode-debug-select-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = base.join("ws");
        let cfg = base.join("cfg");
        std::fs::create_dir_all(root.join(".vscode")).unwrap();
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(
            root.join(".vscode").join("launch.json"),
            r#"{"version":"0.2.0","configurations":[
                {"name":"Python: Current File","type":"python","request":"launch","program":"${file}"},
                {"name":"Python: Debugpy","type":"debugpy","request":"launch","program":"${file}"}
            ]}"#,
        )
        .unwrap();

        let mut wb = Workbench::new_with_config(Some(&root), Some(cfg));
        wb.refresh_launch_configs();
        assert_eq!(wb.debug.configs.len(), 2);
        wb.debug_select_and_start(Some("debugpy"));
        match &wb.overlay {
            Overlay::Palette(state) => {
                assert_eq!(state.mode, PaletteMode::DebugConfigs);
                assert_eq!(state.items.len(), 2);
                assert_eq!(state.selected, 1);
            }
            _ => panic!("expected debug config palette"),
        }
        assert_eq!(wb.sidebar, SidebarView::Run);
        assert!(wb.sidebar_visible);
        let _ = std::fs::remove_dir_all(&base);
    }
}
