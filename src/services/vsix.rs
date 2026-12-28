//! VSIX archive extraction, installation, update and removal.
//!
//! A VSIX is a ZIP with the extension under `extension/`. Installation extracts
//! into a temporary directory, validates `package.json`, derives the standard
//! `<publisher>.<name>-<version>` folder, replaces any installed version of the
//! same extension id, and returns the installed identity for the extension
//! host reload.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledVsix {
    pub id: String,
    pub name: String,
    pub publisher: String,
    pub version: String,
    pub dir: PathBuf,
}

fn validate_entries(listing: &str) -> Result<(), String> {
    for line in listing.lines() {
        let entry = line.trim();
        if entry.is_empty() {
            continue;
        }
        if entry.starts_with('/') || entry.starts_with('\\') {
            return Err(format!("unsafe absolute path in VSIX: {entry}"));
        }
        if entry
            .split(['/', '\\'])
            .any(|part| part == ".." || part.contains('\0'))
        {
            return Err(format!("unsafe path in VSIX: {entry}"));
        }
    }
    Ok(())
}

fn extract_with_python(vsix: &Path, tmp: &Path) -> Result<(), String> {
    let script = r#"
import os, sys, zipfile
z = zipfile.ZipFile(sys.argv[1])
out = os.path.realpath(sys.argv[2])
for info in z.infolist():
    p = os.path.realpath(os.path.join(out, info.filename))
    if p != out and not p.startswith(out + os.sep):
        raise SystemExit("unsafe path in VSIX: " + info.filename)
z.extractall(out)
"#;
    let output = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(vsix)
        .arg(tmp)
        .output()
        .map_err(|e| format!("cannot run unzip or python3 to extract VSIX: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("VSIX extraction failed: {}", stderr.trim()));
    }
    Ok(())
}

fn extract_vsix(vsix: &Path, tmp: &Path) -> Result<(), String> {
    let listing = Command::new("unzip").arg("-Z1").arg(vsix).output();
    match listing {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            validate_entries(&text)?;
            let extracted = Command::new("unzip")
                .arg("-q")
                .arg("-o")
                .arg(vsix)
                .arg("-d")
                .arg(tmp)
                .output()
                .map_err(|e| format!("cannot run unzip: {e}"))?;
            if !extracted.status.success() {
                let stderr = String::from_utf8_lossy(&extracted.stderr);
                return Err(format!("VSIX extraction failed: {}", stderr.trim()));
            }
            Ok(())
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let msg = stderr.trim();
            if msg.to_ascii_lowercase().contains("cannot find") && msg.to_ascii_lowercase().contains("unzip") {
                extract_with_python(vsix, tmp)
            } else {
                Err(format!(
                    "invalid VSIX archive: {}",
                    if msg.is_empty() {
                        "unzip failed"
                    } else {
                        msg
                    }
                ))
            }
        }
        Err(_) => extract_with_python(vsix, tmp),
    }
}

fn sanitize_folder(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        "extension".to_string()
    } else {
        trimmed.to_string()
    }
}

fn manifest_identity(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("package.json")).ok()?;
    let value = serde_json::from_str::<Value>(&text)
        .or_else(|_| crate::model::settings::parse_jsonc(&text))
        .ok()?;
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let publisher = value
        .get("publisher")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    Some(if publisher.is_empty() {
        name.to_string()
    } else {
        format!("{publisher}.{name}")
    })
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("create {}: {e}", dst.display()))?;
    let entries = std::fs::read_dir(src).map_err(|e| format!("read {}: {e}", src.display()))?;
    for entry in entries.flatten() {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let ty = entry.file_type().map_err(|e| e.to_string())?;
        if ty.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if ty.is_file() {
            std::fs::copy(&from, &to)
                .map_err(|e| format!("copy {} -> {}: {e}", from.display(), to.display()))?;
        } else if ty.is_symlink() {
            if let Ok(_target) = std::fs::read_link(&from) {
                #[cfg(unix)]
                let _ = std::os::unix::fs::symlink(_target, &to);
            }
        }
    }
    Ok(())
}

