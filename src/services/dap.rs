//! Debug Adapter Protocol (DAP) client.
//!
//! Spawns a debug adapter over stdio, frames Content-Length JSON messages in
//! dedicated reader/writer threads, correlates responses by `request_seq`, and
//! forwards adapter events to the workbench through a callback. UI state and
//! session policy live in `workbench::debug`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{Value, json};

pub type DapCallback = Arc<dyn Fn(DapEvent) + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DapSpec {
    pub command: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
}

/// What a request expects back. Tags identify responses that drive UI state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DapRequestTag {
    Initialize,
    Launch,
    Attach,
    ConfigurationDone,
    SetBreakpoints {
        path: PathBuf,
    },
    SetExceptionBreakpoints,
    Threads,
    StackTrace {
        thread_id: i64,
    },
    Scopes {
        frame_id: i64,
    },
    Variables {
        variables_reference: i64,
    },
    Continue {
        thread_id: i64,
    },
    Next {
        thread_id: i64,
    },
    StepIn {
        thread_id: i64,
    },
    StepOut {
        thread_id: i64,
    },
    Pause {
        thread_id: i64,
    },
    Evaluate {
        expression: String,
        frame_id: Option<i64>,
        /// DAP context: "watch", "repl", "hover" or "clipboard".
        context: String,
    },
    Disconnect,
    Terminate,
}

#[derive(Clone, Debug)]
pub enum DapEvent {
    Response {
        tag: DapRequestTag,
        result: Result<Value, String>,
    },
    Event {
        name: String,
        body: Value,
    },
    /// The adapter's stdout closed (process exited or was killed).
    Exited {
        code: Option<i32>,
    },
    Log(String),
}

// ==========================================================================
// Framing

fn read_frame(reader: &mut impl BufRead) -> std::io::Result<Option<Value>> {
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

fn write_frame(writer: &mut impl Write, msg: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(msg)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

// ==========================================================================
// Client

struct Shared {
    tx: Mutex<Sender<Value>>,
    tags: Mutex<HashMap<i64, DapRequestTag>>,
    next_seq: AtomicI64,
    child: Mutex<Option<Child>>,
    closed: AtomicBool,
}

impl Shared {
    fn send_payload(&self, mut payload: Value, tag: Option<DapRequestTag>) -> Option<i64> {
        if self.closed.load(Ordering::SeqCst) {
            return None;
        }
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("seq".to_string(), json!(seq));
        }
        if let Some(tag) = tag {
            self.tags
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(seq, tag);
        }
        let sent = self
            .tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(payload)
            .is_ok();
        if !sent {
            self.closed.store(true, Ordering::SeqCst);
            return None;
        }
        Some(seq)
    }

    fn send_response(
        &self,
        request_seq: i64,
        command: &str,
        success: bool,
        message: Option<String>,
        body: Value,
    ) {
        let mut payload = json!({
            "type": "response",
            "request_seq": request_seq,
            "success": success,
            "command": command,
            "body": body,
        });
        if let Some(message) = message {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("message".to_string(), Value::String(message));
            }
        }
        let _ = self.send_payload(payload, None);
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

/// A running debug adapter handle (cheap to clone).
#[derive(Clone)]
pub struct DapClient {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for DapClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DapClient")
            .field("closed", &self.is_closed())
            .finish()
    }
}

impl DapClient {
    /// Spawn the adapter process. Events are delivered on its reader thread.
    pub fn start(spec: &DapSpec, on_event: DapCallback) -> Result<DapClient, String> {
        if spec.command.is_empty() || spec.command[0].trim().is_empty() {
            return Err("empty debug adapter command".into());
        }
        let mut cmd = Command::new(&spec.command[0]);
        cmd.args(&spec.command[1..]);
        if let Some(cwd) = &spec.cwd {
            if cwd.is_dir() {
                cmd.current_dir(cwd);
            }
        }
        for (key, value) in &spec.env {
            cmd.env(key, value);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("cannot start debug adapter {}: {e}", spec.command[0]))?;
        let stdin = child.stdin.take().ok_or("debug adapter has no stdin")?;
        let stdout = child.stdout.take().ok_or("debug adapter has no stdout")?;
        let stderr = child.stderr.take();
        let (tx, rx) = std::sync::mpsc::channel::<Value>();
        let shared = Arc::new(Shared {
            tx: Mutex::new(tx),
            tags: Mutex::new(HashMap::new()),
            next_seq: AtomicI64::new(1),
            child: Mutex::new(Some(child)),
            closed: AtomicBool::new(false),
        });

        // Writer thread: sole owner of the adapter's stdin.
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

        // Stderr thread: adapter logs feed the Debug Console / Output log.
        if let Some(stderr) = stderr {
            let callback = on_event.clone();
            let _ = thread::Builder::new()
                .name("bucode-dap-stderr".into())
                .spawn(move || {
                    let reader = BufReader::new(stderr);
                    for line in reader.lines().map_while(Result::ok).take(4000) {
                        if line.trim().is_empty() {
                            continue;
                        }
                        callback(DapEvent::Log(format!("[adapter] {line}")));
                    }
                });
        }

        // Reader thread: frames, responses, events and reverse requests.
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

    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::SeqCst)
    }

    /// Send a DAP request. Returns its sequence number, or `None` if the
    /// adapter is already closed.
    pub fn request(
        &self,
        command: &str,
        arguments: Option<Value>,
        tag: DapRequestTag,
    ) -> Option<i64> {
        let mut payload = json!({
            "type": "request",
            "command": command,
        });
        if let Some(arguments) = arguments {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("arguments".to_string(), arguments);
            }
        }
        self.shared.send_payload(payload, Some(tag))
    }

    /// Kill the adapter and release its process. Pending requests never
    /// receive responses after this call.
    pub fn shutdown(&self) {
        self.shared.stop();
    }
}

