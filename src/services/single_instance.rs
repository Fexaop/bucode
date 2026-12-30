//! Single-instance CLI handoff: a bounded Unix-domain socket lets later
//! `bucode PATH` invocations hand their paths, URIs, diff/merge requests and
//! `--wait` completion over to the already-running window.
//!
//! The listener thread only parses and validates requests; UI mutation and
//! `--wait` document tracking happen on the UI thread through the supplied
//! dispatch closure, which receives a reply channel.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use serde::{Deserialize, Serialize};

use crate::model::uri::UriTarget;

/// Hard caps for requests read from the local socket (untrusted input).
pub const MAX_HANDOFF_BYTES: usize = 256 * 1024;
pub const MAX_HANDOFF_PATHS: usize = 512;
pub const MAX_HANDOFF_URIS: usize = 64;
pub const MAX_HANDOFF_PATH_BYTES: usize = 4096;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HandoffGoto {
    pub path: PathBuf,
    pub line: usize,
    pub column: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HandoffDiff {
    pub left: PathBuf,
    pub right: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HandoffMerge {
    pub path1: PathBuf,
    pub path2: PathBuf,
    pub base: PathBuf,
    pub result: PathBuf,
}

/// Payload sent from a secondary CLI invocation to the primary window.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct HandoffRequest {
    pub paths: Vec<PathBuf>,
    pub goto: Option<HandoffGoto>,
    pub uris: Vec<UriTarget>,
    pub diff: Option<HandoffDiff>,
    pub merge: Option<HandoffMerge>,
    pub wait: bool,
}

impl Default for HandoffRequest {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            goto: None,
            uris: Vec::new(),
            diff: None,
            merge: None,
            wait: false,
        }
    }
}

impl HandoffRequest {
    pub fn validate(&self) -> Result<(), String> {
        if self.paths.len() > MAX_HANDOFF_PATHS {
            return Err(format!("too many paths ({})", self.paths.len()));
        }
        if self.uris.len() > MAX_HANDOFF_URIS {
            return Err(format!("too many URIs ({})", self.uris.len()));
        }
        for path in self
            .paths
            .iter()
            .chain(self.goto.iter().map(|g| &g.path))
            .chain(self.diff.iter().flat_map(|d| [&d.left, &d.right]))
            .chain(
                self.merge
                    .iter()
                    .flat_map(|m| [&m.path1, &m.path2, &m.base, &m.result]),
            )
        {
            validate_path(path)?;
        }
        if let Some(goto) = &self.goto {
            if goto.line == 0 {
                return Err("goto line must be >= 1".into());
            }
        }
        Ok(())
    }
}

fn validate_path(path: &Path) -> Result<(), String> {
    let raw = path.as_os_str().to_string_lossy();
    if raw.len() > MAX_HANDOFF_PATH_BYTES {
        return Err("path exceeds the handoff limit".into());
    }
    if raw.contains('\0') {
        return Err("path contains a NUL byte".into());
    }
    Ok(())
}

/// Reply sent from the UI thread to the socket worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandoffUpdate {
    /// The request was applied; the target window is now showing it.
    Accepted,
    /// The request was rejected before any UI change.
    Rejected(String),
    /// Every document/view opened by a `--wait` request has closed.
    Closed,
}

pub type HandoffDispatch = std::sync::Arc<dyn Fn(HandoffRequest, Sender<HandoffUpdate>) + Send + Sync>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
enum HandoffResponse {
    Ok { wait: bool },
    Closed,
    Error { message: String },
}

/// Result of trying to hand a request to an already-running instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandoffOutcome {
    /// No primary listener answered; the caller should become the primary.
    NoServer,
    /// The primary accepted the request (and waited when requested).
    Delivered,
}

fn socket_name(config_dir: &Path) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    config_dir.hash(&mut hasher);
    format!("bucode-{:016x}.sock", hasher.finish())
}

/// Stable per-user-data-dir socket path for single-instance handoff.
pub fn socket_path(config_dir: &Path) -> PathBuf {
    // Hash a stable absolute path without canonicalizing: the config
    // directory may be created or symlinked between the primary startup and a
    // later CLI invocation, and both invocations must derive the same socket.
    let resolved = if config_dir.is_absolute() {
        config_dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(config_dir))
            .unwrap_or_else(|_| config_dir.to_path_buf())
    };
    std::env::temp_dir().join(socket_name(&resolved))
}

