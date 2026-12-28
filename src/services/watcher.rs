//! Recursive filesystem watcher with debouncing for the opened workspace.
//!
//! A dedicated thread owns `notify`'s recommended watcher, coalesces event
//! paths for a quiet period (250 ms) and invokes a UI-free callback. Access
//! events (open/close/read) are ignored so reading files does not cause work.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, channel, sync_channel};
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
            // symlink_metadata detects dangling symlinks that Path::exists
            // reports as missing; the directory entry itself is what renamed.
            if std::fs::symlink_metadata(path).is_ok() {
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
const MAX_PENDING: usize = 4096;
const EVENT_QUEUE: usize = 4096;

enum WatcherMsg {
    Event(notify::Result<Event>),
    Stop,
}

struct WatcherControl {
    stopped: Arc<AtomicBool>,
    wake: SyncSender<WatcherMsg>,
    thread: Option<thread::JoinHandle<()>>,
}

pub struct FileWatcher {
    control: Option<WatcherControl>,
}

impl std::fmt::Debug for FileWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileWatcher")
            .field("running", &self.control.is_some())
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
        // Bounded queue backpressures notify's callback during event storms;
        // the stop flag makes `Drop` non-blocking even if the queue is full.
        let (wake_tx, event_rx) = sync_channel::<WatcherMsg>(EVENT_QUEUE);
        let notify_tx = wake_tx.clone();
        let stopped = Arc::new(AtomicBool::new(false));
        let thread_stopped = Arc::clone(&stopped);
        let thread = thread::Builder::new()
            .name("bucode-watcher".into())
            .spawn(move || {
                run_watcher(root, callback, ready, event_rx, notify_tx, thread_stopped)
            })
            .map_err(|e| e.to_string())?;
        Ok(FileWatcher {
            control: Some(WatcherControl {
                stopped,
                wake: wake_tx,
                thread: Some(thread),
            }),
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
    event_rx: Receiver<WatcherMsg>,
    notify_tx: SyncSender<WatcherMsg>,
    stopped: Arc<AtomicBool>,
) where
    F: FnOnce(Result<(), String>),
{
    if !root.is_dir() {
        ready(Err(format!("not a directory: {}", root.display())));
        return;
    }
    let mut watcher = match notify::recommended_watcher(move |res| {
        let _ = notify_tx.send(WatcherMsg::Event(res));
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
    let mut pending: BTreeMap<PathBuf, WatchEventKind> = BTreeMap::new();
    let mut deadline: Option<Instant> = None;
    let flush = |pending: &mut BTreeMap<PathBuf, WatchEventKind>| {
        if !pending.is_empty() {
            let events: Vec<WatchEvent> = std::mem::take(pending)
                .into_iter()
                .map(|(path, kind)| WatchEvent { path, kind })
                .collect();
            callback(events);
        }
    };
    loop {
        if stopped.load(Ordering::Acquire) {
            break;
        }
        let wait = match deadline {
            Some(d) => {
                let now = Instant::now();
                if now >= d {
                    flush(&mut pending);
                    deadline = None;
                    continue;
                }
                Some(d.saturating_duration_since(now))
            }
            // Idle watchers block on the channel instead of polling.
            None => None,
        };
        let msg = match wait {
            Some(wait) => match event_rx.recv_timeout(wait) {
                Ok(msg) => msg,
                Err(RecvTimeoutError::Timeout) => {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        flush(&mut pending);
                        deadline = None;
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            },
            None => match event_rx.recv() {
                Ok(msg) => msg,
                Err(_) => break,
            },
        };
        match msg {
            // Drop stops the watcher; pending events belong to the discarded
            // watcher generation and must not invoke the callback afterwards.
            WatcherMsg::Stop => break,
            WatcherMsg::Event(Ok(event)) => {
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
            WatcherMsg::Event(Err(_)) => {}
        }
    }
    drop(watcher);
}

impl Drop for FileWatcher {
    fn drop(&mut self) {
        if let Some(mut control) = self.control.take() {
            control.stopped.store(true, Ordering::Release);
            // If the queue is full the flag above is observed on the next
            // loop iteration; otherwise this wakes an idle watcher promptly.
            let _ = control.wake.try_send(WatcherMsg::Stop);
            // Join so the watcher, its inotify handle, and its callback Arc do
            // not outlive the owner. The stop flag and wake message make the
            // thread exit without waiting for the debounce deadline.
            if let Some(thread) = control.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn temp_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "bucode-watch-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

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

    #[test]
    fn dropping_watcher_does_not_flush_pending_events_to_callback() {
        let dir = temp_dir("drop");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, rx) = channel::<Vec<WatchEvent>>();
        let tx = Mutex::new(tx);
        let cb: WatchCallback = Arc::new(move |events| {
            let _ = tx.lock().unwrap().send(events);
        });
        let watcher = FileWatcher::start(&dir, cb).unwrap();
        std::fs::write(dir.join("pending.txt"), "one").unwrap();
        // Give notify time to deliver the event while it is still debounced.
        thread::sleep(Duration::from_millis(100));
        drop(watcher);
        thread::sleep(DEBOUNCE + Duration::from_millis(150));
        assert!(
            rx.try_recv().is_err(),
            "callback ran after FileWatcher was dropped"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_async_reports_setup_result_from_thread() {
        let missing = temp_dir("missing");
        let (ready_tx, ready_rx) = channel::<Result<(), String>>();
        let watcher = FileWatcher::start_async(&missing, Arc::new(|_| {}), move |result| {
            let _ = ready_tx.send(result);
        })
        .unwrap();
        let result = ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(result.is_err());
        drop(watcher);

        let dir = temp_dir("async");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (ready_tx, ready_rx) = channel::<Result<(), String>>();
        let watcher = FileWatcher::start_async(&dir, Arc::new(|_| {}), move |result| {
            let _ = ready_tx.send(result);
        })
        .unwrap();
        let result = ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(result.is_ok(), "async watcher setup failed: {result:?}");
        drop(watcher);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn rename_classifies_dangling_symlink_as_created() {
        let dir = temp_dir("symlink");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let link = dir.join("dangling");
        std::os::unix::fs::symlink(dir.join("missing-target"), &link).unwrap();
        let event = Event::new(EventKind::Modify(ModifyKind::Name(
            notify::event::RenameMode::To,
        )))
        .add_path(link.clone());
        assert_eq!(classify_event(&event, &link), Some(WatchEventKind::Created));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
