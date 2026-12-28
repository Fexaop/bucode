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
use std::time::{Duration, Instant};

use dapts::{IEvent, IRequest};
use serde::{Deserialize, Serialize};
use serde_json::Value;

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

impl DapResponse {
    /// Decode the response body with the typed `dapts` response definition for
    /// request `R`.
    pub fn decode_body<R: IRequest>(&self) -> Result<R::Response, serde_json::Error> {
        serde_json::from_value(self.body.clone())
    }
}

/// Decode a DAP event body with the typed `dapts` event definition for `E`.
pub fn decode_event_body<E: IEvent>(body: &Value) -> Result<E::Body, serde_json::Error> {
    serde_json::from_value(body.clone())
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
    Event {
        event: String,
        body: Value,
    },
    ReverseRequest(DapReverseRequest),
    /// Raw DAP protocol message observed on the wire. `outgoing` is true for
    /// messages sent from the client to the adapter and false for messages
    /// received from the adapter. Used by debug adapter trackers.
    Protocol {
        outgoing: bool,
        message: Value,
    },
    Log(String),
    Exited {
        code: Option<i32>,
    },
}

const MAX_HEADER_LINE: usize = 8 * 1024;
const MAX_HEADER_COUNT: usize = 128;
const MAX_BODY_SIZE: usize = 64 * 1024 * 1024;
const MAX_STDERR_LINE: usize = 64 * 1024;

/// Read a single `\n`-terminated line without ever consuming more than `limit`
/// bytes of line content. Returns `Ok(None)` only at a clean EOF with no bytes
/// read for the current line.
fn read_bounded_line(
    reader: &mut impl BufRead,
    limit: usize,
    truncate: bool,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let mut saw_any = false;
    loop {
        let (chunk_len, found_newline) = {
            let buf = reader.fill_buf()?;
            if buf.is_empty() {
                if !saw_any {
                    return Ok(None);
                }
                return Ok(Some(line));
            }
            saw_any = true;
            if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                (pos + 1, true)
            } else {
                (buf.len(), false)
            }
        };
        {
            let buf = reader.fill_buf()?;
            let content = &buf[..chunk_len];
            let content = if found_newline {
                &content[..content.len().saturating_sub(1)]
            } else {
                content
            };
            if truncate {
                let remaining = limit.saturating_sub(line.len());
                let take = content.len().min(remaining);
                line.extend_from_slice(&content[..take]);
            } else {
                if line.len().saturating_add(content.len()) > limit {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "DAP header line exceeds maximum length",
                    ));
                }
                line.extend_from_slice(content);
            }
        }
        reader.consume(chunk_len);
        if found_newline {
            return Ok(Some(line));
        }
    }
}

fn read_frame(reader: &mut impl BufRead) -> std::io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut header_count = 0usize;
    loop {
        let Some(line) = read_bounded_line(reader, MAX_HEADER_LINE, false)? else {
            return Ok(None);
        };
        let line = String::from_utf8(line).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid DAP header: {e}"),
            )
        })?;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        header_count += 1;
        if header_count > MAX_HEADER_COUNT {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "too many DAP headers",
            ));
        }
        let Some((name, value)) = trimmed.split_once(':') else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "malformed DAP header",
            ));
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "duplicate Content-Length header",
                ));
            }
            let len = value.trim().parse::<usize>().map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("invalid Content-Length: {e}"),
                )
            })?;
            if len > MAX_BODY_SIZE {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("DAP message body too large: {len} bytes"),
                ));
            }
            content_length = Some(len);
        }
    }
    let Some(len) = content_length else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "missing Content-Length header",
        ));
    };
    let mut body = Vec::new();
    body.try_reserve_exact(len).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("cannot allocate DAP message body: {e}"),
        )
    })?;
    body.resize(len, 0);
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

/// Terminate an adapter process without blocking the caller on `wait`: kill
/// it, try one non-blocking reap, and hand any still-exiting child to a
/// detached reaper thread.
fn kill_and_reap_child(mut child: Child) {
    let _ = child.kill();
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let holder = Arc::new(Mutex::new(Some(child)));
    let worker = Arc::clone(&holder);
    let spawned = thread::Builder::new()
        .name("bucode-dap-reap-child".into())
        .spawn(move || {
            let child = worker
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(mut child) = child {
                let _ = child.wait();
            }
        });
    if spawned.is_err() {
        // Thread exhaustion fallback: still reap so the child cannot linger as
        // a zombie.
        if let Some(mut child) = holder.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = child.wait();
        }
    }
}