/// Resolve a CLI path against `cwd` so the receiving window, which may have a
/// different working directory, opens the same file.
pub fn resolve_cli_path(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    const WORKER_LIMIT: usize = 16;
    const ACCEPT_POLL: Duration = Duration::from_millis(15);
    const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
    const ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);

    /// A bound listener not yet accepting connections.
    pub struct SingleInstanceListener {
        listener: UnixListener,
        socket: PathBuf,
    }

    /// Owned running listener; shutting it down stops the accept thread and
    /// removes the socket file.
    pub struct SingleInstanceHandle {
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
        socket: PathBuf,
    }

    impl SingleInstanceHandle {
        pub fn socket(&self) -> &Path {
            &self.socket
        }

        pub fn shutdown(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
            let _ = std::fs::remove_file(&self.socket);
        }
    }

    impl Drop for SingleInstanceHandle {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    impl SingleInstanceListener {
        pub fn start(self, dispatch: HandoffDispatch) -> SingleInstanceHandle {
            let stop = Arc::new(AtomicBool::new(false));
            let stop_thread = stop.clone();
            let socket = self.socket.clone();
            let active = Arc::new(AtomicUsize::new(0));
            let thread = thread::Builder::new()
                .name("bucode-single-instance".into())
                .spawn(move || {
                    let listener = self.listener;
                    while !stop_thread.load(Ordering::Relaxed) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                let current = active.fetch_add(1, Ordering::SeqCst);
                                if current >= WORKER_LIMIT {
                                    active.fetch_sub(1, Ordering::SeqCst);
                                    drop(stream);
                                    continue;
                                }
                                let dispatch = dispatch.clone();
                                let active = active.clone();
                                let _ = thread::Builder::new()
                                    .name("bucode-handoff".into())
                                    .spawn(move || {
                                        handle_connection(stream, dispatch);
                                        active.fetch_sub(1, Ordering::SeqCst);
                                    });
                            }
                            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(ACCEPT_POLL);
                            }
                            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                            Err(_) => thread::sleep(ACCEPT_POLL),
                        }
                    }
                })
                .expect("spawn single-instance listener");
            SingleInstanceHandle {
                stop,
                thread: Some(thread),
                socket,
            }
        }
    }

    /// Bind the primary listener. Returns `Ok(None)` when another live
    /// listener already owns the socket path.
    pub fn bind_listener(socket: &Path) -> std::io::Result<Option<SingleInstanceListener>> {
        if let Some(parent) = socket.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::symlink_metadata(socket) {
            Ok(meta) => {
                if !meta.file_type().is_socket() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        format!("{} exists and is not a socket", socket.display()),
                    ));
                }
                match UnixStream::connect(socket) {
                    Ok(_) => return Ok(None),
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::ConnectionRefused
                                | std::io::ErrorKind::NotFound
                        ) =>
                    {
                        let _ = std::fs::remove_file(socket);
                    }
                    Err(err) => return Err(err),
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let listener = match UnixListener::bind(socket) {
            Ok(listener) => listener,
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => return Ok(None),
            Err(err) => return Err(err),
        };
        let _ = std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600));
        listener.set_nonblocking(true)?;
        Ok(Some(SingleInstanceListener {
            listener,
            socket: socket.to_path_buf(),
        }))
    }

    /// Try to deliver `request` to a live primary. Blocks until the primary
    /// acknowledges, and when `request.wait` is set until the opened documents
    /// close (or the primary exits).
    pub fn try_handoff(socket: &Path, request: &HandoffRequest) -> Result<HandoffOutcome, String> {
        request.validate()?;
        let mut stream = match UnixStream::connect(socket) {
            Ok(stream) => stream,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                ) =>
            {
                return Ok(HandoffOutcome::NoServer);
            }
            Err(err) => return Err(err.to_string()),
        };
        let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));
        let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
        let mut payload =
            serde_json::to_vec(request).map_err(|err| format!("encode handoff: {err}"))?;
        if payload.len() > MAX_HANDOFF_BYTES {
            return Err("handoff request is too large".into());
        }
        payload.push(b'\n');
        stream
            .write_all(&payload)
            .and_then(|_| stream.flush())
            .map_err(|err| format!("send handoff: {err}"))?;
        let reader_stream = stream
            .try_clone()
            .map_err(|err| format!("clone handoff socket: {err}"))?;
        let mut reader = BufReader::new(reader_stream);
        let Some(line) = read_line_bounded(&mut reader, 16 * 1024)? else {
            return Err("primary closed the connection".into());
        };
        match serde_json::from_slice::<HandoffResponse>(&line)
            .map_err(|err| format!("invalid handoff response: {err}"))?
        {
            HandoffResponse::Ok { wait } => {
                if wait && request.wait {
                    // The primary answers with Closed (or simply closes) once
                    // the request's documents are closed. This is intentionally
                    // blocking: that is `--wait`'s contract.
                    let _ = stream.set_read_timeout(None);
                    let _ = reader.get_ref().set_read_timeout(None);
                    match read_line_bounded(&mut reader, 16 * 1024) {
                        Ok(Some(line)) => {
                            if let Ok(HandoffResponse::Error { message }) =
                                serde_json::from_slice::<HandoffResponse>(&line)
                            {
                                return Err(message);
                            }
                        }
                        Ok(None) => {}
                        Err(err) => return Err(err),
                    }
                }
                Ok(HandoffOutcome::Delivered)
            }
            HandoffResponse::Closed => Ok(HandoffOutcome::Delivered),
            HandoffResponse::Error { message } => Err(message),
        }
    }

    fn handle_connection(mut stream: UnixStream, dispatch: HandoffDispatch) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));
        let Ok(reader_stream) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(reader_stream);
        let request = match read_line_bounded(&mut reader, MAX_HANDOFF_BYTES + 1) {
            Ok(Some(line)) => match serde_json::from_slice::<HandoffRequest>(&line) {
                Ok(request) => match request.validate() {
                    Ok(()) => request,
                    Err(message) => {
                        let _ = write_response(&mut stream, &HandoffResponse::Error { message });
                        return;
                    }
                },
                Err(err) => {
                    let _ = write_response(
                        &mut stream,
                        &HandoffResponse::Error {
                            message: format!("invalid handoff request: {err}"),
                        },
                    );
                    return;
                }
            },
            Ok(None) => return,
            Err(message) => {
                let _ = write_response(&mut stream, &HandoffResponse::Error { message });
                return;
            }
        };
        let (tx, rx) = mpsc::channel::<HandoffUpdate>();
        dispatch(request.clone(), tx);
        let first = match rx.recv_timeout(ACCEPT_TIMEOUT) {
            Ok(update) => update,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = write_response(
                    &mut stream,
                    &HandoffResponse::Error {
                        message: "target window did not accept the handoff".into(),
                    },
                );
                return;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = write_response(
                    &mut stream,
                    &HandoffResponse::Error {
                        message: "target window is unavailable".into(),
                    },
                );
                return;
            }
        };
        match first {
            HandoffUpdate::Accepted => {
                let _ = write_response(
                    &mut stream,
                    &HandoffResponse::Ok {
                        wait: request.wait,
                    },
                );
                if request.wait {
                    let _ = stream.flush();
                    let _ = rx.recv();
                    let _ = write_response(&mut stream, &HandoffResponse::Closed);
                }
            }
            HandoffUpdate::Rejected(message) => {
                let _ = write_response(&mut stream, &HandoffResponse::Error { message });
            }
            HandoffUpdate::Closed => {
                let _ = write_response(
                    &mut stream,
                    &HandoffResponse::Ok {
                        wait: request.wait,
                    },
                );
                if request.wait {
                    let _ = write_response(&mut stream, &HandoffResponse::Closed);
                }
            }
        }
    }

    fn write_response(stream: &mut UnixStream, response: &HandoffResponse) -> Result<(), String> {
        let mut bytes = serde_json::to_vec(response).map_err(|err| err.to_string())?;
        bytes.push(b'\n');
        stream
            .write_all(&bytes)
            .and_then(|_| stream.flush())
            .map_err(|err| err.to_string())
    }

    /// Read one newline-terminated line, refusing payloads over `limit` bytes.
    /// Returns `Ok(None)` on a clean EOF before any bytes.
    fn read_line_bounded<R: BufRead>(reader: &mut R, limit: usize) -> Result<Option<Vec<u8>>, String> {
        let mut out = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            match reader.read(&mut byte) {
                Ok(0) if out.is_empty() => return Ok(None),
                Ok(0) => return Err("truncated handoff message".into()),
                Ok(_) => {
                    if byte[0] == b'\n' {
                        return Ok(Some(out));
                    }
                    if out.len() >= limit {
                        return Err("handoff message exceeds size limit".into());
                    }
                    out.push(byte[0]);
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err.to_string()),
            }
        }
    }
}

