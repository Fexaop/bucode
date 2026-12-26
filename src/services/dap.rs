//! Debug Adapter Protocol (DAP) client.
//!
//! Spawns a debug adapter process and speaks `Content-Length` framed JSON over
//! stdin/stdout. Responses and events are forwarded through a callback; the
//! workbench posts them to the UI thread just like the LSP integration.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{Value, json};

pub type DapCallback = Arc<dyn Fn(DapEvent) + Send + Sync>;

#[derive(Clone, Debug)]
pub struct DapSpec {
    pub command: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct DapResponse {
    pub request_seq: i64,
    pub command: String,
    pub success: bool,
    pub message: Option<String>,
    pub body: Value,
}

#[derive(Clone, Debug)]
pub enum DapEvent {
    Response(DapResponse),
    Event { event: String, body: Value },
    Log(String),
    Exited { code: Option<i32> },
}

fn read_frame(reader: &mut impl BufRead) -> std::io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
            content_length = rest.trim().parse::<usize>().ok();
        }
    }
    let Some(len) = content_length else {
        return Ok(None);
    };
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    let value: Value = serde_json::from_slice(&body)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(value))
}

fn write_frame(writer: &mut impl Write, msg: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(msg)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

struct Shared {
    tx: Mutex<Sender<Value>>,
    next_seq: AtomicI64,
    child: Mutex<Option<Child>>,
    closed: AtomicBool,
}

impl Shared {
    fn send(&self, msg: Value) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let tx = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        let _ = tx.send(msg);
    }

    fn stop(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let child = self.child.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Handle to a running debug adapter.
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
    pub fn start(spec: &DapSpec, on_event: DapCallback) -> Result<DapClient, String> {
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
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("cannot start debug adapter {}: {e}", spec.command[0]))?;
        let stdin = child.stdin.take().ok_or("no debug adapter stdin")?;
        let stdout = child.stdout.take().ok_or("no debug adapter stdout")?;
        let stderr = child.stderr.take();
        let (tx, rx) = std::sync::mpsc::channel::<Value>();
        let shared = Arc::new(Shared {
            tx: Mutex::new(tx),
            next_seq: AtomicI64::new(1),
            child: Mutex::new(Some(child)),
            closed: AtomicBool::new(false),
        });

        // Writer thread owns stdin.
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

        // Stderr thread forwards adapter diagnostics.
        if let Some(stderr) = stderr {
            let callback = on_event.clone();
            let _ = thread::Builder::new()
                .name("bucode-dap-stderr".into())
                .spawn(move || {
                    let reader = BufReader::new(stderr);
                    for line in reader.lines().map_while(Result::ok).take(2000) {
                        if !line.trim().is_empty() {
                            callback(DapEvent::Log(line));
                        }
                    }
                });
        }

        // Reader thread parses DAP frames and answers reverse requests.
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
                    callback(DapEvent::Exited { code });
                });
        }

        Ok(DapClient { shared })
    }

    /// Send a DAP request and return its sequence number. The matching reply
    /// arrives as `DapEvent::Response` with `request_seq`.
    pub fn request(&self, command: &str, arguments: Value) -> i64 {
        let seq = self.shared.next_seq.fetch_add(1, Ordering::SeqCst);
        let mut msg = json!({
            "seq": seq,
            "type": "request",
            "command": command,
        });
        if !arguments.is_null() {
            msg["arguments"] = arguments;
        }
        self.shared.send(msg);
        seq
    }

    /// Terminate the adapter process.
    pub fn shutdown(&self) {
        self.shared.stop();
    }
}

fn handle_incoming(shared: &Arc<Shared>, msg: &Value, callback: &DapCallback) {
    match msg.get("type").and_then(|v| v.as_str()) {
        Some("response") => {
            callback(DapEvent::Response(DapResponse {
                request_seq: msg
                    .get("request_seq")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0),
                command: msg
                    .get("command")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                success: msg
                    .get("success")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                message: msg
                    .get("message")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                body: msg.get("body").cloned().unwrap_or(Value::Null),
            }));
        }
        Some("event") => {
            callback(DapEvent::Event {
                event: msg
                    .get("event")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                body: msg.get("body").cloned().unwrap_or(Value::Null),
            });
        }
        Some("request") => {
            // Reverse requests (runInTerminal, startDebugging, ...) are not
            // supported yet; reject them cleanly so the adapter can continue.
            let seq = msg.get("seq").and_then(|v| v.as_i64()).unwrap_or(0);
            let command = msg
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            shared.send(json!({
                "seq": 0,
                "type": "response",
                "request_seq": seq,
                "success": false,
                "command": command,
                "message": format!("bucode does not support adapter request '{command}'"),
            }));
        }
        _ => {}
    }
}
