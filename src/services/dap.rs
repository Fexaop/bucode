//! Debug Adapter Protocol (DAP) client.
//!
//! Spawns a debug adapter process and speaks `Content-Length` framed JSON over
//! its stdin/stdout pipes in dedicated threads. Requests are tagged and
//! answered through `DapEvent::Response`; adapter events (stopped, output,
//! terminated, ...) and reverse requests are forwarded to a callback.
//!
//! Like `services::lsp`, this module is UI-free: the workbench posts events to
//! the UI thread through BUI's `UiSender`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{Value, json};

use crate::model::debug::{Breakpoint, DapFrame, DapScope, DapVariable};

pub type DapCallback = Arc<dyn Fn(DapEvent) + Send + Sync>;

#[derive(Clone, Debug)]
pub struct AdapterSpec {
    /// Command line of the debug adapter (`[program, args...]`).
    pub command: Vec<String>,
    /// Adapter identifier passed to `initialize` (e.g. "lldb", "python").
    pub adapter_id: String,
    pub cwd: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DapRequestTag {
    Initialize,
    Launch,
    SetBreakpoints(PathBuf),
    ConfigurationDone,
    Threads,
    StackTrace { thread_id: i64 },
    Scopes { frame_id: i64 },
    Variables { variables_reference: i64, frame_id: Option<i64> },
    Continue { thread_id: i64 },
    Next { thread_id: i64 },
    StepIn { thread_id: i64 },
    StepOut { thread_id: i64 },
    Pause { thread_id: i64 },
    Disconnect,
    Evaluate,
    EvaluateWatch { index: usize, expression: String },
    SetExceptionBreakpoints,
    Restart,
}

#[derive(Clone, Debug)]
pub enum DapEvent {
    Started { client: DapClient },
    Failed { error: String },
    Initialized,
    Response {
        tag: DapRequestTag,
        result: Result<Value, String>,
    },
    Stopped {
        reason: String,
        thread_id: Option<i64>,
        description: Option<String>,
        text: Option<String>,
    },
    Continued {
        thread_id: Option<i64>,
    },
    Output {
        category: String,
        text: String,
    },
    Terminated,
    Exited {
        code: i64,
    },
    Breakpoint {
        reason: String,
        verified: Option<bool>,
        line: Option<i64>,
        message: Option<String>,
    },
    Log {
        message: String,
    },
    ProcessExited {
        code: Option<i32>,
    },
}

// ==========================================================================
// Framing

pub fn read_frame(reader: &mut impl BufRead) -> std::io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse::<usize>().ok();
            }
        }
    }
    let Some(len) = content_length else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "missing Content-Length",
        ));
    };
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    let value: Value = serde_json::from_slice(&body)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(value))
}

pub fn write_frame(writer: &mut impl Write, msg: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(msg)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

// ==========================================================================
// Protocol parsing helpers

#[derive(Clone, Debug)]
pub struct DapCapabilities {
    pub supports_evaluate: bool,
    pub supports_terminate: bool,
    pub supports_configuration_done: bool,
    pub supports_restart: bool,
    pub supports_conditional_breakpoints: bool,
    pub supports_hit_conditional_breakpoints: bool,
    pub supports_log_points: bool,
}

impl Default for DapCapabilities {
    fn default() -> Self {
        DapCapabilities {
            supports_evaluate: true,
            supports_terminate: false,
            supports_configuration_done: false,
            supports_restart: false,
            supports_conditional_breakpoints: false,
            supports_hit_conditional_breakpoints: false,
            supports_log_points: false,
        }
    }
}

pub fn parse_capabilities(result: &Value) -> DapCapabilities {
    let flag = |name: &str| result.get(name).and_then(|v| v.as_bool()).unwrap_or(false);
    DapCapabilities {
        supports_evaluate: true,
        supports_terminate: flag("supportsTerminateRequest"),
        supports_configuration_done: flag("supportsConfigurationDoneRequest"),
        supports_restart: flag("supportsRestartRequest"),
        supports_conditional_breakpoints: flag("supportsConditionalBreakpoints"),
        supports_hit_conditional_breakpoints: flag("supportsHitConditionalBreakpoints"),
        supports_log_points: flag("supportsLogPoints"),
    }
}

pub fn parse_threads(result: &Value) -> Vec<i64> {
    let Some(items) = result.get("threads").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|t| t.get("id").and_then(|v| v.as_i64()))
        .collect()
}

