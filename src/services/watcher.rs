//! Recursive filesystem watcher with debouncing for the opened workspace.
//!
//! A dedicated thread owns `notify`'s recommended watcher, coalesces event
//! paths for a quiet period (250 ms) and invokes a UI-free callback. Access
//! events (open/close/read) are ignored so reading files does not cause work.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::Duration;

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
    pub fn start(root: &Path, callback: WatchCallback) -> Result<FileWatcher, String> {
        if !root.is_dir() {
            return Err(format!("not a directory: {}", root.display()));
        }
        let root = root.to_path_buf();
        let (ready_tx, ready_rx) = channel::<Result<(), String>>();
        let (stop_tx, stop_rx) = channel::<()>();
        let _ = thread::Builder::new()
            .name("bucode-watcher".into())
            .spawn(move || {
                let (ev_tx, ev_rx) = channel::<notify::Result<Event>>();
                let mut watcher = match notify::recommended_watcher(move |res| {
                    let _ = ev_tx.send(res);
                }) {
                    Ok(w) => w,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.to_string()));
                        return;
                    }
                };
                if let Err(e) = watcher.watch(&root, RecursiveMode::Recursive) {
                    let _ = ready_tx.send(Err(e.to_string()));
                    return;
                }
                let _ = ready_tx.send(Ok(()));
                let mut pending: std::collections::BTreeMap<PathBuf, WatchEventKind> =
                    std::collections::BTreeMap::new();
                loop {
                    match stop_rx.try_recv() {
                        Ok(()) | Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                        Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    }
                    match ev_rx.recv_timeout(DEBOUNCE) {
                        Ok(Ok(event)) => {
                            if matches!(event.kind, EventKind::Access(_)) {
                                continue;
                            }
                            for path in &event.paths {
                                let Some(kind) = classify_event(&event, path) else {
                                    continue;
                                };
                                pending
                                    .entry(path.clone())
                                    .and_modify(|existing| {
                                        *existing = merge_kind(*existing, kind);
                                    })
                                    .or_insert(kind);
                            }
                        }
                        Ok(Err(_)) => {}
                        Err(RecvTimeoutError::Timeout) => {
                            if !pending.is_empty() {
                                let events: Vec<WatchEvent> = std::mem::take(&mut pending)
                                    .into_iter()
                                    .map(|(path, kind)| WatchEvent { path, kind })
                                    .collect();
                                callback(events);
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                drop(watcher);
            });
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(FileWatcher {
                stop: Some(stop_tx),
            }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("watcher did not start".into()),
        }
    }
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
}