struct Shared {
    tx: Mutex<Option<Sender<Value>>>,
    next_seq: AtomicI64,
    child: Mutex<Option<Child>>,
    socket: Mutex<Option<TcpStream>>,
    closed: AtomicBool,
    transport_closed: AtomicBool,
    explicit_shutdown: AtomicBool,
    callback: DapCallback,
}

impl Shared {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || self.transport_closed.load(Ordering::SeqCst)
    }

    fn send(&self, msg: Value) {
        if self.is_closed() {
            return;
        }
        let sent = {
            let tx = self.tx.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_closed() {
                return;
            }
            let Some(tx) = tx.as_ref() else {
                return;
            };
            tx.send(msg.clone()).is_ok()
        };
        if !sent || self.is_closed() {
            return;
        }
        (self.callback)(DapEvent::Protocol {
            outgoing: true,
            message: msg,
        });
    }

    fn stop(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.transport_closed.store(true, Ordering::SeqCst);
        let tx = self.tx.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(tx);
        let socket = self.socket.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(socket) = socket {
            let _ = socket.shutdown(Shutdown::Both);
        }
        let child = self.child.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(child) = child {
            kill_and_reap_child(child);
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        // Threads only hold `Weak<Shared>` references, so dropping the last
        // `DapClient` (without calling `shutdown`) still terminates the
        // adapter and closes its pipes.
        self.stop();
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
        if let Some((host, port)) = &spec.server {
            let stream = connect_dap_server(host, *port)?;
            return Self::start_tcp(stream, on_event);
        }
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
        let stdin = match child.stdin.take() {
            Some(stdin) => stdin,
            None => {
                kill_and_reap_child(child);
                return Err("no debug adapter stdin".into());
            }
        };
        let stdout = match child.stdout.take() {
            Some(stdout) => stdout,
            None => {
                kill_and_reap_child(child);
                return Err("no debug adapter stdout".into());
            }
        };
        let stderr = child.stderr.take();
        Self::start_io(
            Box::new(stdin),
            Box::new(stdout),
            stderr,
            Some(child),
            None,
            on_event,
        )
    }

    /// Start a client over an already-connected TCP stream. The caller should
    /// establish the connection off the UI thread, then hand it to this method.
    pub fn start_tcp(stream: TcpStream, on_event: DapCallback) -> Result<DapClient, String> {
        let _ = stream.set_nodelay(true);
        let write_stream = stream
            .try_clone()
            .map_err(|e| format!("cannot clone debug adapter socket: {e}"))?;
        let read_stream = stream
            .try_clone()
            .map_err(|e| format!("cannot clone debug adapter socket: {e}"))?;
        Self::start_io(
            Box::new(write_stream),
            Box::new(read_stream),
            None,
            None,
            Some(stream),
            on_event,
        )
    }

    fn start_io(
        writer: Box<dyn Write + Send>,
        reader: Box<dyn Read + Send>,
        stderr: Option<std::process::ChildStderr>,
        child: Option<Child>,
        socket: Option<TcpStream>,
        on_event: DapCallback,
    ) -> Result<DapClient, String> {
        let (tx, rx) = std::sync::mpsc::channel::<Value>();
        let shared = Arc::new(Shared {
            tx: Mutex::new(Some(tx)),
            next_seq: AtomicI64::new(1),
            child: Mutex::new(child),
            socket: Mutex::new(socket),
            closed: AtomicBool::new(false),
            transport_closed: AtomicBool::new(false),
            explicit_shutdown: AtomicBool::new(false),
            callback: on_event.clone(),
        });

        // Writer thread owns the adapter input stream. It keeps only a weak
        // reference so the last `DapClient` drop can close the transport.
        {
            let mut writer = writer;
            let writer_shared = Arc::downgrade(&shared);
            let spawn_result = thread::Builder::new()
                .name("bucode-dap-writer".into())
                .spawn(move || {
                    let mut failed = false;
                    while let Ok(msg) = rx.recv() {
                        let Some(shared) = writer_shared.upgrade() else {
                            break;
                        };
                        if shared.is_closed() {
                            break;
                        }
                        drop(shared);
                        if write_frame(&mut writer, &msg).is_err() {
                            failed = true;
                            break;
                        }
                    }
                    if failed {
                        if let Some(shared) = writer_shared.upgrade() {
                            shared.transport_closed.store(true, Ordering::SeqCst);
                            shared.stop();
                        }
                    }
                    let _ = writer.flush();
                });
            if let Err(error) = spawn_result {
                shared.stop();
                return Err(format!("cannot start debug adapter writer: {error}"));
            }
        }

        // Stderr thread forwards adapter diagnostics (stdio adapters only).
        if let Some(stderr) = stderr {
            let callback = on_event.clone();
            let stderr_shared = Arc::downgrade(&shared);
            let spawn_result = thread::Builder::new()
                .name("bucode-dap-stderr".into())
                .spawn(move || {
                    let mut reader = BufReader::new(stderr);
                    let mut lines_seen = 0usize;
                    loop {
                        let alive = stderr_shared
                            .upgrade()
                            .is_some_and(|shared| !shared.is_closed());
                        if !alive {
                            break;
                        }
                        match read_bounded_line(&mut reader, MAX_STDERR_LINE, true) {
                            Ok(Some(line)) => {
                                if lines_seen < 2000 {
                                    lines_seen += 1;
                                    let text = String::from_utf8_lossy(&line);
                                    let text = text.trim_end_matches(['\r', '\n']);
                                    let alive = stderr_shared
                                        .upgrade()
                                        .is_some_and(|shared| !shared.is_closed());
                                    if !text.trim().is_empty() && alive {
                                        callback(DapEvent::Log(text.to_string()));
                                    }
                                }
                            }
                            Ok(None) => break,
                            Err(_) => break,
                        }
                    }
                });
            if let Err(error) = spawn_result {
                shared.stop();
                return Err(format!("cannot start debug adapter stderr reader: {error}"));
            }
        }

        // Reader thread parses DAP frames and forwards reverse requests. It
        // must not hold a strong reference across the blocking read or the
        // last `DapClient` drop could never close the transport.
        {
            let shared_reader = Arc::downgrade(&shared);
            let callback = on_event;
            let spawn_result = thread::Builder::new()
                .name("bucode-dap-reader".into())
                .spawn(move || {
                    let mut reader = BufReader::new(reader);
                    loop {
                        match shared_reader.upgrade() {
                            Some(shared) => {
                                if shared.is_closed() {
                                    break;
                                }
                            }
                            None => return,
                        }
                        match read_frame(&mut reader) {
                            Ok(Some(msg)) => {
                                let Some(shared) = shared_reader.upgrade() else {
                                    return;
                                };
                                if shared.is_closed() {
                                    break;
                                }
                                callback(DapEvent::Protocol {
                                    outgoing: false,
                                    message: msg.clone(),
                                });
                                if shared.is_closed() {
                                    break;
                                }
                                handle_incoming(msg, &shared.callback);
                            }
                            Ok(None) => break,
                            Err(_) => break,
                        }
                    }
                    let Some(shared_reader) = shared_reader.upgrade() else {
                        return;
                    };
                    let shutdown_requested = shared_reader.explicit_shutdown.load(Ordering::SeqCst);
                    shared_reader.transport_closed.store(true, Ordering::SeqCst);
                    let code = if shutdown_requested {
                        None
                    } else {
                        let deadline = Instant::now() + Duration::from_millis(100);
                        let mut code = None;
                        loop {
                            let status = {
                                let mut child = shared_reader
                                    .child
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                match child.as_mut() {
                                    Some(child) => child.try_wait().ok().flatten(),
                                    None => None,
                                }
                            };
                            if let Some(status) = status {
                                code = status.code();
                                break;
                            }
                            if Instant::now() >= deadline {
                                break;
                            }
                            thread::sleep(Duration::from_millis(5));
                        }
                        code
                    };
                    shared_reader.stop();
                    if !shutdown_requested {
                        callback(DapEvent::Exited { code });
                    }
                });
            if let Err(error) = spawn_result {
                shared.stop();
                return Err(format!("cannot start debug adapter reader: {error}"));
            }
        }

        Ok(DapClient { shared })
    }

    /// Send a DAP request and return its sequence number. The matching reply
    /// arrives as `DapEvent::Response` with `request_seq`.
    pub fn request(&self, command: &str, arguments: Value) -> i64 {
        let seq = self.shared.next_seq.fetch_add(1, Ordering::SeqCst);
        self.shared.send(encode_request(seq, command, arguments));
        seq
    }

    /// Send a strongly-typed DAP request using the `dapts` protocol types.
    pub fn request_typed<R: IRequest>(&self, arguments: &R::Arguments) -> i64 {
        let arguments = serde_json::to_value(arguments).unwrap_or(Value::Null);
        self.request(R::COMMAND, arguments)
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
        let seq = self.shared.next_seq.fetch_add(1, Ordering::SeqCst);
        self.shared.send(encode_response(
            seq,
            request_seq,
            command,
            success,
            message,
            body,
        ));
    }

    /// Terminate the adapter process.
    pub fn shutdown(&self) {
        self.shared.explicit_shutdown.store(true, Ordering::SeqCst);
        self.shared.stop();
    }
}