fn handle_incoming(shared: &Arc<Shared>, msg: &Value, callback: &DapCallback) {
    let kind = msg.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "response" => {
            let request_seq = msg.get("request_seq").and_then(Value::as_i64).unwrap_or(-1);
            let success = msg.get("success").and_then(Value::as_bool).unwrap_or(false);
            let command = msg
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let message = msg
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let body = msg.get("body").cloned().unwrap_or(Value::Null);
            let tag = shared
                .tags
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&request_seq);
            match tag {
                Some(tag) => {
                    let result = if success {
                        Ok(body)
                    } else if message.is_empty() {
                        Err(format!("{command} failed"))
                    } else {
                        Err(message)
                    };
                    callback(DapEvent::Response { tag, result });
                }
                None if !success => {
                    callback(DapEvent::Log(format!(
                        "DAP {command} failed: {}",
                        if message.is_empty() {
                            "unknown error"
                        } else {
                            &message
                        }
                    )));
                }
                None => {}
            }
        }
        "event" => {
            let name = msg
                .get("event")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let body = msg.get("body").cloned().unwrap_or(Value::Null);
            if !name.is_empty() {
                callback(DapEvent::Event { name, body });
            }
        }
        "request" => {
            // Reverse requests (runInTerminal, startDebugging, ...) are not
            // supported yet; answer cleanly so the adapter never hangs.
            let seq = msg.get("seq").and_then(Value::as_i64).unwrap_or(0);
            let command = msg
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("unsupported")
                .to_string();
            shared.send_response(
                seq,
                &command,
                false,
                Some(format!("bucode does not support {command}")),
                Value::Null,
            );
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::Duration;

    fn mock_script() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("support")
            .join("mock_dap.py")
    }

    #[test]
    fn frames_round_trip() {
        let mut buf = Vec::new();
        let msg = json!({"seq": 1, "type": "event", "event": "output", "body": {"output": "hé"}});
        write_frame(&mut buf, &msg).unwrap();
        let text = String::from_utf8_lossy(&buf);
        assert!(text.starts_with("Content-Length: "));
        assert!(text.contains("\r\n\r\n"));
        let mut cursor = Cursor::new(buf);
        assert_eq!(read_frame(&mut cursor).unwrap(), Some(msg));
        assert!(read_frame(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn malformed_frame_without_length_is_an_error() {
        let mut cursor = Cursor::new(b"X-Test: 1\r\n\r\n{}".to_vec());
        assert!(read_frame(&mut cursor).is_err());
    }

    #[test]
    fn client_handshakes_with_mock_adapter_and_receives_responses() {
        let script = mock_script();
        if !Path::new(&script).is_file() {
            return;
        }
        let (tx, rx) = mpsc::channel::<DapEvent>();
        let callback: DapCallback = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let spec = DapSpec {
            command: vec!["python3".to_string(), script.to_string_lossy().into_owned()],
            cwd: None,
            env: Vec::new(),
        };
        let client = DapClient::start(&spec, callback).expect("adapter starts");
        let seq = client
            .request(
                "initialize",
                Some(
                    json!({ "adapterID": "mock", "linesStartAt1": true, "columnsStartAt1": true }),
                ),
                DapRequestTag::Initialize,
            )
            .expect("request sent");
        assert!(seq >= 1);
        let mut got = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(DapEvent::Response {
                    tag: DapRequestTag::Initialize,
                    result,
                }) => {
                    assert!(result.is_ok(), "initialize failed: {result:?}");
                    got = true;
                    break;
                }
                Ok(_) => continue,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => break,
            }
        }
        assert!(got, "mock adapter did not answer initialize");
        client.shutdown();
        assert!(client.is_closed());
    }
}
