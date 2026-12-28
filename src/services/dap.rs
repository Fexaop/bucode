//! Debug Adapter Protocol (DAP) client.
//!
//! Spawns a debug adapter process and speaks `Content-Length` framed JSON over
//! stdin/stdout. Responses and events are forwarded through a callback; the
//! workbench posts them to the UI thread just like the LSP integration.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

pub type DapCallback = Arc<dyn Fn(DapEvent) + Send + Sync>;

#[derive(Clone, Debug)]
pub struct DapSpec {
    /// Stdio adapter command (empty when `server` is set).
    pub command: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<String>,
    /// TCP server endpoint `(host, port)` for `DebugAdapterServer`.
    pub server: Option<(String, u16)>,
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
pub struct DapReverseRequest {
    pub seq: i64,
    pub command: String,
    pub arguments: Value,
}

#[derive(Clone, Debug)]
pub enum DapEvent {
    Response(DapResponse),
    Event { event: String, body: Value },
    ReverseRequest(DapReverseRequest),
    /// Raw DAP protocol message observed on the wire. `outgoing` is true for
    /// messages sent from the client to the adapter and false for messages
    /// received from the adapter. Used by debug adapter trackers.
    Protocol { outgoing: bool, message: Value },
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
    socket: Mutex<Option<TcpStream>>,
    closed: AtomicBool,
    callback: DapCallback,
}

impl Shared {
    fn send(&self, msg: Value) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        (self.callback)(DapEvent::Protocol {
            outgoing: true,
            message: msg.clone(),
        });
        let tx = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        let _ = tx.send(msg);
    }

    fn stop(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let socket = self.socket.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(socket) = socket {
            let _ = socket.shutdown(Shutdown::Both);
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
        let (writer, reader, stderr, child, socket): (
            Box<dyn Write + Send>,
            Box<dyn Read + Send>,
            Option<std::process::ChildStderr>,
            Option<Child>,
            Option<TcpStream>,
        ) = if let Some((host, port)) = &spec.server {
            let stream = connect_dap_server(host, *port)?;
            let _ = stream.set_nodelay(true);
            let write_stream = stream
                .try_clone()
                .map_err(|e| format!("cannot clone debug adapter socket: {e}"))?;
            let read_stream = stream
                .try_clone()
                .map_err(|e| format!("cannot clone debug adapter socket: {e}"))?;
            (
                Box::new(write_stream),
                Box::new(read_stream),
                None,
                None,
                Some(stream),
            )
        } else {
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
            for key in &spec.env_remove {
                cmd.env_remove(key);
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
            (Box::new(stdin), Box::new(stdout), stderr, Some(child), None)
        };
        let (tx, rx) = std::sync::mpsc::channel::<Value>();
        let shared = Arc::new(Shared {
            tx: Mutex::new(tx),
            next_seq: AtomicI64::new(1),
            child: Mutex::new(child),
            socket: Mutex::new(socket),
            closed: AtomicBool::new(false),
            callback: on_event.clone(),
        });

        // Writer thread owns the adapter input stream.
        {
            let mut writer = writer;
            let _ = thread::Builder::new()
                .name("bucode-dap-writer".into())
                .spawn(move || {
                    while let Ok(msg) = rx.recv() {
                        if write_frame(&mut writer, &msg).is_err() {
                            break;
                        }
                    }
                    let _ = writer.flush();
                });
        }

        // Stderr thread forwards adapter diagnostics (stdio adapters only).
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

        // Reader thread parses DAP frames and forwards reverse requests.
        {
            let shared_reader = shared.clone();
            let callback = on_event;
            let _ = thread::Builder::new()
                .name("bucode-dap-reader".into())
                .spawn(move || {
                    let mut reader = BufReader::new(reader);
                    loop {
                        match read_frame(&mut reader) {
                            Ok(Some(msg)) => {
                                callback(DapEvent::Protocol {
                                    outgoing: false,
                                    message: msg.clone(),
                                });
                                handle_incoming(&msg, &callback);
                            }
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

    /// Send the response to an adapter-initiated (`runInTerminal`,
    /// `startDebugging`, ...) request.
    pub fn respond(
        &self,
        request_seq: i64,
        command: &str,
        success: bool,
        body: Option<Value>,
        message: Option<&str>,
    ) {
        let mut msg = json!({
            "seq": 0,
            "type": "response",
            "request_seq": request_seq,
            "success": success,
            "command": command,
        });
        if let Some(message) = message {
            msg["message"] = json!(message);
        }
        if let Some(body) = body {
            msg["body"] = body;
        }
        self.shared.send(msg);
    }

    /// Terminate the adapter process.
    pub fn shutdown(&self) {
        self.shared.stop();
    }
}

fn connect_dap_server(host: &str, port: u16) -> Result<TcpStream, String> {
    let host = host.trim();
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    let addrs = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve debug adapter server {host}:{port}: {e}"))?;
    let mut last_error = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    Err(format!(
        "cannot connect to debug adapter server {host}:{port}: {}",
        last_error
            .map(|error| error.to_string())
            .unwrap_or_else(|| "no addresses resolved".to_string())
    ))
}

fn handle_incoming(msg: &Value, callback: &DapCallback) {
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
            let seq = msg.get("seq").and_then(|v| v.as_i64()).unwrap_or(0);
            let command = msg
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let arguments = msg.get("arguments").cloned().unwrap_or(Value::Null);
            callback(DapEvent::ReverseRequest(DapReverseRequest {
                seq,
                command,
                arguments,
            }));
        }
        _ => {}
    }
}
