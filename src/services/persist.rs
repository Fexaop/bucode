//! Debounced background writer: the UI thread schedules `(path, contents)`
//! snapshots; one worker thread coalesces bursts and writes the latest one
//! atomically after a quiet period.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

pub const DEBOUNCE: Duration = Duration::from_millis(350);

pub struct DebouncedWriter {
    inner: Arc<Inner>,
}

struct Inner {
    state: Mutex<WriterState>,
    cv: Condvar,
    /// Serializes disk writes between the worker and `flush_pending` so a
    /// stale worker snapshot can never overwrite a newer synchronous flush.
    write_lock: Mutex<()>,
}

struct WriterState {
    pending: Option<(PathBuf, String)>,
    handles: usize,
    shutdown: bool,
    worker: Option<thread::JoinHandle<()>>,
}

impl Default for DebouncedWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for DebouncedWriter {
    fn clone(&self) -> Self {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.handles = state.handles.saturating_add(1);
        drop(state);
        DebouncedWriter {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl DebouncedWriter {
    /// Create a writer without starting its worker thread. The thread is
    /// spawned on the first [`schedule`](Self::schedule), so merely constructing
    /// a workbench (or opening the session saver) costs no thread at startup.
    pub fn new() -> Self {
        let inner = Arc::new(Inner {
            state: Mutex::new(WriterState {
                pending: None,
                handles: 1,
                shutdown: false,
                worker: None,
            }),
            cv: Condvar::new(),
            write_lock: Mutex::new(()),
        });
        DebouncedWriter { inner }
    }

    /// Queue a write. Overwrites any pending snapshot for the worker.
    pub fn schedule(&self, path: PathBuf, contents: String) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.shutdown {
            // The writer is shutting down (e.g. last owner dropping); write sync.
            drop(state);
            if let Err(e) = write_atomic(&path, &contents) {
                eprintln!("bucode: failed to write {}: {e}", path.display());
            }
            return;
        }
        state.pending = Some((path, contents));
        if state.worker.is_none() {
            let weak = Arc::downgrade(&self.inner);
            state.worker = thread::Builder::new()
                .name("bucode-writer".into())
                .spawn(move || writer_loop(weak))
                .ok();
        }
        self.inner.cv.notify_one();
    }

    /// Write any queued snapshot synchronously and wait for it to complete.
    /// Waits for an in-flight worker write first, and its snapshot takes
    /// precedence over any older worker snapshot still in its debounce window.
    pub fn flush_pending(&self) {
        let _write = self
            .inner
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let pending = {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.pending.take()
        };
        if let Some((path, contents)) = pending {
            if let Err(e) = write_atomic(&path, &contents) {
                eprintln!("bucode: failed to write {}: {e}", path.display());
            }
        }
    }

    /// Write synchronously now (tests, shutdown).
    pub fn flush(&self, path: &Path, contents: &str) -> std::io::Result<()> {
        write_atomic(path, contents)
    }
}

impl Drop for DebouncedWriter {
    fn drop(&mut self) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.handles > 1 {
            state.handles -= 1;
            return;
        }
        state.handles = 0;
        state.shutdown = true;
        let worker = state.worker.take();
        self.inner.cv.notify_all();
        drop(state);
        if let Some(handle) = worker {
            let _ = handle.join();
        }
        // If a worker failed to start or panicked with a queued write, flush it.
        let pending = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pending
            .take();
        if let Some((path, contents)) = pending {
            if let Err(e) = write_atomic(&path, &contents) {
                eprintln!("bucode: failed to write {}: {e}", path.display());
            }
        }
    }
}

fn writer_loop(weak: std::sync::Weak<Inner>) {
    let Some(inner) = weak.upgrade() else {
        return;
    };
    let mut guard = match inner.state.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    loop {
        while guard.pending.is_none() && !guard.shutdown {
            guard = match inner.cv.wait(guard) {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
        if guard.pending.is_none() && guard.shutdown {
            return;
        }
        // Keep the pending snapshot in shared state during the debounce so a
        // concurrent `flush_pending` can claim it and supersede this wait.
        let deadline = std::time::Instant::now() + DEBOUNCE;
        loop {
            if guard.shutdown {
                break;
            }
            let now = std::time::Instant::now();
            let Some(remaining) = deadline.checked_duration_since(now) else {
                break;
            };
            let (g, timeout) = match inner.cv.wait_timeout(guard, remaining) {
                Ok(pair) => pair,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard = g;
            if timeout.timed_out() || guard.shutdown {
                break;
            }
        }
        drop(guard);

        let write_guard = inner
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (pending, shutting_down) = {
            let mut state = inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (state.pending.take(), state.shutdown)
        };
        if let Some((path, contents)) = pending {
            if let Err(e) = write_atomic(&path, &contents) {
                eprintln!("bucode: failed to write {}: {e}", path.display());
            }
        }
        drop(write_guard);

        guard = match inner.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if shutting_down {
            return;
        }
    }
}

pub fn write_atomic(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "bucode".to_string());
    let pid = std::process::id();
    let mut last_err = None;
    for _ in 0..128 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_file_name(format!(".{name}.tmp-{pid}-{seq}"));
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(e);
                continue;
            }
            Err(e) => return Err(e),
        };
        let result = file
            .write_all(contents.as_bytes())
            .and_then(|_| file.flush())
            .and_then(|_| std::fs::rename(&tmp, path));
        match result {
            Ok(()) => return Ok(()),
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("could not create unique temp file")))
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

    #[test]
    fn debounced_writer_spawns_worker_lazily() {
        let writer = DebouncedWriter::new();
        assert!(writer
            .inner
            .state
            .lock()
            .unwrap()
            .worker
            .is_none());
        let dir = std::env::temp_dir().join(format!(
            "bucode-persist-lazy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("state.json");
        writer.schedule(path.clone(), "lazy".into());
        assert!(writer
            .inner
            .state
            .lock()
            .unwrap()
            .worker
            .is_some());
        drop(writer);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "lazy");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn debounced_writer_flushes_pending_on_drop() {
        let dir = std::env::temp_dir().join(format!(
            "bucode-persist-drop-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("state.json");
        let writer = DebouncedWriter::new();
        writer.schedule(path.clone(), "queued".into());
        drop(writer);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "queued");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flush_pending_is_not_overwritten_by_stale_worker_snapshot() {
        let dir = std::env::temp_dir().join(format!(
            "bucode-persist-flush-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("state.json");
        let writer = DebouncedWriter::new();
        writer.schedule(path.clone(), "first".into());
        // Let the worker enter its debounce window with the first snapshot.
        thread::sleep(Duration::from_millis(100));
        writer.schedule(path.clone(), "second".into());
        writer.flush_pending();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
        // Wait past the original debounce deadline; the worker must not write
        // the stale first snapshot over the flushed latest one.
        thread::sleep(DEBOUNCE + Duration::from_millis(150));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
        drop(writer);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_uses_unique_temp_files() {
        let dir = std::env::temp_dir().join(format!(
            "bucode-persist-tmp-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        let mut handles = Vec::new();
        for i in 0..8 {
            let path = path.clone();
            handles.push(std::thread::spawn(move || {
                for j in 0..10 {
                    write_atomic(&path, &format!("{i}-{j}")).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains('-'));
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left behind: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
