//! bucode's models: plain data with no UI dependency.

use std::io::Read;
use std::path::Path;

/// Maximum size of small workspace-controlled text files (launch/tasks/
/// keymap/extension state/`.git` metadata).
pub const MAX_WORKSPACE_TEXT_BYTES: u64 = 4 * 1024 * 1024;

/// Read a UTF-8 text file with a regular-file check and a hard byte cap.
///
/// Workspace-controlled files can be symlinks to FIFOs, devices, or huge
/// files. Check the followed metadata before opening (so a FIFO does not
/// block the caller), re-check the opened handle, and cap the read. Symlinks
/// to regular files are followed because dotfiles are commonly symlinked.
pub fn read_text_file_limited(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    let meta = std::fs::metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    if meta.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file exceeds {max_bytes} bytes"),
        ));
    }
    let file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    if meta.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file exceeds {max_bytes} bytes"),
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len().min(64 * 1024) as usize);
    file.take(max_bytes + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file exceeds {max_bytes} bytes"),
        ));
    }
    String::from_utf8(bytes).map_err(|err| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file is not valid UTF-8: {err}"),
        )
    })
}

pub mod blame;
pub mod commands;
pub mod debug;
pub mod diff;
pub mod document;
pub mod extension_state;
pub mod fuzzy;
pub mod git;
pub mod keymap;
pub mod launch;
pub mod quick_diff;
pub mod rope;
pub mod session;
pub mod settings;
pub mod snippet;
pub mod syntax;
pub mod task;
pub mod terminal;
pub mod textmate;
pub mod theme;
pub mod uri;
pub mod viewmap;
pub mod workspace;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_text_read_rejects_directories_and_oversized_files() {
        let dir = std::env::temp_dir().join(format!(
            "bucode-bounded-read-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        assert!(read_text_file_limited(&dir, 1024).is_err());

        let path = dir.join("big.txt");
        std::fs::write(&path, "12345").unwrap();
        assert_eq!(read_text_file_limited(&path, 5).unwrap(), "12345");
        assert!(read_text_file_limited(&path, 4).is_err());

        let bad = dir.join("bad.txt");
        std::fs::write(&bad, [0xff, 0xfe]).unwrap();
        assert!(read_text_file_limited(&bad, 1024).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