/// Parse `stackTrace` response body. DAP lines/columns are 1-based; the
/// returned frames use 0-based lines and columns.
pub fn parse_stack_frames(result: &Value) -> Vec<DapFrame> {
    let Some(items) = result.get("stackFrames").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(id) = item.get("id").and_then(|v| v.as_i64()) else {
            continue;
        };
        let name = item
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("frame")
            .to_string();
        let source_path = item
            .get("source")
            .and_then(|s| s.get("path"))
            .and_then(|p| p.as_str())
            .filter(|p| !p.is_empty())
            .map(PathBuf::from);
        let line = item
            .get("line")
            .and_then(|v| v.as_u64())
            .unwrap_or(1)
            .saturating_sub(1) as usize;
        let column = item
            .get("column")
            .and_then(|v| v.as_u64())
            .unwrap_or(1)
            .saturating_sub(1) as usize;
        out.push(DapFrame {
            id,
            name,
            source_path,
            line,
            column,
        });
    }
    out
}

pub fn parse_scopes(result: &Value) -> Vec<DapScope> {
    let Some(items) = result.get("scopes").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|s| {
            let name = s.get("name").and_then(|v| v.as_str())?.to_string();
            let variables_reference = s
                .get("variablesReference")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let expensive = s
                .get("expensive")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            Some(DapScope {
                name,
                variables_reference,
                expensive,
            })
        })
        .collect()
}

pub fn parse_variables(result: &Value) -> Vec<DapVariable> {
    let Some(items) = result.get("variables").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|v| {
            let name = v.get("name").and_then(|x| x.as_str())?.to_string();
            let value = match v.get("value") {
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => String::new(),
            };
            let type_name = v
                .get("type")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let variables_reference = v
                .get("variablesReference")
                .and_then(|x| x.as_i64())
                .unwrap_or(0);
            Some(DapVariable {
                name,
                value,
                type_name,
                variables_reference,
            })
        })
        .collect()
}

