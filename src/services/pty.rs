//! Pseudo-terminal sessions for the integrated terminal (via `portable-pty`).
//!
//! A session owns the PTY master, a writer, the child killer and two worker
//! threads: one copies PTY output to the event callback, one waits for the
//! child and reports its exit code. Input is written directly to the PTY.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;

use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};

#[derive(Clone, Debug)]
pub enum TerminalEvent {
    Output(Vec<u8>),
    Exited(Option<i32>),
}

pub type TerminalCallback = Arc<dyn Fn(TerminalEvent) + Send + Sync>;

#[derive(Clone, Debug)]
pub struct TerminalSpec {
    pub command: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Variables to set in the child environment.
    pub env: Vec<(String, String)>,
    /// Inherited variables to remove from the child environment.
    pub env_remove: Vec<String>,
    pub rows: u16,
    pub cols: u16,
}

impl TerminalSpec {
    /// The user's shell (settings or `$SHELL`, falling back to `/bin/sh` on
    /// Unix and `cmd.exe` on Windows) in `cwd`.
    pub fn shell(shell: Option<&str>, cwd: Option<PathBuf>, rows: u16, cols: u16) -> TerminalSpec {
        let program = shell
            .map(str::to_string)
            .or_else(|| std::env::var("SHELL").ok().filter(|s| !s.trim().is_empty()))
            .unwrap_or_else(|| {
                if cfg!(windows) {
                    "cmd.exe".to_string()
                } else {
                    "/bin/sh".to_string()
                }
            });
        let mut command = split_command_line(&program);
        if command.is_empty() {
            command.push(if cfg!(windows) {
                "cmd.exe".to_string()
            } else {
                "/bin/sh".to_string()
            });
        }
        TerminalSpec {
            command,
            cwd,
            env: Vec::new(),
            env_remove: Vec::new(),
            rows,
            cols,
        }
    }
}

/// Split a shell setting such as `"/bin/bash -l"` into argv, honoring simple
/// single/double quotes and backslash escapes.
pub fn split_command_line(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut started = false;
    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            started = true;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escaped = true;
            started = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                current.push(ch);
            }
            started = true;
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                started = true;
            }
            c if c.is_whitespace() => {
                if started {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            c => {
                current.push(c);
                started = true;
            }
        }
    }
    if escaped {
        current.push('\\');
    }
    if started || !current.is_empty() {
        args.push(current);
    }
    args
}

#[cfg(unix)]
fn kill_process_group(pid: Option<u32>) {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const SIGKILL: i32 = 9;
    if let Some(pid) = pid {
        if pid > 0 && pid <= i32::MAX as u32 {
            // SAFETY: plain signal delivery; negative pid targets the child's
            // process group/session (portable-pty calls setsid before exec).
            unsafe {
                kill(-(pid as i32), SIGKILL);
            }
        }
    }
}

#[cfg(not(unix))]
fn kill_process_group(_pid: Option<u32>) {}

/// Kills and reaps the child if any setup/spawn step fails or is abandoned.
/// Carries the shared `alive` flag so a failed setup path marks the session
/// dead before reaping, preventing `Inner::drop` from signalling a recycled PID.
struct ChildGuard {
    child: Option<Box<dyn portable_pty::Child + Send + Sync>>,
    pid: Option<u32>,
    alive: Arc<AtomicBool>,
}