fn move_dir(src: &Path, dst: &Path) -> Result<(), String> {
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    copy_dir_recursive(src, dst)?;
    std::fs::remove_dir_all(src).map_err(|e| format!("remove {}: {e}", src.display()))?;
    Ok(())
}

fn remove_existing_same_id(extensions_dir: &Path, id: &str, keep: &Path) {
    let Ok(entries) = std::fs::read_dir(extensions_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep || !path.is_dir() {
            continue;
        }
        if let Some(existing) = manifest_identity(&path) {
            if existing.eq_ignore_ascii_case(id) {
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    }
}

/// Install or update a VSIX into `extensions_dir`.
pub fn install_vsix(vsix: &Path, extensions_dir: &Path) -> Result<InstalledVsix, String> {
    if !vsix.is_file() {
        return Err(format!("VSIX not found: {}", vsix.display()));
    }
    std::fs::create_dir_all(extensions_dir)
        .map_err(|e| format!("create {}: {e}", extensions_dir.display()))?;
    let root = extensions_dir
        .canonicalize()
        .unwrap_or_else(|_| extensions_dir.to_path_buf());
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = root.join(format!(".vsix-tmp-{}-{}", std::process::id(), counter));
    if tmp.exists() {
        let _ = std::fs::remove_dir_all(&tmp);
    }
    std::fs::create_dir_all(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;

    let result = (|| -> Result<InstalledVsix, String> {
        extract_vsix(vsix, &tmp)?;
        let wrapped = tmp.join("extension");
        let ext_root = if wrapped.is_dir() { wrapped } else { tmp.clone() };
        let manifest_path = ext_root.join("package.json");
        let text = std::fs::read_to_string(&manifest_path)
            .map_err(|e| format!("VSIX has no extension/package.json: {e}"))?;
        let manifest: Value = serde_json::from_str(&text)
            .or_else(|_| crate::model::settings::parse_jsonc(&text))
            .map_err(|e| format!("invalid extension package.json: {e}"))?;
        let name = manifest
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "package.json is missing a name".to_string())?
            .to_string();
        let publisher = manifest
            .get("publisher")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let version = manifest
            .get("version")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("0.0.0")
            .to_string();
        let id = if publisher.is_empty() {
            name.clone()
        } else {
            format!("{publisher}.{name}")
        };
        let folder = sanitize_folder(&format!("{id}-{version}"));
        let _target = root.join(folder);
        remove_existing_same_id(&root, &id, &_target);
        if _target.exists() {
            std::fs::remove_dir_all(&_target)
                .map_err(|e| format!("replace {}: {e}", _target.display()))?;
        }
        move_dir(&ext_root, &_target)?;
        let dir = _target.canonicalize().unwrap_or(_target);
        Ok(InstalledVsix {
            id,
            name,
            publisher,
            version,
            dir,
        })
    })();

    let _ = std::fs::remove_dir_all(&tmp);
    result
}

pub fn is_removable_extension_dir(dir: &Path, extensions_root: &Path) -> bool {
    let Ok(root) = extensions_root.canonicalize() else {
        return false;
    };
    let Ok(dir) = dir.canonicalize() else {
        return false;
    };
    dir != root && dir.starts_with(&root)
}

/// Remove an installed extension directory, refusing paths outside the
/// owning extensions root.
pub fn remove_extension_dir(dir: &Path, extensions_root: &Path) -> Result<(), String> {
    let root = extensions_root
        .canonicalize()
        .map_err(|e| format!("cannot resolve extensions directory: {e}"))?;
    let _target = dir
        .canonicalize()
        .map_err(|e| format!("cannot resolve extension directory: {e}"))?;
    if _target == root || !_target.starts_with(&root) {
        return Err(format!(
            "refusing to remove {} outside extensions directory {}",
            _target.display(),
            root.display()
        ));
    }
    std::fs::remove_dir_all(&_target)
        .map_err(|e| format!("remove {}: {e}", _target.display()))
}
