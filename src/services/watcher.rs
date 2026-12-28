//! Recursive filesystem watcher with debouncing for the opened workspace.
//!
//! A dedicated thread owns `notify`'s recommended watcher, coalesces event
//! paths for a quiet period (250 ms) and invokes a UI-free callback. Access
//! events (open/close/read) are ignored so reading files does not cause work.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use notify::event::ModifyKind;
use notify::{Event, EventKind, RecursiveMode, Watcher};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchEventKind {
    Created,
    Changed,
    Deleted,
}

impl WatchEventKind {
    /// Wire name used by the extension host (`create` / `change` / `delete`).
    pub fn as_str(self) -> &'static str {
        match self {
            WatchEventKind::Created => "create",
            WatchEventKind::Changed => "change",
            WatchEventKind::Deleted => "delete",
        }
    }
}

#[derive(Clone, Debug)]
pub struct WatchEvent {
    pub path: PathBuf,
    pub kind: WatchEventKind,
}

pub type WatchCallback = Arc<dyn Fn(Vec<WatchEvent>) + Send + Sync>;

fn merge_kind(existing: WatchEventKind, incoming: WatchEventKind) -> WatchEventKind {
    use WatchEventKind::*;
    match (existing, incoming) {
        (Deleted, Created) | (Created, Deleted) => incoming,
        (Created, _) | (_, Created) => Created,
        (Deleted, _) | (_, Deleted) => Deleted,
        (Changed, Changed) => Changed,
    }
}

fn classify_event(event: &Event, path: &Path) -> Option<WatchEventKind> {
    match event.kind {
        EventKind::Access(_) => None,
        EventKind::Create(_) => Some(WatchEventKind::Created),
        EventKind::Remove(_) => Some(WatchEventKind::Deleted),
        EventKind::Modify(ModifyKind::Name(_)) => {
            if path.exists() {
                Some(WatchEventKind::Created)
            } else {
                Some(WatchEventKind::Deleted)
            }
        }
        EventKind::Modify(_) => Some(WatchEventKind::Changed),
        EventKind::Any | EventKind::Other => Some(WatchEventKind::Changed),
    }
}

const DEBOUNCE: Duration = Duration::from_millis(250);

pub struct FileWatcher {
    stop: Option<Sender<()>>,
}

impl std::fmt::Debug for FileWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileWatcher")
            .field("running", &self.stop.is_some())
            .finish()
    }
}

impl FileWatcher {
    /// Start a watcher without blocking the caller for directory validation or
    /// `notify` setup. The returned handle owns the stop channel immediately;
    /// `ready` is called from the watcher thread once setup succeeds or fails.
    /// Callers that need to marshal back to the UI should use that callback.
    pub fn start_async<F>(
        root: &Path,
        callback: WatchCallback,
        ready: F,
    ) -> Result<FileWatcher, String>
    where
        F: FnOnce(Result<(), String>) + Send + 'static,
    {
        let root = root.to_path_buf();
        let (stop_tx, stop_rx) = channel::<()>();
        thread::Builder::new()
            .name("bucode-watcher".into())
            .spawn(move || run_watcher(root, callback, ready, stop_rx))
            .map_err(|e| e.to_string())?;
        Ok(FileWatcher {
            stop: Some(stop_tx),
        })
    }

    /// Synchronous wrapper for tests and callers that need setup confirmed
    /// before continuing.
    pub fn start(root: &Path, callback: WatchCallback) -> Result<FileWatcher, String> {
        let (ready_tx, ready_rx) = channel::<Result<(), String>>();
        let watcher = Self::start_async(root, callback, move |result| {
            let _ = ready_tx.send(result);
        })?;
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(watcher),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("watcher did not start".into()),
        }
    }
}

fn run_watcher<F>(
    root: PathBuf,
    callback: WatchCallback,
    ready: F,
    stop_rx: std::sync::mpsc::Receiver<()>,
) where
    F: FnOnce(Result<(), String>),
{
    if !root.is_dir() {
        ready(Err(format!("not a directory: {}", root.display())));
        return;
    }
    let (ev_tx, ev_rx) = channel::<notify::Result<Event>>();
    let mut watcher = match notify::recommended_watcher(move |res| {
        let _ = ev_tx.send(res);
    }) {
        Ok(w) => w,
        Err(e) => {
            ready(Err(e.to_string()));
            return;
        }
    };
    if let Err(e) = watcher.watch(&root, RecursiveMode::Recursive) {
        ready(Err(e.to_string()));
        return;
    }
    ready(Ok(()));
    const MAX_PENDING: usize = 4096;
    let mut pending: std::collections::BTreeMap<PathBuf, WatchEventKind> =
        std::collections::BTreeMap::new();
    let mut deadline: Option<Instant> = None;
    let flush = |pending: &mut std::collections::BTreeMap<PathBuf, WatchEventKind>| {
        if !pending.is_empty() {
            let events: Vec<WatchEvent> = std::mem::take(pending)
                .into_iter()
                .map(|(path, kind)| WatchEvent { path, kind })
                .collect();
            callback(events);
        }
    };
    loop {
        match stop_rx.try_recv() {
            Ok(()) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                flush(&mut pending);
                break;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
        let wait = match deadline {
            Some(d) => d.saturating_duration_since(Instant::now()),
            None => DEBOUNCE,
        };
        if deadline.is_some() && wait.is_zero() {
            flush(&mut pending);
            deadline = None;
            continue;
        }
        match ev_rx.recv_timeout(wait) {
            Ok(Ok(event)) => {
                if matches!(event.kind, EventKind::Access(_)) {
                    continue;
                }
                for path in &event.paths {
                    let Some(kind) = classify_event(&event, path) else {
                        continue;
                    };
                    if !pending.contains_key(path) && pending.len() >= MAX_PENDING {
                        flush(&mut pending);
                        deadline = None;
                    }
                    pending
                        .entry(path.clone())
                        .and_modify(|existing| {
                            *existing = merge_kind(*existing, kind);
                        })
                        .or_insert(kind);
                    if deadline.is_none() {
                        deadline = Some(Instant::now() + DEBOUNCE);
                    }
                }
            }
            Ok(Err(_)) => {}
            Err(RecvTimeoutError::Timeout) => {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    flush(&mut pending);
                    deadline = None;
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                flush(&mut pending);
                break;
            }
        }
    }
    drop(watcher);
}

impl Drop for FileWatcher {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Instant;

    #[test]
    fn debounces_created_and_modified_files() {
        let dir = std::env::temp_dir().join(format!("bucode-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, rx) = channel::<Vec<WatchEvent>>();
        let tx = Mutex::new(tx);
        let cb: WatchCallback = Arc::new(move |events| {
            let _ = tx.lock().unwrap().send(events);
        });
        let watcher = FileWatcher::start(&dir, cb).unwrap();
        let file = dir.join("new.txt");
        std::fs::write(&file, "one").unwrap();
        std::fs::write(&file, "two").unwrap();
        let mut seen = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !seen {
            if let Ok(events) = rx.recv_timeout(Duration::from_millis(200)) {
                if events
                    .iter()
                    .any(|e| e.path.file_name() == Some("new.txt".as_ref()))
                {
                    seen = true;
                }
            }
        }
        assert!(seen, "watcher did not report new.txt");
        drop(watcher);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_kind_prefers_net_effect() {
        use WatchEventKind::*;
        assert_eq!(merge_kind(Created, Changed), Created);
        assert_eq!(merge_kind(Changed, Deleted), Deleted);
        assert_eq!(merge_kind(Deleted, Created), Created);
        assert_eq!(merge_kind(Created, Deleted), Deleted);
    }
}