pub fn connect_dap_server(host: &str, port: u16) -> Result<TcpStream, String> {
    let host = host.trim();
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    let overall = Duration::from_secs(5);
    let deadline = Instant::now() + overall;
    // Callers that must stay responsive (the workbench) invoke this on a
    // worker thread, so resolve inline instead of spawning a detached resolver
    // thread that can outlive a timed-out attempt.
    let addrs = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve debug adapter server {host}:{port}: {e}"))?
        .collect::<Vec<_>>();
    let mut last_error = None;
    for addr in addrs {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            last_error = Some("connection timed out".to_string());
            break;
        }
        match TcpStream::connect_timeout(&addr, remaining) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error.to_string()),
        }
    }
    Err(format!(
        "cannot connect to debug adapter server {host}:{port}: {}",
        last_error.unwrap_or_else(|| "no addresses resolved".to_string())
    ))
}

/// Connect to a TCP debug adapter on a worker thread and start the DAP client
/// once the socket is established. `on_done` runs on that worker thread.
pub fn connect_server_async(
    host: String,
    port: u16,
    on_event: DapCallback,
    on_done: impl FnOnce(Result<DapClient, String>) + Send + 'static,
) -> Result<(), String> {
    let label_host = host.clone();
    thread::Builder::new()
        .name("bucode-dap-connect".into())
        .spawn(move || {
            let result = connect_dap_server(&host, port)
                .and_then(|stream| DapClient::start_tcp(stream, on_event));
            on_done(result);
        })
        .map(|_| ())
        .map_err(|e| format!("cannot start debug adapter connector for {label_host}:{port}: {e}"))
}

