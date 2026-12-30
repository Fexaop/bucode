//! Background services used by the workbench: debounced disk writes (session,
//! settings), file watching, language servers, terminal PTYs and the
//! extension host. Everything here is UI-free and communicates back through
//! callbacks or `blenderui`'s `UiSender`.

pub mod dap;
pub mod exthost;
pub mod lsp;
pub mod marketplace;
pub mod persist;
pub mod pty;
pub mod single_instance;
pub mod vsix;

pub use persist::DebouncedWriter;
pub mod watcher;
pub use watcher::{FileWatcher, WatchCallback};