impl ChildGuard {
    fn new(child: Box<dyn portable_pty::Child + Send + Sync>, alive: Arc<AtomicBool>) -> Self {
        let pid = child.process_id();
        ChildGuard {
            child: Some(child),
            pid,
            alive,
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            self.alive.store(false, Ordering::SeqCst);
            kill_process_group(self.pid);
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Bound on queued PTY input writes. When a child stops draining the PTY,
/// input is dropped instead of blocking the UI thread.
const WRITE_QUEUE: usize = 256;

struct Inner {
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer_tx: SyncSender<Vec<u8>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    pid: Option<u32>,
    alive: Arc<AtomicBool>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if self.alive.swap(false, Ordering::SeqCst) {
            kill_process_group(self.pid);
            if let Ok(mut killer) = self.killer.lock() {
                let _ = killer.kill();
            }
        }
    }
}

/// Cheap handle to a running terminal process.
#[derive(Clone)]
pub struct TerminalSession {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for TerminalSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalSession")
            .field("pid", &self.inner.pid)
            .field("alive", &self.inner.alive.load(Ordering::SeqCst))
            .finish()
    }
}

impl TerminalSession {
    pub fn spawn(spec: &TerminalSpec, callback: TerminalCallback) -> Result<TerminalSession, String> {
        if spec.command.is_empty() {
            return Err("empty terminal command".into());
        }
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: spec.rows.max(1),
                cols: spec.cols.max(1),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("openpty: {e}"))?;
        let mut cmd = CommandBuilder::new(&spec.command[0]);
        if spec.command.len() > 1 {
            cmd.args(&spec.command[1..]);
        }
        if let Some(cwd) = &spec.cwd {
            if cwd.is_dir() {
                cmd.cwd(cwd);
            }
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        for key in &spec.env_remove {
            cmd.env_remove(key);
        }
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }
        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("spawn {}: {e}", spec.command[0]))?;
        drop(pair.slave);
        let alive = Arc::new(AtomicBool::new(true));
        let child = ChildGuard::new(child, alive.clone());
        let mut reader = match pair.master.try_clone_reader() {
            Ok(reader) => reader,
            Err(e) => {
                drop(child);
                return Err(format!("pty reader: {e}"));
            }
        };
        let writer = match pair.master.take_writer() {
            Ok(writer) => writer,
            Err(e) => {
                drop(child);
                return Err(format!("pty writer: {e}"));
            }
        };
        let killer = child
            .child
            .as_ref()
            .expect("child present")
            .clone_killer();
        let pid = child.pid;
        // Writer thread: PTY input from the UI -> child. Keeping writes off
        // the caller's thread prevents a child that stopped reading from
        // blocking the UI once the PTY buffer fills.
        let (writer_tx, writer_rx) = sync_channel::<Vec<u8>>(WRITE_QUEUE);
        let writer_spawned = thread::Builder::new()
            .name("bucode-pty-writer".into())
            .spawn(move || {
                let mut writer = writer;
                while let Ok(bytes) = writer_rx.recv() {
                    let _ = writer.write_all(&bytes);
                    let _ = writer.flush();
                }
            });
        if let Err(e) = writer_spawned {
            drop(child);
            return Err(format!("pty writer thread: {e}"));
        }
        let inner = Arc::new(Inner {
            master: Mutex::new(pair.master),
            writer_tx,
            killer: Mutex::new(killer),
            pid,
            alive,
        });