// `dapts` models request/response/event payloads but deliberately leaves out
// the base protocol's `type` tag and the response `seq`/`command` envelope
// fields, so these thin serde wrappers supply only that envelope glue.
#[derive(Serialize)]
struct WireRequest<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(flatten)]
    request: &'a dapts::Request,
}

#[derive(Serialize)]
struct WireResponseOut<'a> {
    seq: i64,
    #[serde(rename = "type")]
    kind: &'static str,
    command: &'a str,
    #[serde(flatten)]
    response: &'a dapts::Response,
}

#[derive(Deserialize)]
struct WireResponseIn {
    command: String,
    #[serde(flatten)]
    response: dapts::Response,
}

fn encode_request(seq: i64, command: &str, arguments: Value) -> Value {
    let request = dapts::Request::new(seq, command.to_string(), arguments);
    serde_json::to_value(WireRequest {
        kind: "request",
        request: &request,
    })
    .expect("DAP request serialization cannot fail")
}

fn encode_response(
    seq: i64,
    request_seq: i64,
    command: &str,
    success: bool,
    message: Option<&str>,
    body: Option<Value>,
) -> Value {
    let response = dapts::Response::new(request_seq, success, message.map(str::to_string), body);
    serde_json::to_value(WireResponseOut {
        seq,
        kind: "response",
        command,
        response: &response,
    })
    .expect("DAP response serialization cannot fail")
}

