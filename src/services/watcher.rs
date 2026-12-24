//! Recursive filesystem watcher with debouncing for the opened workspace.
//!
//! A dedicated thread owns `notify`'s recommended watcher, coalesces event
//! paths for a quiet period (250 ms) and invokes a UI-free callback. Access
//! events (open/close/read) are ignored so reading files does not cause work.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::Duration;

use notify::{Event, EventKind, RecursiveMode, Watcher};

pub type WatchCallback = Arc<dyn Fn(Vec<PathBuf>) + Send + Sync>;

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
                let mut pending: BTreeSet<PathBuf> = BTreeSet::new();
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
                            for path in event.paths {
                                pending.insert(path);
                            }
                        }
                        Ok(Err(_)) => {}
                        Err(RecvTimeoutError::Timeout) => {
                            if !pending.is_empty() {
                                let paths: Vec<PathBuf> =
                                    std::mem::take(&mut pending).into_iter().collect();
                                callback(paths);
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
        let (tx, rx) = channel::<Vec<PathBuf>>();
        let tx = Mutex::new(tx);
        let cb: WatchCallback = Arc::new(move |paths| {
            let _ = tx.lock().unwrap().send(paths);
        });
        let watcher = FileWatcher::start(&dir, cb).unwrap();
        let file = dir.join("new.txt");
        std::fs::write(&file, "one").unwrap();
        std::fs::write(&file, "two").unwrap();
        let mut seen = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !seen {
            if let Ok(paths) = rx.recv_timeout(Duration::from_millis(200)) {
                if paths.iter().any(|p| p.file_name() == Some("new.txt".as_ref())) {
                    seen = true;
                }
            }
        }
        assert!(seen, "watcher did not report new.txt");
        drop(watcher);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