#[cfg(unix)]
pub use unix::{
    SingleInstanceHandle, SingleInstanceListener, bind_listener, try_handoff,
};

#[cfg(not(unix))]
mod fallback {
    use super::*;

    pub struct SingleInstanceListener;

    pub struct SingleInstanceHandle;

    impl SingleInstanceHandle {
        pub fn socket(&self) -> &Path {
            Path::new("")
        }

        pub fn shutdown(&mut self) {}
    }

    pub fn bind_listener(_socket: &Path) -> std::io::Result<Option<SingleInstanceListener>> {
        Ok(None)
    }

    pub fn try_handoff(
        _socket: &Path,
        _request: &HandoffRequest,
    ) -> Result<HandoffOutcome, String> {
        Ok(HandoffOutcome::NoServer)
    }
}

#[cfg(not(unix))]
pub use fallback::{
    SingleInstanceHandle, SingleInstanceListener, bind_listener, try_handoff,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn request_validation_caps_inputs() {
        let mut request = HandoffRequest {
            paths: vec![PathBuf::from("/tmp/a.rs")],
            ..HandoffRequest::default()
        };
        assert!(request.validate().is_ok());

        request.paths = (0..=MAX_HANDOFF_PATHS)
            .map(|i| PathBuf::from(format!("/tmp/{i}.rs")))
            .collect();
        assert!(request.validate().unwrap_err().contains("too many paths"));

        request.paths = vec![PathBuf::from("a\0b")];
        assert!(request.validate().unwrap_err().contains("NUL"));

        let request = HandoffRequest {
            goto: Some(HandoffGoto {
                path: PathBuf::from("/tmp/a.rs"),
                line: 0,
                column: None,
            }),
            ..HandoffRequest::default()
        };
        assert!(request.validate().unwrap_err().contains("goto line"));

        let mut request = HandoffRequest::default();
        request.uris = (0..=MAX_HANDOFF_URIS)
            .map(|i| UriTarget::Settings {
                query: format!("q{i}"),
            })
            .collect();
        assert!(request.validate().unwrap_err().contains("too many URIs"));
    }

    #[test]
    fn resolve_cli_path_joins_relative_paths() {
        let cwd = Path::new("/work/project");
        assert_eq!(
            resolve_cli_path(cwd, Path::new("src/a.rs")),
            PathBuf::from("/work/project/src/a.rs")
        );
        assert_eq!(
            resolve_cli_path(cwd, Path::new("/abs/b.rs")),
            PathBuf::from("/abs/b.rs")
        );
    }

    #[test]
    fn socket_path_is_stable_and_scoped_to_config_dir() {
        let a = socket_path(Path::new("/tmp/bucode-test-config-a"));
        let b = socket_path(Path::new("/tmp/bucode-test-config-b"));
        assert_eq!(a, socket_path(Path::new("/tmp/bucode-test-config-a")));
        assert_ne!(a, b);
        assert!(a.to_string_lossy().ends_with(".sock"));
    }

    #[cfg(unix)]
    #[test]
    fn handoff_accepts_waits_for_close_and_rejects_invalid_payload() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!(
            "bucode-handoff-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("instance.sock");
        let listener = bind_listener(&socket).unwrap().expect("bind listener");
        let (accepted_tx, accepted_rx) = mpsc::channel::<mpsc::Sender<HandoffUpdate>>();
        let dispatch: HandoffDispatch = Arc::new(move |request, reply| {
            let _ = request;
            let _ = accepted_tx.send(reply.clone());
            let _ = reply.send(HandoffUpdate::Accepted);
        });
        let handle = listener.start(dispatch);
        let request = HandoffRequest {
            paths: vec![PathBuf::from("/tmp/a.rs")],
            wait: true,
            ..HandoffRequest::default()
        };
        let socket_for_client = socket.clone();
        let client = std::thread::spawn(move || try_handoff(&socket_for_client, &request));
        let reply = accepted_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        // Give the worker a moment to write the acknowledgement, then release
        // the --wait request.
        std::thread::sleep(Duration::from_millis(50));
        reply.send(HandoffUpdate::Closed).unwrap();
        assert_eq!(
            client.join().unwrap().unwrap(),
            HandoffOutcome::Delivered
        );

        // A second non-wait request on the same live listener is accepted too.
        let request = HandoffRequest {
            paths: vec![PathBuf::from("/tmp/b.rs")],
            ..HandoffRequest::default()
        };
        let socket_for_client = socket.clone();
        let client = std::thread::spawn(move || try_handoff(&socket_for_client, &request));
        let _reply = accepted_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            client.join().unwrap().unwrap(),
            HandoffOutcome::Delivered
        );
        drop(handle);
        assert!(!socket.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn invalid_request_gets_error_response() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixStream;

        let dir = std::env::temp_dir().join(format!(
            "bucode-handoff-bad-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("instance.sock");
        let listener = bind_listener(&socket).unwrap().expect("bind listener");
        let dispatch: HandoffDispatch = Arc::new(|_request, _reply| {});
        let _handle = listener.start(dispatch);
        let mut stream = UnixStream::connect(&socket).unwrap();
        stream.write_all(b"not json\n").unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.contains("invalid handoff request"), "{line}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
