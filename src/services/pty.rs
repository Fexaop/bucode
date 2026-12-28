//! Pseudo-terminal sessions for the integrated terminal (via `portable-pty`).
//!
//! A session owns the PTY master, a writer, the child killer and two worker
//! threads: one copies PTY output to the event callback, one waits for the
//! child and reports its exit code. Input is written directly to the PTY.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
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
fn split_command_line(input: &str) -> Vec<String> {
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

struct Inner {
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Mutex<Box<dyn Write + Send>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    pid: Option<u32>,
    alive: Arc<AtomicBool>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if self.alive.swap(false, Ordering::SeqCst) {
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
        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("spawn {}: {e}", spec.command[0]))?;
        drop(pair.slave);
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("pty reader: {e}"))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| format!("pty writer: {e}"))?;
        let killer = child.clone_killer();
        let pid = child.process_id();
        let inner = Arc::new(Inner {
            master: Mutex::new(pair.master),
            writer: Mutex::new(writer),
            killer: Mutex::new(killer),
            pid,
            alive: Arc::new(AtomicBool::new(true)),
        });

        // Reader thread: PTY output -> callback.
        let (drain_tx, drain_rx) = std::sync::mpsc::channel::<()>();
        {
            let callback = callback.clone();
            let _ = thread::Builder::new()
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
        }
        // Waiter thread: wait for the child, let the reader drain any final
        // output (so Exited never overtakes the last Output event), then report.
        {
            let callback = callback.clone();
            let alive = inner.alive.clone();
            let _ = thread::Builder::new()
                .name("bucode-pty-wait".into())
                .spawn(move || {
                    let status = child.wait();
                    alive.store(false, Ordering::SeqCst);
                    let _ = drain_rx.recv_timeout(std::time::Duration::from_millis(1000));
                    let code = status.ok().map(|s| s.exit_code() as i32);
                    callback(TerminalEvent::Exited(code));
                });
        }
        Ok(TerminalSession { inner })
    }

    pub fn write(&self, bytes: &[u8]) {
        if let Ok(mut writer) = self.inner.writer.lock() {
            let _ = writer.write_all(bytes);
            let _ = writer.flush();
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
        self.inner.alive.store(false, Ordering::SeqCst);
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
}