        // Reader thread: PTY output -> callback.
        let (drain_tx, drain_rx) = std::sync::mpsc::channel::<()>();
        {
            let callback = callback.clone();
            let spawned = thread::Builder::new()
                .name("bucode-pty-reader".into())
                .spawn(move || {
                    let mut buf = [0u8; 8192];
                    loop {
                        match reader.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => callback(TerminalEvent::Output(buf[..n].to_vec())),
                            Err(_) => break,
                        }
                    }
                    let _ = drain_tx.send(());
                });
            if let Err(e) = spawned {
                drop(child);
                return Err(format!("pty reader thread: {e}"));
            }
        }
        // Waiter thread: wait for the child, let the reader drain any final
        // output (so Exited never overtakes the last Output event), then report.
        {
            let callback = callback.clone();
            let spawned = thread::Builder::new()
                .name("bucode-pty-wait".into())
                .spawn(move || {
                    let mut guard = child;
                    let status = guard
                        .child
                        .as_mut()
                        .expect("child present")
                        .wait();
                    // No later Drop of `Inner` may signal a PID that has now
                    // been reaped and could be recycled.
                    guard.alive.store(false, Ordering::SeqCst);
                    guard.child = None;
                    let _ = drain_rx.recv_timeout(std::time::Duration::from_millis(1000));
                    let code = status.ok().map(|s| s.exit_code() as i32);
                    callback(TerminalEvent::Exited(code));
                });
            if let Err(e) = spawned {
                return Err(format!("pty waiter thread: {e}"));
            }
        }
        Ok(TerminalSession { inner })
    }

    pub fn write(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        // Never block the caller (normally the UI thread) on a stalled child.
        match self.inner.writer_tx.try_send(bytes.to_vec()) {
            Ok(()) | Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {}
        }
    }

    pub fn resize(&self, rows: u16, cols: u16) {
        if let Ok(master) = self.inner.master.lock() {
            let _ = master.resize(PtySize {
                rows: rows.max(1),
                cols: cols.max(1),
                pixel_width: 0,
                pixel_height: 0,
            });
        }
    }

    pub fn kill(&self) {
        if !self.inner.alive.swap(false, Ordering::SeqCst) {
            return;
        }
        kill_process_group(self.inner.pid);
        if let Ok(mut killer) = self.inner.killer.lock() {
            let _ = killer.kill();
        }
    }

    pub fn is_alive(&self) -> bool {
        self.inner.alive.load(Ordering::SeqCst)
    }

    pub fn pid(&self) -> Option<u32> {
        self.inner.pid
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[test]
    fn shell_spec_splits_arguments_and_quotes() {
        let spec = TerminalSpec::shell(Some("/bin/sh -l -c 'echo hi'"), None, 10, 40);
        assert_eq!(spec.command, vec!["/bin/sh", "-l", "-c", "echo hi"]);
        let spec = TerminalSpec::shell(Some("  "), None, 10, 40);
        assert_eq!(spec.command.len(), 1);
    }

    #[test]
    fn runs_command_and_streams_output() {
        let (tx, rx) = mpsc::channel();
        let cb: TerminalCallback = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let spec = TerminalSpec {
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf 'hello '; printf '\\033[31mRED\\033[0m\\n'".into(),
            ],
            cwd: None,
            env: Vec::new(),
            env_remove: Vec::new(),
            rows: 10,
            cols: 40,
        };
        let session = TerminalSession::spawn(&spec, cb).unwrap();
        assert!(session.pid().is_some());
        let mut output = Vec::new();
        let mut exited = None;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && exited.is_none() {
            if let Ok(event) = rx.recv_timeout(Duration::from_millis(100)) {
                match event {
                    TerminalEvent::Output(bytes) => output.extend_from_slice(&bytes),
                    TerminalEvent::Exited(code) => exited = Some(code),
                }
            }
        }
        assert_eq!(exited, Some(Some(0)));
        assert!(output.starts_with(b"hello "), "{output:?}");
        assert!(output.windows(4).any(|w| w == b"\x1b[31"), "{output:?}");
        // Feed the model and check the screen shows the text.
        let mut model = crate::model::terminal::TerminalModel::new(10, 40);
        model.feed(&output);
        assert!(model.screen_text().contains("hello RED"), "{}", model.screen_text());
    }

    #[test]
    fn writes_input_to_child() {
        let (tx, rx) = mpsc::channel();
        let cb: TerminalCallback = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let spec = TerminalSpec {
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "echo READY; IFS= read -r line; echo GOT:$line".into(),
            ],
            cwd: None,
            env: Vec::new(),
            env_remove: Vec::new(),
            rows: 10,
            cols: 40,
        };
        let session = TerminalSession::spawn(&spec, cb).unwrap();
        let mut output = Vec::new();
        let mut sent = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(TerminalEvent::Output(bytes)) => {
                    output.extend_from_slice(&bytes);
                    if !sent && String::from_utf8_lossy(&output).contains("READY") {
                        session.write(b"abc\n");
                        sent = true;
                    }
                    if String::from_utf8_lossy(&output).contains("GOT:abc") {
                        break;
                    }
                }
                Ok(TerminalEvent::Exited(_)) => break,
                Err(_) => {}
            }
        }
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("READY"), "{text:?}");
        assert!(text.contains("GOT:abc"), "{text:?}");
        session.kill();
    }

    #[test]
    fn write_does_not_block_when_child_stops_reading() {
        let cb: TerminalCallback = Arc::new(|_| {});
        let spec = TerminalSpec {
            command: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
            cwd: None,
            env: Vec::new(),
            env_remove: Vec::new(),
            rows: 10,
            cols: 40,
        };
        let session = TerminalSession::spawn(&spec, cb).unwrap();
        let start = Instant::now();
        session.write(&vec![b'a'; 128 * 1024]);
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "PTY write blocked caller for {:?}",
            start.elapsed()
        );
        session.kill();
    }

    #[test]
    fn spawn_failure_returns_error() {
        let cb: TerminalCallback = Arc::new(|_| {});
        let spec = TerminalSpec {
            command: vec!["/nonexistent/bucode-missing-command".into()],
            cwd: None,
            env: Vec::new(),
            env_remove: Vec::new(),
            rows: 10,
            cols: 40,
        };
        assert!(TerminalSession::spawn(&spec, cb).is_err());
    }

    #[cfg(unix)]
    fn pid_exists(pid: u32) -> bool {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        pid > 0 && pid <= i32::MAX as u32 && unsafe { kill(pid as i32, 0) } == 0
    }

    #[cfg(target_os = "linux")]
    fn process_running(pid: u32) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let Some((_, rest)) = stat.rsplit_once(')') else {
            return false;
        };
        !matches!(rest.trim_start().chars().next(), Some('Z') | Some('X') | None)
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    fn process_running(pid: u32) -> bool {
        pid_exists(pid)
    }

    #[cfg(unix)]
    #[test]
    fn kill_terminates_process_group_and_reports_exit() {
        let (tx, rx) = mpsc::channel();
        let cb: TerminalCallback = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let spec = TerminalSpec {
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "trap '' HUP TERM; sleep 30 & echo BG:$!; wait".into(),
            ],
            cwd: None,
            env: Vec::new(),
            env_remove: Vec::new(),
            rows: 10,
            cols: 40,
        };
        let session = TerminalSession::spawn(&spec, cb).unwrap();
        let mut output = Vec::new();
        let mut child_pid = None;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && child_pid.is_none() {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(TerminalEvent::Output(bytes)) => {
                    output.extend_from_slice(&bytes);
                    let text = String::from_utf8_lossy(&output);
                    if let Some((_, rest)) = text.split_once("BG:") {
                        let digits: String =
                            rest.chars().take_while(char::is_ascii_digit).collect();
                        if !digits.is_empty() {
                            child_pid = digits.parse().ok();
                        }
                    }
                }
                Ok(TerminalEvent::Exited(_)) => break,
                Err(_) => {}
            }
        }
        let child_pid = child_pid.expect("background child pid in output");
        assert!(process_running(child_pid), "background child should be running");

        session.kill();
        assert!(!session.is_alive());

        let mut exited = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !exited {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(TerminalEvent::Exited(_)) => exited = true,
                Ok(TerminalEvent::Output(_)) => {}
                Err(_) => {}
            }
        }
        assert!(exited, "kill did not produce Exited promptly");

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && process_running(child_pid) {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !process_running(child_pid),
            "process-group descendant {child_pid} survived terminal kill"
        );
    }

    #[cfg(unix)]
    #[test]
    fn drop_kills_and_reaps_child() {
        let (tx, rx) = mpsc::channel();
        let cb: TerminalCallback = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let spec = TerminalSpec {
            command: vec!["/bin/sleep".into(), "30".into()],
            cwd: None,
            env: Vec::new(),
            env_remove: Vec::new(),
            rows: 10,
            cols: 40,
        };
        let session = TerminalSession::spawn(&spec, cb).unwrap();
        let pid = session.pid().expect("child pid");
        assert!(process_running(pid), "child should be running");

        drop(session);

        let mut exited = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !exited {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(TerminalEvent::Exited(_)) => exited = true,
                Ok(TerminalEvent::Output(_)) => {}
                Err(_) => {}
            }
        }
        assert!(exited, "dropping the session did not reap the child promptly");

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && pid_exists(pid) {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!pid_exists(pid), "child {pid} was not reaped after session drop");
    }
}
