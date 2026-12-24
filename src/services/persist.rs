//! Debounced background writer: the UI thread schedules `(path, contents)`
//! snapshots; one worker thread coalesces bursts and writes the latest one
//! atomically after a quiet period.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

pub const DEBOUNCE: Duration = Duration::from_millis(350);

#[derive(Clone)]
pub struct DebouncedWriter {
    state: Arc<(Mutex<Option<(PathBuf, String)>>, Condvar)>,
}

impl Default for DebouncedWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl DebouncedWriter {
    pub fn new() -> Self {
        let state = Arc::new((Mutex::new(None), Condvar::new()));
        let worker = state.clone();
        let _ = thread::Builder::new()
            .name("bucode-writer".into())
            .spawn(move || writer_loop(worker));
        DebouncedWriter { state }
    }

    /// Queue a write. Overwrites any pending snapshot for the worker.
    pub fn schedule(&self, path: PathBuf, contents: String) {
        let (lock, cv) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            *guard = Some((path, contents));
            cv.notify_one();
        }
    }

    /// Write synchronously now (tests, shutdown).
    pub fn flush(&self, path: &Path, contents: &str) -> std::io::Result<()> {
        write_atomic(path, contents)
    }
}

fn writer_loop(state: Arc<(Mutex<Option<(PathBuf, String)>>, Condvar)>) {
    let (lock, cv) = &*state;
    let mut guard = match lock.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    loop {
        while guard.is_none() {
            guard = match cv.wait(guard) {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
        let (mut path, mut contents) = guard.take().unwrap();
        loop {
            let (g, timeout) = match cv.wait_timeout(guard, DEBOUNCE) {
                Ok(pair) => pair,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard = g;
            if let Some(next) = guard.take() {
                path = next.0;
                contents = next.1;
                continue;
            }
            if timeout.timed_out() {
                break;
            }
        }
        drop(guard);
        let _ = write_atomic(&path, &contents);
        guard = match lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
    }
}

pub fn write_atomic(path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "bucode".to_string());
    let tmp = path.with_file_name(format!(".{name}.tmp-{}", std::process::id()));
    match std::fs::write(&tmp, contents).and_then(|_| std::fs::rename(&tmp, path)) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_synchronously_and_creates_parents() {
        let dir = std::env::temp_dir().join(format!("bucode-persist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("a/b/c.json");
        write_atomic(&path, "{\"x\":1}").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"x\":1}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn debounced_writer_coalesces_to_latest() {
        let dir = std::env::temp_dir().join(format!("bucode-persist-d-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("state.json");
        let writer = DebouncedWriter::new();
        writer.schedule(path.clone(), "first".into());
        writer.schedule(path.clone(), "second".into());
        writer.schedule(path.clone(), "third".into());
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            if std::fs::read_to_string(&path).ok().as_deref() == Some("third") {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "writer did not flush");
            thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