pub fn parse_evaluate(result: &Value) -> String {
    match result.get("result") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BreakpointResult {
    pub verified: bool,
    pub line: Option<usize>,
    pub message: Option<String>,
}

pub fn parse_breakpoints(result: &Value) -> Vec<BreakpointResult> {
    let Some(items) = result.get("breakpoints").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    items
        .iter()
        .map(|b| BreakpointResult {
            verified: b
                .get("verified")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            line: b
                .get("line")
                .and_then(|v| v.as_u64())
                .map(|l| l.saturating_sub(1) as usize),
            message: b
                .get("message")
                .and_then(|v| v.as_str())
                .filter(|m| !m.is_empty())
                .map(str::to_string),
        })
        .collect()
}

/// DAP `initialize` request arguments for the given adapter type.
pub fn initialize_args(adapter_id: &str) -> Value {
    json!({
        "clientID": "bucode",
        "clientName": "bucode",
        "adapterID": adapter_id,
        "locale": "en-US",
        "linesStartAt1": true,
        "columnsStartAt1": true,
        "pathFormat": "path",
        "supportsVariableType": true,
        "supportsVariablePaging": false,
        "supportsRunInTerminalRequest": false,
        "supportsStartDebuggingRequest": false,
    })
}

/// DAP `setBreakpoints` arguments for one source file. Breakpoint lines are
/// 0-based in the model and 1-based on the wire. Conditional/hit-count/log
/// options are emitted when set; callers gate them on adapter capabilities.
pub fn set_breakpoints_args(path: &Path, breakpoints: &[Breakpoint]) -> Value {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let items: Vec<Value> = breakpoints
        .iter()
        .map(|bp| {
            let mut obj = json!({ "line": bp.line + 1 });
            if let Some(condition) = bp.condition.as_deref().filter(|s| !s.is_empty()) {
                obj["condition"] = json!(condition);
            }
            if let Some(hit) = bp.hit_condition.as_deref().filter(|s| !s.is_empty()) {
                obj["hitCondition"] = json!(hit);
            }
            if let Some(log) = bp.log_message.as_deref().filter(|s| !s.is_empty()) {
                obj["logMessage"] = json!(log);
            }
            obj
        })
        .collect();
    let lines: Vec<usize> = breakpoints.iter().map(|bp| bp.line + 1).collect();
    json!({
        "source": {
            "name": name,
            "path": path.display().to_string(),
        },
        "breakpoints": items,
        "lines": lines,
        "sourceModified": false,
    })
}

// ==========================================================================
// Client

struct Shared {
    tx: Mutex<Sender<Value>>,
    next_seq: AtomicI64,
    tags: Mutex<HashMap<i64, DapRequestTag>>,
    child: Mutex<Option<Child>>,
    closed: AtomicBool,
}

impl Shared {
    fn send_raw(&self, msg: Value) -> bool {
        if self.closed.load(Ordering::SeqCst) {
            return false;
        }
        let tx = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        tx.send(msg).is_ok()
    }

    fn stop(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let child = self.child.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// A running debug adapter handle (cheap to clone).
#[derive(Clone)]
pub struct DapClient {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for DapClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DapClient")
            .field("closed", &self.shared.closed.load(Ordering::SeqCst))
            .finish()
    }
}

impl DapClient {
    /// Spawn the adapter. The caller sends `initialize` once it has stored the
    /// client (see `initialize_args`); events are delivered on the reader
    /// thread through `on_event`.
    pub fn start(spec: &AdapterSpec, on_event: DapCallback) -> Result<DapClient, String> {
        if spec.command.is_empty() {
            return Err("empty debug adapter command".into());
        }
        let mut cmd = Command::new(&spec.command[0]);
        cmd.args(&spec.command[1..]);
        if let Some(cwd) = &spec.cwd {
            if cwd.is_dir() {
                cmd.current_dir(cwd);
            }
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", spec.command[0]))?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let stderr = child.stderr.take();
        let (tx, rx) = std::sync::mpsc::channel::<Value>();
        let shared = Arc::new(Shared {
            tx: Mutex::new(tx),
            next_seq: AtomicI64::new(1),
            tags: Mutex::new(HashMap::new()),
            child: Mutex::new(Some(child)),
            closed: AtomicBool::new(false),
        });

        // Writer thread: sole owner of stdin.
        {
            let mut stdin = stdin;
            let _ = thread::Builder::new()
                .name("bucode-dap-writer".into())
                .spawn(move || {
                    while let Ok(msg) = rx.recv() {
                        if write_frame(&mut stdin, &msg).is_err() {
                            break;
                        }
                    }
                    let _ = stdin.flush();
                });
        }

        // Stderr thread: forward adapter logs to the UI.
        if let Some(stderr) = stderr {
            let callback = on_event.clone();
            let _ = thread::Builder::new()
                .name("bucode-dap-stderr".into())
                .spawn(move || {
                    let reader = BufReader::new(stderr);
                    for line in reader.lines().map_while(Result::ok).take(4000) {
                        let line = line.trim();
                        if line.is_empty() {
                            continue;
                        }
                        callback(DapEvent::Log {
                            message: format!("[adapter] {line}"),
                        });
                    }
                });
        }

        // Reader thread: parse frames and dispatch events.
        {
            let shared_reader = shared.clone();
            let callback = on_event;
            let _ = thread::Builder::new()
                .name("bucode-dap-reader".into())
                .spawn(move || {
                    let mut reader = BufReader::new(stdout);
                    loop {
                        match read_frame(&mut reader) {
                            Ok(Some(msg)) => handle_incoming(&shared_reader, &msg, &callback),
                            Ok(None) => break,
                            Err(_) => break,
                        }
                    }
                    shared_reader.closed.store(true, Ordering::SeqCst);
                    let code = shared_reader
                        .child
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_mut()
                        .and_then(|c| c.try_wait().ok().flatten())
                        .and_then(|s| s.code());
                    callback(DapEvent::ProcessExited { code });
                });
        }

        Ok(DapClient { shared })
    }

    /// Send a request; `tag` is returned with the matching `Response` event.
    pub fn request(&self, command: &str, arguments: Value, tag: DapRequestTag) -> i64 {
        let seq = self.shared.next_seq.fetch_add(1, Ordering::SeqCst);
        self.shared
            .tags
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(seq, tag);
        let msg = json!({
            "seq": seq,
            "type": "request",
            "command": command,
            "arguments": arguments,
        });
        self.shared.send_raw(msg);
        seq
    }

    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::SeqCst)
    }

    /// Kill the adapter process and stop its threads.
    pub fn shutdown(&self) {
        self.shared.stop();
    }
}

fn handle_incoming(shared: &Arc<Shared>, msg: &Value, callback: &DapCallback) {
    let kind = msg.get("type").and_then(|t| t.as_str()).unwrap_or("");
    match kind {
        "response" => {
            let request_seq = msg.get("request_seq").and_then(|v| v.as_i64());
            let Some(request_seq) = request_seq else {
                return;
            };
            let tag = shared
                .tags
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&request_seq);
            let Some(tag) = tag else {
                return;
            };
            let success = msg
                .get("success")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let result = if success {
                Ok(msg.get("body").cloned().unwrap_or(Value::Null))
            } else {
                let message = msg
                    .get("message")
                    .and_then(|m| m.as_str())
                    .filter(|m| !m.is_empty())
                    .map(str::to_string)
                    .or_else(|| {
                        msg.get("body")
                            .and_then(|b| b.get("error"))
                            .and_then(|e| e.get("format"))
                            .and_then(|f| f.as_str())
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| "request failed".to_string());
                Err(message)
            };
            callback(DapEvent::Response { tag, result });
        }
        "event" => {
            let event = msg.get("event").and_then(|e| e.as_str()).unwrap_or("");
            let body = msg.get("body").cloned().unwrap_or(Value::Null);
            let event = match event {
                "initialized" => DapEvent::Initialized,
                "stopped" => {
                    let reason = body
                        .get("reason")
                        .and_then(|v| v.as_str())
                        .unwrap_or("pause")
                        .to_string();
                    let thread_id = body.get("threadId").and_then(|v| v.as_i64());
                    let description = body
                        .get("description")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let text = body
                        .get("text")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    DapEvent::Stopped {
                        reason,
                        thread_id,
                        description,
                        text,
                    }
                }
                "continued" => DapEvent::Continued {
                    thread_id: body.get("threadId").and_then(|v| v.as_i64()),
                },
                "output" => DapEvent::Output {
                    category: body
                        .get("category")
                        .and_then(|v| v.as_str())
                        .unwrap_or("console")
                        .to_string(),
                    text: body
                        .get("output")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                },
                "terminated" => DapEvent::Terminated,
                "exited" => DapEvent::Exited {
                    code: body.get("exitCode").and_then(|v| v.as_i64()).unwrap_or(0),
                },
                "breakpoint" => DapEvent::Breakpoint {
                    reason: body
                        .get("reason")
                        .and_then(|v| v.as_str())
                        .unwrap_or("changed")
                        .to_string(),
                    verified: body
                        .get("breakpoint")
                        .and_then(|b| b.get("verified"))
                        .and_then(|v| v.as_bool()),
                    line: body
                        .get("breakpoint")
                        .and_then(|b| b.get("line"))
                        .and_then(|v| v.as_i64()),
                    message: body
                        .get("breakpoint")
                        .and_then(|b| b.get("message"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                },
                "capabilities" => {
                    // Capabilities event carries a partial capabilities body;
                    // forward as a log-free no-op since response already set them.
                    DapEvent::Log {
                        message: String::new(),
                    }
                }
                _ => DapEvent::Log {
                    message: String::new(),
                },
            };
            // Empty log events are filtered out by the workbench.
            if let DapEvent::Log { message } = &event {
                if message.is_empty() {
                    return;
                }
            }
            callback(event);
        }
        "request" => {
            // Reverse request (launch, runInTerminal, ...). Answer with a
            // graceful failure so the adapter can continue.
            let seq = msg.get("seq").and_then(|v| v.as_i64()).unwrap_or(0);
            let command = msg
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let response = json!({
                "seq": 0,
                "type": "response",
                "request_seq": seq,
                "success": false,
                "command": command,
                "message": "not supported by bucode",
                "body": {},
            });
            shared.send_raw(response);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn frames_round_trip() {
        let mut buf: Vec<u8> = Vec::new();
        let msg = json!({"seq": 1, "type": "request", "command": "initialize", "arguments": {"x": "é"}});
        write_frame(&mut buf, &msg).unwrap();
        let text = String::from_utf8_lossy(&buf);
        assert!(text.starts_with("Content-Length: "));
        assert!(text.contains("\r\n\r\n"));
        let mut cursor = Cursor::new(buf);
        let back = read_frame(&mut cursor).unwrap().unwrap();
        assert_eq!(back, msg);
        assert!(read_frame(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn parses_dap_payloads() {
        let caps = parse_capabilities(&json!({
            "supportsConfigurationDoneRequest": true,
            "supportsTerminateRequest": true,
            "supportsRestartRequest": false,
            "supportsConditionalBreakpoints": true,
            "supportsHitConditionalBreakpoints": true,
            "supportsLogPoints": true
        }));
        assert!(caps.supports_configuration_done);
        assert!(caps.supports_terminate);
        assert!(!caps.supports_restart);
        assert!(caps.supports_evaluate);
        assert!(caps.supports_conditional_breakpoints);
        assert!(caps.supports_hit_conditional_breakpoints);
        assert!(caps.supports_log_points);

        let threads = parse_threads(&json!({"threads": [{"id": 1, "name": "main"}, {"id": 2}]}));
        assert_eq!(threads, vec![1, 2]);

        let frames = parse_stack_frames(&json!({
            "stackFrames": [
                {"id": 7, "name": "main", "source": {"path": "/tmp/main.rs"}, "line": 12, "column": 5},
                {"id": 8, "name": "lib", "line": 1, "column": 1}
            ]
        }));
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].id, 7);
        assert_eq!(frames[0].line, 11);
        assert_eq!(frames[0].column, 4);
        assert_eq!(frames[0].source_path, Some(PathBuf::from("/tmp/main.rs")));
        assert_eq!(frames[1].source_path, None);
        assert_eq!(frames[1].line, 0);

        let scopes = parse_scopes(&json!({
            "scopes": [{"name": "Locals", "variablesReference": 10, "expensive": false}]
        }));
        assert_eq!(scopes.len(), 1);
        assert_eq!(scopes[0].name, "Locals");
        assert_eq!(scopes[0].variables_reference, 10);

        let vars = parse_variables(&json!({
            "variables": [
                {"name": "x", "value": "42", "type": "int", "variablesReference": 0},
                {"name": "s", "value": "\"hi\"", "variablesReference": 3}
            ]
        }));
        assert_eq!(vars.len(), 2);
        assert_eq!(vars[0].value, "42");
        assert_eq!(vars[0].type_name.as_deref(), Some("int"));
        assert_eq!(vars[1].variables_reference, 3);

        assert_eq!(parse_evaluate(&json!({"result": "42", "variablesReference": 0})), "42");

        let bps = parse_breakpoints(&json!({
            "breakpoints": [
                {"verified": true, "line": 4},
                {"verified": false, "message": "no code"}
            ]
        }));
        assert_eq!(bps.len(), 2);
        assert!(bps[0].verified);
        assert_eq!(bps[0].line, Some(3));
        assert!(!bps[1].verified);
        assert_eq!(bps[1].message.as_deref(), Some("no code"));

        let path = Path::new("/tmp/a.rs");
        let bps = vec![
            Breakpoint {
                path: path.to_path_buf(),
                line: 0,
                verified: false,
                condition: Some("x > 1".into()),
                hit_condition: Some("3".into()),
                log_message: None,
            },
            Breakpoint {
                path: path.to_path_buf(),
                line: 4,
                verified: false,
                condition: None,
                hit_condition: None,
                log_message: Some("x={x}".into()),
            },
            Breakpoint {
                path: path.to_path_buf(),
                line: 7,
                verified: false,
                condition: None,
                hit_condition: None,
                log_message: None,
            },
        ];
        let args = set_breakpoints_args(path, &bps);
        assert_eq!(args["source"]["path"], "/tmp/a.rs");
        assert_eq!(args["source"]["name"], "a.rs");
        assert_eq!(args["breakpoints"][0]["line"], 1);
        assert_eq!(args["breakpoints"][0]["condition"], "x > 1");
        assert_eq!(args["breakpoints"][0]["hitCondition"], "3");
        assert!(args["breakpoints"][0].get("logMessage").is_none());
        assert_eq!(args["breakpoints"][1]["line"], 5);
        assert_eq!(args["breakpoints"][1]["logMessage"], "x={x}");
        assert!(args["breakpoints"][1].get("condition").is_none());
        assert_eq!(args["breakpoints"][2]["line"], 8);
        assert_eq!(args["lines"], json!([1, 5, 8]));
    }

    #[test]
    fn client_handshakes_with_mock_adapter() {
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("support")
            .join("mock_dap.py");
        if !crate::services::lsp::command_available("python3") {
            return;
        }
        let spec = AdapterSpec {
            command: vec!["python3".into(), script.to_string_lossy().into_owned()],
            adapter_id: "mock".into(),
            cwd: Some(std::env::temp_dir()),
        };
        let (tx, rx) = std::sync::mpsc::channel::<DapEvent>();
        let callback: DapCallback = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let client = DapClient::start(&spec, callback).unwrap();
        client.request(
            "initialize",
            initialize_args("mock"),
            DapRequestTag::Initialize,
        );
        let mut got_init_response = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline && !got_init_response {
            if let Ok(DapEvent::Response { tag, result }) =
                rx.recv_timeout(std::time::Duration::from_millis(200))
            {
                if tag == DapRequestTag::Initialize {
                    let caps = parse_capabilities(&result.unwrap());
                    assert!(caps.supports_configuration_done);
                    got_init_response = true;
                }
            }
        }
        assert!(got_init_response, "no initialize response");
        client.request(
            "launch",
            json!({"program": "/tmp/prog", "request": "launch"}),
            DapRequestTag::Launch,
        );
        let mut initialized = false;
        let mut launch_ok = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline && !(initialized && launch_ok) {
            match rx.recv_timeout(std::time::Duration::from_millis(200)) {
                Ok(DapEvent::Initialized) => initialized = true,
                Ok(DapEvent::Response { tag: DapRequestTag::Launch, result }) => {
                    assert!(result.is_ok());
                    launch_ok = true;
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
        assert!(initialized && launch_ok, "initialized={initialized} launch={launch_ok}");
        client.request("configurationDone", json!({}), DapRequestTag::ConfigurationDone);
        let mut stopped = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline && !stopped {
            if let Ok(DapEvent::Stopped { .. }) = rx.recv_timeout(std::time::Duration::from_millis(200)) {
                stopped = true;
            }
        }
        assert!(stopped, "adapter never reported stopped");
        client.request("disconnect", json!({"restart": false}), DapRequestTag::Disconnect);
        client.shutdown();
    }
}