fn handle_incoming(msg: Value, callback: &DapCallback) {
    match msg.get("type").and_then(Value::as_str) {
        Some("response") => {
            if let Ok(envelope) = serde_json::from_value::<WireResponseIn>(msg) {
                let response = envelope.response;
                callback(DapEvent::Response(DapResponse {
                    request_seq: response.request_seq,
                    command: envelope.command,
                    success: response.success,
                    message: response.message,
                    body: response.body.unwrap_or(Value::Null),
                }));
            }
        }
        Some("event") => {
            if let Ok(event) = serde_json::from_value::<dapts::Event>(msg) {
                callback(DapEvent::Event {
                    event: event.event,
                    body: event.body,
                });
            }
        }
        Some("request") => {
            if let Ok(request) = serde_json::from_value::<dapts::Request>(msg) {
                callback(DapEvent::ReverseRequest(DapReverseRequest {
                    seq: request.seq,
                    command: request.command,
                    arguments: request.arguments,
                }));
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Cursor;

    fn framed(value: &Value) -> Vec<u8> {
        let body = serde_json::to_vec(value).unwrap();
        let mut bytes = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        bytes.extend_from_slice(&body);
        bytes
    }

    #[test]
    fn read_frame_accepts_bounded_valid_frames() {
        let value = json!({"seq": 1, "type": "event", "event": "initialized"});
        let mut bytes = framed(&value);
        let mut reader = Cursor::new(bytes.clone());
        assert_eq!(read_frame(&mut reader).unwrap(), Some(value));
        assert!(read_frame(&mut reader).unwrap().is_none());

        bytes.splice(0..14, b"content-length".iter().copied());
        let mut reader = Cursor::new(bytes);
        assert!(read_frame(&mut reader).unwrap().is_some());
    }

    #[test]
    fn read_frame_rejects_unbounded_header_lines() {
        let input = format!("X-Padding: {}\r\n\r\n", "a".repeat(MAX_HEADER_LINE + 1));
        let err = read_frame(&mut Cursor::new(input.into_bytes())).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn read_frame_rejects_oversized_bodies_before_allocating() {
        let input = format!("Content-Length: {}\r\n\r\n", MAX_BODY_SIZE + 1);
        let err = read_frame(&mut Cursor::new(input.into_bytes())).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn read_frame_rejects_malformed_and_excessive_headers() {
        let err =
            read_frame(&mut Cursor::new(b"Content-Length: nope\r\n\r\n[]".to_vec())).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        let mut headers = String::new();
        for i in 0..=MAX_HEADER_COUNT {
            headers.push_str(&format!("X-Header-{i}: value\r\n"));
        }
        headers.push_str("\r\n");
        let err = read_frame(&mut Cursor::new(headers.into_bytes())).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        let err = read_frame(&mut Cursor::new(b"X-Only: 1\r\n\r\n".to_vec())).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn read_frame_rejects_duplicate_content_length_headers() {
        for input in [
            b"Content-Length: 2\r\nContent-Length: 2\r\n\r\n[]".as_slice(),
            b"Content-Length: 2\r\ncontent-length: 4\r\n\r\n[]".as_slice(),
        ] {
            let err = read_frame(&mut Cursor::new(input.to_vec())).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn send_skips_protocol_callback_when_writer_channel_is_closed() {
        let (tx, rx) = std::sync::mpsc::channel();
        drop(rx);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_callback = seen.clone();
        let callback: DapCallback = Arc::new(move |event| {
            seen_callback.lock().unwrap().push(event);
        });
        let shared = Shared {
            tx: Mutex::new(Some(tx)),
            next_seq: AtomicI64::new(1),
            child: Mutex::new(None),
            socket: Mutex::new(None),
            closed: AtomicBool::new(false),
            transport_closed: AtomicBool::new(false),
            explicit_shutdown: AtomicBool::new(false),
            callback,
        };
        shared.send(json!({"seq": 1, "type": "request", "command": "threads"}));
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn read_frame_truncated_body_is_an_error() {
        let input = b"Content-Length: 10\r\n\r\n[]".to_vec();
        let err = read_frame(&mut Cursor::new(input)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn respond_assigns_incrementing_sequence_numbers() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_callback = seen.clone();
        let callback: DapCallback = Arc::new(move |event| {
            if let DapEvent::Protocol {
                outgoing: true,
                message,
            } = event
            {
                if message.get("type").and_then(|v| v.as_str()) == Some("response") {
                    let seq = message.get("seq").and_then(|v| v.as_i64()).unwrap_or(-1);
                    seen_callback.lock().unwrap().push(seq);
                }
            }
        });
        let shared = Arc::new(Shared {
            tx: Mutex::new(Some(tx)),
            next_seq: AtomicI64::new(1),
            child: Mutex::new(None),
            socket: Mutex::new(None),
            closed: AtomicBool::new(false),
            transport_closed: AtomicBool::new(false),
            explicit_shutdown: AtomicBool::new(false),
            callback,
        });
        let client = DapClient { shared };
        client.respond(3, "startDebugging", true, None, None);
        client.respond(4, "runInTerminal", false, None, Some("failed"));
        assert_eq!(*seen.lock().unwrap(), vec![1, 2]);
    }

    #[test]
    fn requests_use_dapts_typed_envelopes() {
        let (tx, rx) = std::sync::mpsc::channel();
        let callback: DapCallback = Arc::new(|_| {});
        let shared = Arc::new(Shared {
            tx: Mutex::new(Some(tx)),
            next_seq: AtomicI64::new(1),
            child: Mutex::new(None),
            socket: Mutex::new(None),
            closed: AtomicBool::new(false),
            transport_closed: AtomicBool::new(false),
            explicit_shutdown: AtomicBool::new(false),
            callback,
        });
        let client = DapClient { shared };
        assert_eq!(client.request_typed::<dapts::request::Threads>(&()), 1);
        let msg = rx.recv().unwrap();
        assert_eq!(msg["seq"], 1);
        assert_eq!(msg["type"], "request");
        assert_eq!(msg["command"], "threads");
        assert!(msg.get("arguments").is_none());

        let seq = client.request("evaluate", json!({"expression": "x", "frameId": 7}));
        assert_eq!(seq, 2);
        let msg = rx.recv().unwrap();
        let request: dapts::Request = serde_json::from_value(msg).unwrap();
        assert_eq!(request.command, "evaluate");
        let args = serde_json::from_value::<dapts::EvaluateArguments>(request.arguments).unwrap();
        assert_eq!(args.expression, "x");
        assert_eq!(args.frame_id, Some(7));
    }

    #[test]
    fn connect_server_async_reports_worker_connection_failure() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let (tx, rx) = std::sync::mpsc::channel();
        let callback: DapCallback = Arc::new(|_| {});
        connect_server_async(
            "127.0.0.1".to_string(),
            port,
            callback,
            move |result| {
                let _ = tx.send(result.map(|_| ()));
            },
        )
        .unwrap();
        let result = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("connector callback should run");
        assert!(result.is_err(), "closed port must fail to connect");
    }

    #[test]
    fn dropping_last_client_stops_adapter_and_releases_shared() {
        let spec = DapSpec {
            command: vec!["sh".into(), "-c".into(), "exec sleep 30".into()],
            cwd: None,
            env: Vec::new(),
            env_remove: Vec::new(),
            server: None,
        };
        let callback: DapCallback = Arc::new(|_| {});
        let client = DapClient::start(&spec, callback).unwrap();
        let weak = Arc::downgrade(&client.shared);
        drop(client);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn incoming_messages_decode_with_dapts_types() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_callback = seen.clone();
        let callback: DapCallback = Arc::new(move |event| {
            seen_callback.lock().unwrap().push(event);
        });

        handle_incoming(
            json!({
                "seq": 4,
                "type": "response",
                "request_seq": 2,
                "success": true,
                "command": "setBreakpoints",
                "body": { "breakpoints": [{"verified": true, "line": 3, "id": 9}] }
            }),
            &callback,
        );
        handle_incoming(
            json!({
                "seq": 5,
                "type": "event",
                "event": "output",
                "body": { "category": "stdout", "output": "hello\n" }
            }),
            &callback,
        );
        handle_incoming(
            json!({
                "seq": 6,
                "type": "request",
                "command": "runInTerminal",
                "arguments": { "kind": "integrated", "title": "Run", "cwd": "/tmp", "args": ["/bin/true"] }
            }),
            &callback,
        );
        handle_incoming(json!({"type": "bogus"}), &callback);

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        match &seen[0] {
            DapEvent::Response(resp) => {
                assert_eq!(resp.request_seq, 2);
                assert_eq!(resp.command, "setBreakpoints");
                let decoded = resp
                    .decode_body::<dapts::request::SetBreakpoints>()
                    .unwrap();
                assert_eq!(decoded.breakpoints.len(), 1);
                assert!(decoded.breakpoints[0].verified);
                assert_eq!(decoded.breakpoints[0].line, Some(3));
            }
            _ => panic!("expected response"),
        }
        match &seen[1] {
            DapEvent::Event { event, body } => {
                assert_eq!(event, "output");
                let decoded = decode_event_body::<dapts::event::Output>(body).unwrap();
                assert_eq!(decoded.output, "hello\n");
                assert_eq!(decoded.category, Some(dapts::OutputEventCategory::Stdout));
            }
            _ => panic!("expected event"),
        }
        match &seen[2] {
            DapEvent::ReverseRequest(request) => {
                assert_eq!(request.seq, 6);
                assert_eq!(request.command, "runInTerminal");
                assert_eq!(request.arguments["kind"], "integrated");
            }
            _ => panic!("expected reverse request"),
        }
    }
}
