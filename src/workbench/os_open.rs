//! Detached OS file-manager openers for Reveal in File Explorer / Finder.
//!
//! This is bucode-specific glue around `std::process::Command`: paths are
//! passed as arguments (never through a shell) and children are reaped on a
//! short-lived helper thread so the UI thread never blocks.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

#[derive(Debug, PartialEq, Eq)]
struct Invocation {
    program: &'static str,
    args: Vec<OsString>,
}

/// Build the platform opener invocation. `$OS` is `std::env::consts::OS`
/// style ("linux", "macos", "windows"); exposed separately so tests can cover
/// every platform's argument layout on any host.
fn reveal_invocation_on(path: &Path, is_dir: bool, os: &str) -> Invocation {
    match os {
        "macos" => Invocation {
            program: "open",
            // `-R` selects the item in Finder without opening it.
            args: vec![OsString::from("-R"), path.as_os_str().to_os_string()],
        },
        "windows" => {
            if is_dir {
                Invocation {
                    program: "explorer.exe",
                    args: vec![path.as_os_str().to_os_string()],
                }
            } else {
                let mut select = OsString::from("/select,");
                select.push(path.as_os_str());
                Invocation {
                    program: "explorer.exe",
                    args: vec![select],
                }
            }
        }
        _ => {
            // Linux/BSD file managers are opened at the containing folder.
            let target = if is_dir {
                path.to_path_buf()
            } else {
                path.parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("."))
            };
            Invocation {
                program: "xdg-open",
                args: vec![target.into_os_string()],
            }
        }
    }
}

fn reveal_invocation(path: &Path) -> Invocation {
    reveal_invocation_on(path, path.is_dir(), std::env::consts::OS)
}

/// Reveal `path` in the platform file manager. The caller must ensure the
/// path is trustworthy (a local workspace or editor path).
pub(super) fn reveal_in_os(path: &Path) -> Result<(), String> {
    std::fs::symlink_metadata(path)
        .map_err(|e| format!("{} is not accessible: {e}", path.display()))?;
    let invocation = reveal_invocation(path);
    let mut command = Command::new(invocation.program);
    command
        .args(&invocation.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match command.spawn() {
        Ok(child) => {
            spawn_detached_reaper(child);
            Ok(())
        }
        Err(err) => Err(format!(
            "cannot launch {}: {err}",
            invocation.program
        )),
    }
}

/// Wait for a detached file-manager process on a helper thread so no zombie is
/// left behind. If spawning the thread fails, reap synchronously.
fn spawn_detached_reaper(child: std::process::Child) {
    let slot = Arc::new(Mutex::new(Some(child)));
    let waiter = slot.clone();
    let spawned = std::thread::Builder::new()
        .name("bucode-os-open-reaper".into())
        .spawn(move || {
            let child = waiter.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(mut child) = child {
                let _ = child.wait();
            }
        });
    if spawned.is_err() {
        let child = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut child) = child {
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(invocation: &Invocation) -> Vec<String> {
        invocation
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn linux_reveal_opens_containing_folder_for_files() {
        let path = Path::new("/workspace/src/main.rs");
        let inv = reveal_invocation_on(path, false, "linux");
        assert_eq!(inv.program, "xdg-open");
        assert_eq!(args(&inv), vec!["/workspace/src"]);
    }

    #[test]
    fn linux_reveal_opens_folders_directly() {
        let path = Path::new("/workspace/src");
        let inv = reveal_invocation_on(path, true, "linux");
        assert_eq!(inv.program, "xdg-open");
        assert_eq!(args(&inv), vec!["/workspace/src"]);
    }

    #[test]
    fn macos_reveal_selects_item_in_finder() {
        let path = Path::new("/workspace/src/main.rs");
        let inv = reveal_invocation_on(path, false, "macos");
        assert_eq!(inv.program, "open");
        assert_eq!(args(&inv), vec!["-R", "/workspace/src/main.rs"]);
    }

    #[test]
    fn windows_reveal_selects_file_or_opens_folder() {
        let file = Path::new("C:\\workspace\\src\\main.rs");
        let inv = reveal_invocation_on(file, false, "windows");
        assert_eq!(inv.program, "explorer.exe");
        assert_eq!(
            args(&inv),
            vec!["/select,C:\\workspace\\src\\main.rs"]
        );

        let dir = Path::new("C:\\workspace\\src");
        let inv = reveal_invocation_on(dir, true, "windows");
        assert_eq!(inv.program, "explorer.exe");
        assert_eq!(args(&inv), vec!["C:\\workspace\\src"]);
    }

    #[test]
    fn missing_path_is_rejected_before_spawning() {
        let path = std::env::temp_dir().join(format!(
            "bucode-reveal-missing-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let err = reveal_in_os(&path).unwrap_err();
        assert!(
            err.contains("not accessible"),
            "unexpected error: {err}"
        );
    }
}
