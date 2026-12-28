//! VSIX archive extraction, installation, update and removal.
//!
//! A VSIX is a ZIP with the extension under `extension/`. Installation extracts
//! into a temporary directory, validates the extension identity, derives the
//! standard `<publisher>.<name>-<version>` folder, replaces any installed version
//! of the same extension id, and returns the installed identity for the
//! extension host reload.

use std::collections::HashSet;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use quick_xml::XmlVersion;
use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;
use serde_json::Value;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const MAX_VSIX_ENTRIES: usize = 10_000;
const MAX_VSIX_ENTRY_SIZE: u64 = 64 * 1024 * 1024;
const MAX_VSIX_TOTAL_SIZE: u64 = 512 * 1024 * 1024;
const MAX_VSIX_MANIFEST_SIZE: u64 = 4 * 1024 * 1024;
const MAX_VSIX_PACKAGE_JSON_SIZE: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledVsix {
    pub id: String,
    pub name: String,
    pub publisher: String,
    pub version: String,
    pub dir: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ExtensionIdentity {
    name: String,
    publisher: String,
    version: String,
}

fn identity_id(name: &str, publisher: &str) -> String {
    if publisher.is_empty() {
        name.to_string()
    } else {
        format!("{publisher}.{name}")
    }
}

fn validate_entry_path(name: &str) -> Result<PathBuf, String> {
    if name.is_empty() || name.contains('\0') {
        return Err(format!("unsafe path in VSIX: {name}"));
    }
    if name.starts_with('/') || name.starts_with('\\') {
        return Err(format!("unsafe absolute path in VSIX: {name}"));
    }
    let bytes = name.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!("unsafe absolute path in VSIX: {name}"));
    }
    let mut rel = PathBuf::new();
    for part in name.split(['/', '\\']) {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(format!("unsafe path in VSIX: {name}"));
        }
        let part_bytes = part.as_bytes();
        if (part_bytes.len() >= 2 && part_bytes[0].is_ascii_alphabetic() && part_bytes[1] == b':')
            || part.contains(':')
        {
            return Err(format!("unsafe path in VSIX: {name}"));
        }
        rel.push(part);
    }
    if rel.as_os_str().is_empty() {
        return Err(format!("unsafe path in VSIX: {name}"));
    }
    Ok(rel)
}

fn extract_vsix(vsix: &Path, tmp: &Path) -> Result<(), String> {
    let file = File::open(vsix).map_err(|e| format!("cannot open VSIX {}: {e}", vsix.display()))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("invalid VSIX archive: {e}"))?;
    let entry_count = archive.len();
    if entry_count > MAX_VSIX_ENTRIES {
        return Err(format!(
            "VSIX has too many entries ({entry_count} > {MAX_VSIX_ENTRIES})"
        ));
    }
    archive
        .validate_header_consistency()
        .map_err(|e| format!("invalid VSIX archive: {e}"))?;
    let mut seen_paths = HashSet::new();
    let mut declared_total = 0u64;
    let mut actual_total = 0u64;
    for index in 0..entry_count {
        let mut entry = archive
            .by_index(index)
            .map_err(|e| format!("invalid VSIX archive entry {index}: {e}"))?;
        let raw_name = entry
            .name()
            .map_err(|e| format!("invalid VSIX archive entry name: {e}"))?
            .into_owned();
        let rel = validate_entry_path(&raw_name)?;
        let out_path = tmp.join(&rel);
        if !seen_paths.insert(rel) {
            return Err(format!("duplicate path in VSIX: {raw_name}"));
        }
        let mode = entry.unix_mode();
        if entry.is_symlink() || mode.is_some_and(|mode| mode & 0o170000 == 0o120000) {
            return Err(format!("unsupported symlink in VSIX: {raw_name}"));
        }
        if let Some(mode) = mode {
            let kind = mode & 0o170000;
            if kind != 0 && kind != 0o040000 && kind != 0o100000 {
                return Err(format!("unsupported file type in VSIX: {raw_name}"));
            }
        }
        if entry.encrypted() {
            return Err(format!("unsupported encrypted entry in VSIX: {raw_name}"));
        }
        let declared_size = entry.size();
        if declared_size > MAX_VSIX_ENTRY_SIZE {
            return Err(format!(
                "VSIX entry is too large ({declared_size} bytes): {raw_name}"
            ));
        }
        declared_total = declared_total
            .checked_add(declared_size)
            .filter(|total| *total <= MAX_VSIX_TOTAL_SIZE)
            .ok_or_else(|| "VSIX unpacks to too much data".to_string())?;

        let is_dir = entry.is_dir() || mode.is_some_and(|mode| mode & 0o170000 == 0o040000);
        if is_dir {
            std::fs::create_dir_all(&out_path)
                .map_err(|e| format!("create {}: {e}", out_path.display()))?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&out_path)
            .map_err(|e| format!("create {}: {e}", out_path.display()))?;
        let allowed = MAX_VSIX_ENTRY_SIZE.min(MAX_VSIX_TOTAL_SIZE.saturating_sub(actual_total));
        let mut limited = (&mut entry).take(allowed.saturating_add(1));
        let written = std::io::copy(&mut limited, &mut out)
            .map_err(|e| format!("extract {}: {e}", out_path.display()))?;
        if written > allowed {
            if written > MAX_VSIX_ENTRY_SIZE {
                return Err(format!("VSIX entry is too large: {raw_name}"));
            }
            return Err("VSIX unpacks to too much data".to_string());
        }
        actual_total = actual_total
            .checked_add(written)
            .filter(|total| *total <= MAX_VSIX_TOTAL_SIZE)
            .ok_or_else(|| "VSIX unpacks to too much data".to_string())?;
    }
    Ok(())
}

fn manifest_xml_error(message: impl std::fmt::Display) -> String {
    format!("invalid extension.vsixmanifest: {message}")
}

fn is_xml_whitespace(text: &str) -> bool {
    text.bytes()
        .all(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
}

fn is_valid_xml_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{9}' | '\u{A}' | '\u{D}'
            | '\u{20}'..='\u{D7FF}'
            | '\u{E000}'..='\u{FFFD}'
            | '\u{10000}'..='\u{10FFFF}'
    )
}

fn validate_manifest_attributes(start: &BytesStart<'_>) -> Result<(), String> {
    for attr in start.attributes() {
        let attr = attr.map_err(manifest_xml_error)?;
        attr.normalized_value(XmlVersion::Implicit1_0)
            .map_err(manifest_xml_error)?;
    }
    Ok(())
}

fn parse_manifest_identity_attributes(
    start: &BytesStart<'_>,
) -> Result<Option<ExtensionIdentity>, String> {
    let mut name = None;
    let mut publisher = None;
    let mut version = None;
    for attr in start.attributes() {
        let attr = attr.map_err(manifest_xml_error)?;
        let value = attr
            .normalized_value(XmlVersion::Implicit1_0)
            .map_err(manifest_xml_error)?;
        let trimmed = value.trim().to_string();
        match attr.key.local_name().as_ref() {
            "Id" => name = Some(trimmed),
            "Publisher" => publisher = Some(trimmed),
            "Version" => version = Some(trimmed),
            _ => {}
        }
    }
    let Some(name) = name.filter(|name| !name.is_empty()) else {
        return Ok(None);
    };
    Ok(Some(ExtensionIdentity {
        name,
        publisher: publisher.unwrap_or_default(),
        version: version
            .filter(|version| !version.is_empty())
            .unwrap_or_else(|| "0.0.0".to_string()),
    }))
}

fn parse_manifest_identity(xml: &str) -> Result<Option<ExtensionIdentity>, String> {
    let xml = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    let mut reader = Reader::from_str(xml);
    reader.config_mut().check_comments = true;

    let mut depth = 0usize;
    let mut seen_root = false;
    let mut seen_metadata = false;
    let mut seen_decl = false;
    let mut metadata_depth: Option<usize> = None;
    let mut identity = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(start)) => {
                validate_manifest_attributes(&start)?;
                let name = start.name();
                let local_name = name.local_name();
                let local = local_name.as_ref();
                if depth == 0 {
                    if seen_root {
                        return Err(manifest_xml_error("multiple root elements"));
                    }
                    if local != "PackageManifest" {
                        return Err(manifest_xml_error(format!(
                            "unexpected root element <{local}>"
                        )));
                    }
                    seen_root = true;
                } else if depth == 1 && local == "Metadata" {
                    if seen_metadata {
                        return Err(manifest_xml_error("duplicate Metadata element"));
                    }
                    seen_metadata = true;
                    metadata_depth = Some(2);
                } else if depth == 2
                    && metadata_depth == Some(2)
                    && local == "Identity"
                    && let Some(parsed) = parse_manifest_identity_attributes(&start)?
                {
                    if identity.is_some() {
                        return Err(manifest_xml_error("duplicate Identity element"));
                    }
                    identity = Some(parsed);
                }
                depth += 1;
            }
            Ok(Event::Empty(start)) => {
                validate_manifest_attributes(&start)?;
                let name = start.name();
                let local_name = name.local_name();
                let local = local_name.as_ref();
                if depth == 0 {
                    if seen_root {
                        return Err(manifest_xml_error("multiple root elements"));
                    }
                    if local != "PackageManifest" {
                        return Err(manifest_xml_error(format!(
                            "unexpected root element <{local}>"
                        )));
                    }
                    seen_root = true;
                } else if depth == 1 && local == "Metadata" {
                    if seen_metadata {
                        return Err(manifest_xml_error("duplicate Metadata element"));
                    }
                    seen_metadata = true;
                } else if depth == 2
                    && metadata_depth == Some(2)
                    && local == "Identity"
                    && let Some(parsed) = parse_manifest_identity_attributes(&start)?
                {
                    if identity.is_some() {
                        return Err(manifest_xml_error("duplicate Identity element"));
                    }
                    identity = Some(parsed);
                }
            }
            Ok(Event::End(_)) => {
                if depth == 0 {
                    return Err(manifest_xml_error("unexpected closing tag"));
                }
                if metadata_depth == Some(depth) {
                    metadata_depth = None;
                }
                depth -= 1;
            }
            Ok(Event::DocType(_)) => {
                return Err(manifest_xml_error("DOCTYPE declarations are not allowed"));
            }
            Ok(Event::Decl(_)) => {
                if seen_root || depth != 0 || seen_decl {
                    return Err(manifest_xml_error("unexpected XML declaration"));
                }
                seen_decl = true;
            }
            Ok(Event::Text(text)) => {
                if depth == 0 && !is_xml_whitespace(&text) {
                    return Err(manifest_xml_error("text outside root element"));
                }
            }
            Ok(Event::GeneralRef(reference)) => {
                if depth == 0 {
                    return Err(manifest_xml_error("reference outside root element"));
                }
                match reference.resolve_char_ref() {
                    Ok(Some(ch)) if is_valid_xml_char(ch) => {}
                    Ok(Some(_)) => {
                        return Err(manifest_xml_error("invalid character reference"));
                    }
                    Ok(None)
                        if matches!(
                            &*reference,
                            "amp" | "lt" | "gt" | "quot" | "apos"
                        ) => {}
                    Ok(None) => {
                        return Err(manifest_xml_error(format!(
                            "unknown entity &{};",
                            &*reference
                        )));
                    }
                    Err(e) => return Err(manifest_xml_error(e)),
                }
            }
            Ok(Event::CData(_)) => {
                if depth == 0 {
                    return Err(manifest_xml_error("CDATA outside root element"));
                }
            }
            Ok(Event::Comment(_)) | Ok(Event::PI(_)) => {}
            Ok(Event::Eof) => {
                if !seen_root {
                    return Err(manifest_xml_error("missing PackageManifest root element"));
                }
                if depth != 0 {
                    return Err(manifest_xml_error("unclosed element"));
                }
                return Ok(identity);
            }
            Err(e) => return Err(manifest_xml_error(e)),
        }
    }
}

fn read_manifest_identity(path: &Path) -> Result<Option<ExtensionIdentity>, String> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read extension.vsixmanifest: {e}")),
    };
    let mut bytes = Vec::new();
    file.take(MAX_VSIX_MANIFEST_SIZE + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read extension.vsixmanifest: {e}"))?;
    if bytes.len() as u64 > MAX_VSIX_MANIFEST_SIZE {
        return Err("extension.vsixmanifest is too large".to_string());
    }
    let xml =
        String::from_utf8(bytes).map_err(|e| format!("invalid extension.vsixmanifest: {e}"))?;
    parse_manifest_identity(&xml)
}

fn parse_package_identity(text: &str) -> Result<ExtensionIdentity, String> {
    let manifest: Value = serde_json::from_str(text)
        .or_else(|_| crate::model::settings::parse_jsonc(text))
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
    Ok(ExtensionIdentity {
        name,
        publisher,
        version,
    })
}

fn read_package_identity(dir: &Path) -> Result<ExtensionIdentity, String> {
    let path = dir.join("package.json");
    let file =
        File::open(&path).map_err(|e| format!("VSIX has no extension/package.json: {e}"))?;
    let mut bytes = Vec::new();
    file.take(MAX_VSIX_PACKAGE_JSON_SIZE + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read extension/package.json: {e}"))?;
    if bytes.len() as u64 > MAX_VSIX_PACKAGE_JSON_SIZE {
        return Err("extension package.json is too large".to_string());
    }
    let text =
        String::from_utf8(bytes).map_err(|e| format!("invalid extension package.json: {e}"))?;
    parse_package_identity(&text)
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
    if let Ok(Some(identity)) = read_manifest_identity(&dir.join("extension.vsixmanifest")) {
        return Some(identity_id(&identity.name, &identity.publisher));
    }
    let identity = read_package_identity(dir).ok()?;
    Some(identity_id(&identity.name, &identity.publisher))
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("create {}: {e}", dst.display()))?;
    let entries = std::fs::read_dir(src).map_err(|e| format!("read {}: {e}", src.display()))?;
    for entry in entries.flatten() {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let ty = entry
            .file_type()
            .map_err(|e| format!("inspect {}: {e}", from.display()))?;
        if ty.is_symlink() {
            return Err(format!(
                "refusing to copy symlink in extension: {}",
                from.display()
            ));
        }
        if ty.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if ty.is_file() {
            std::fs::copy(&from, &to)
                .map_err(|e| format!("copy {} -> {}: {e}", from.display(), to.display()))?;
        } else {
            return Err(format!(
                "unsupported file type in extension: {}",
                from.display()
            ));
        }
    }
    Ok(())
}

fn reject_symlinks(path: &Path) -> Result<(), String> {
    let meta =
        std::fs::symlink_metadata(path).map_err(|e| format!("inspect {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "refusing to install symlink in extension: {}",
            path.display()
        ));
    }
    if meta.is_dir() {
        let entries =
            std::fs::read_dir(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        for entry in entries.flatten() {
            reject_symlinks(&entry.path())?;
        }
    }
    Ok(())
}

fn remove_path(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() && !meta.file_type().is_symlink() => {
            std::fs::remove_dir_all(path)
        }
        Ok(_) => std::fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn move_dir(src: &Path, dst: &Path) -> Result<(), String> {
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    copy_dir_recursive(src, dst)?;
    std::fs::remove_dir_all(src).map_err(|e| format!("remove {}: {e}", src.display()))?;
    Ok(())
}

#[cfg(unix)]
fn staging_dir_builder() -> DirBuilder {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = DirBuilder::new();
    builder.mode(0o700);
    builder
}

#[cfg(not(unix))]
fn staging_dir_builder() -> DirBuilder {
    DirBuilder::new()
}

fn create_staging_dir(root: &Path) -> Result<PathBuf, String> {
    for _ in 0..128 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = root.join(format!(".vsix-tmp-{}-{}", std::process::id(), counter));
        match staging_dir_builder().create(&tmp) {
            Ok(()) => return Ok(tmp),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create {}: {e}", tmp.display())),
        }
    }
    Err(format!(
        "cannot create a temporary directory in {}",
        root.display()
    ))
}

fn unused_temp_path(root: &Path, prefix: &str) -> Result<PathBuf, String> {
    for _ in 0..128 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = root.join(format!("{prefix}-{}-{}", std::process::id(), counter));
        match std::fs::symlink_metadata(&candidate) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
            _ => continue,
        }
    }
    Err(format!(
        "cannot allocate a temporary path in {}",
        root.display()
    ))
}

fn remove_existing_same_id(extensions_dir: &Path, id: &str, keep: &Path) {
    let Ok(entries) = std::fs::read_dir(extensions_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".vsix-tmp-") || name.starts_with(".vsix-old-") {
            continue;
        }
        let Ok(ty) = entry.file_type() else {
            continue;
        };
        if !ty.is_dir() || ty.is_symlink() {
            continue;
        }
        if let Some(existing) = manifest_identity(&path) {
            if existing.eq_ignore_ascii_case(id) {
                let _ = remove_path(&path);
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
    let tmp = create_staging_dir(&root)?;

    let result = (|| -> Result<InstalledVsix, String> {
        extract_vsix(vsix, &tmp)?;
        let wrapped = tmp.join("extension");
        let ext_root = if wrapped.is_dir() {
            wrapped
        } else {
            tmp.clone()
        };
        let root_manifest = tmp.join("extension.vsixmanifest");
        let manifest = read_manifest_identity(&root_manifest)?;
        let (identity, keep_manifest) = match manifest {
            Some(identity) => {
                let package_identity = read_package_identity(&ext_root).ok();
                let same_package_id = package_identity.as_ref().is_some_and(|package| {
                    identity_id(&package.name, &package.publisher)
                        == identity_id(&identity.name, &identity.publisher)
                });
                (identity, !same_package_id)
            }
            None => (read_package_identity(&ext_root)?, false),
        };
        if keep_manifest
            && ext_root != tmp
            && root_manifest.is_file()
            && !ext_root.join("extension.vsixmanifest").exists()
        {
            std::fs::copy(&root_manifest, ext_root.join("extension.vsixmanifest"))
                .map_err(|e| format!("copy extension.vsixmanifest: {e}"))?;
        }
        let ExtensionIdentity {
            name,
            publisher,
            version,
        } = identity;
        let id = identity_id(&name, &publisher);
        reject_symlinks(&ext_root)?;
        let folder = sanitize_folder(&format!("{id}-{version}"));
        let target = root.join(folder);
        let had_target = std::fs::symlink_metadata(&target).is_ok();
        let backup = if had_target {
            let backup = unused_temp_path(&root, ".vsix-old")?;
            std::fs::rename(&target, &backup)
                .map_err(|e| format!("backup {}: {e}", target.display()))?;
            Some(backup)
        } else {
            None
        };
        if let Err(mut error) = move_dir(&ext_root, &target) {
            if let Err(cleanup_error) = remove_path(&target) {
                error = format!(
                    "{error}; failed to clean up {}: {cleanup_error}",
                    target.display()
                );
            }
            if let Some(backup) = backup.as_ref()
                && let Err(restore_error) = std::fs::rename(backup, &target)
            {
                error = format!("{error}; failed to restore previous version: {restore_error}");
            }
            return Err(error);
        }
        if let Some(backup) = backup {
            let _ = remove_path(&backup);
        }
        remove_existing_same_id(&root, &id, &target);
        let dir = target.canonicalize().unwrap_or(target);
        Ok(InstalledVsix {
            id,
            name,
            publisher,
            version,
            dir,
        })
    })();

    let _ = remove_path(&tmp);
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
    let target = dir
        .canonicalize()
        .map_err(|e| format!("cannot resolve extension directory: {e}"))?;
    if target == root || !target.starts_with(&root) {
        return Err(format!(
            "refusing to remove {} outside extensions directory {}",
            target.display(),
            root.display()
        ));
    }
    std::fs::remove_dir_all(&target).map_err(|e| format!("remove {}: {e}", target.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bucode-vsix-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_zip(path: &Path, entries: &[(&str, &str)]) {
        let file = File::create(path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, content) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(content.as_bytes()).unwrap();
        }
        writer.finish().unwrap();
    }

    #[test]
    fn validate_entries_rejects_unsafe_paths() {
        assert!(validate_entry_path("extension/package.json").is_ok());
        assert!(validate_entry_path("extension/src/a.js").is_ok());
        assert!(validate_entry_path("../evil").is_err());
        assert!(validate_entry_path("extension/../../evil").is_err());
        assert!(validate_entry_path("extension\\..\\evil").is_err());
        assert!(validate_entry_path("/etc/passwd").is_err());
        assert!(validate_entry_path("\\etc\\passwd").is_err());
        assert!(validate_entry_path("C:\\evil").is_err());
        assert!(validate_entry_path("extension/C:/evil").is_err());
        assert!(validate_entry_path("extension/bad\0name").is_err());
        assert!(validate_entry_path("extension/bad:name").is_err());
        assert!(validate_entry_path("").is_err());
    }

    #[test]
    fn extract_rejects_unsafe_paths() {
        let dir = temp_dir("extract-paths");
        let bad_paths = [
            "../evil",
            "extension/../../evil",
            "extension\\..\\evil",
            "/etc/passwd",
            "C:\\evil",
        ];
        for (index, bad) in bad_paths.iter().enumerate() {
            let vsix = dir.join(format!("bad-{index}.vsix"));
            let out = dir.join(format!("out-{index}"));
            std::fs::create_dir_all(&out).unwrap();
            make_zip(&vsix, &[(bad, "evil")]);
            let err = extract_vsix(&vsix, &out).unwrap_err();
            assert!(err.contains("unsafe"), "unexpected error: {err}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_rejects_symlinks() {
        let dir = temp_dir("symlink");
        let vsix = dir.join("link.vsix");
        {
            let file = File::create(&vsix).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            writer
                .start_file("extension/package.json", options)
                .unwrap();
            writer.write_all(b"{}").unwrap();
            writer
                .add_symlink("extension/link", "/etc/passwd", options)
                .unwrap();
            writer.finish().unwrap();
        }
        let out = dir.join("out");
        std::fs::create_dir_all(&out).unwrap();
        let err = extract_vsix(&vsix, &out).unwrap_err();
        assert!(err.contains("symlink"), "unexpected error: {err}");
        assert!(!out.join("extension/link").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_accepts_nested_paths() {
        let dir = temp_dir("extract-ok");
        let vsix = dir.join("ok.vsix");
        make_zip(
            &vsix,
            &[
                ("extension/package.json", "{}"),
                ("extension/src/a.js", "ok"),
            ],
        );
        let out = dir.join("out");
        std::fs::create_dir_all(&out).unwrap();
        extract_vsix(&vsix, &out).unwrap();
        assert_eq!(
            std::fs::read_to_string(out.join("extension/src/a.js")).unwrap(),
            "ok"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_rejects_duplicate_normalized_paths() {
        let dir = temp_dir("extract-duplicate");
        let vsix = dir.join("duplicate.vsix");
        make_zip(
            &vsix,
            &[
                ("extension/package.json", r#"{"name":"one"}"#),
                ("./extension/package.json", r#"{"name":"two"}"#),
            ],
        );
        let out = dir.join("out");
        std::fs::create_dir_all(&out).unwrap();
        let err = extract_vsix(&vsix, &out).unwrap_err();
        assert!(err.contains("duplicate"), "unexpected error: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_rejects_inconsistent_local_header_filename() {
        let dir = temp_dir("extract-header");
        let vsix = dir.join("header.vsix");
        make_zip(&vsix, &[("extension/package.json", "{}")]);
        let mut bytes = std::fs::read(&vsix).unwrap();
        let needle = b"extension/package.json";
        let offset = bytes
            .windows(needle.len())
            .position(|window| window == needle)
            .expect("archive contains local header filename");
        bytes[offset] = b'E';
        std::fs::write(&vsix, bytes).unwrap();

        let out = dir.join("out");
        std::fs::create_dir_all(&out).unwrap();
        let err = extract_vsix(&vsix, &out).unwrap_err();
        assert!(err.contains("invalid VSIX archive"), "unexpected error: {err}");
        assert!(!out.join("extension/package.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_identity_parses_namespaces_and_entities() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<vs:PackageManifest xmlns:vs="http://schemas.microsoft.com/developer/vsx-schema/2011">
  <vs:Metadata>
    <vs:Identity vs:Language="en-US" vs:Id="demo&#45;ext" vs:Version="1&#x2E;2&#46;3" vs:Publisher="Acme &amp; Co" />
  </vs:Metadata>
</vs:PackageManifest>"#;
        let identity = parse_manifest_identity(xml).unwrap().unwrap();
        assert_eq!(identity.name, "demo-ext");
        assert_eq!(identity.version, "1.2.3");
        assert_eq!(identity.publisher, "Acme & Co");

        let default_ns = r#"<PackageManifest xmlns="http://schemas.microsoft.com/developer/vsx-schema/2011">
  <Metadata><Identity Language="en-US" Id="plain" Version="0.1.0" Publisher="acme" /></Metadata>
</PackageManifest>"#;
        let identity = parse_manifest_identity(default_ns).unwrap().unwrap();
        assert_eq!(identity.name, "plain");
        assert_eq!(identity.version, "0.1.0");
        assert_eq!(identity.publisher, "acme");
    }

    #[test]
    fn manifest_identity_rejects_malformed_xml() {
        let xml = r#"<PackageManifest><Identity Id="broken" Publisher="acme""#;
        assert!(parse_manifest_identity(xml).is_err());
    }

    #[test]
    fn manifest_identity_rejects_malformed_trailing_documents() {
        let valid = r#"<PackageManifest><Metadata><Identity Id="demo" Publisher="acme" Version="1.0.0" /></Metadata></PackageManifest>"#;
        assert!(parse_manifest_identity(valid).unwrap().is_some());

        let trailing_root = format!("{valid}<PackageManifest />");
        assert!(parse_manifest_identity(&trailing_root).is_err());
        let trailing_text = format!("{valid}junk");
        assert!(parse_manifest_identity(&trailing_text).is_err());

        let unclosed =
            r#"<PackageManifest><Metadata><Identity Id="demo" Publisher="acme" Version="1.0.0" /></Metadata>"#;
        assert!(parse_manifest_identity(unclosed).is_err());

        let mismatched =
            r#"<PackageManifest><Metadata><Identity Id="demo" /></Components></PackageManifest>"#;
        assert!(parse_manifest_identity(mismatched).is_err());
    }

    #[test]
    fn manifest_identity_rejects_doctype_entities_and_wrong_root() {
        let doctype = r#"<!DOCTYPE PackageManifest [<!ENTITY xxe "boom">]><PackageManifest><Metadata><Identity Id="demo" Publisher="acme" Version="1.0.0" /></Metadata></PackageManifest>"#;
        assert!(parse_manifest_identity(doctype).is_err());

        let custom_entity = r#"<PackageManifest><Metadata><Identity Id="demo" Publisher="&xxe;" Version="1.0.0" /></Metadata></PackageManifest>"#;
        assert!(parse_manifest_identity(custom_entity).is_err());

        let unknown_text_entity = r#"<PackageManifest><Metadata><Identity Id="demo" Publisher="acme" Version="1.0.0" /><Description>&xxe;</Description></Metadata></PackageManifest>"#;
        assert!(parse_manifest_identity(unknown_text_entity).is_err());

        let wrong_root = r#"<Manifest><Metadata><Identity Id="demo" Publisher="acme" Version="1.0.0" /></Metadata></Manifest>"#;
        assert!(parse_manifest_identity(wrong_root).is_err());

        let malformed_attribute = r#"<PackageManifest><Metadata><DisplayName value=oops /><Identity Id="demo" /></Metadata></PackageManifest>"#;
        assert!(parse_manifest_identity(malformed_attribute).is_err());

        let unknown_attribute_entity = r#"<PackageManifest><Metadata><DisplayName value="&xxe;" /><Identity Id="demo" /></Metadata></PackageManifest>"#;
        assert!(parse_manifest_identity(unknown_attribute_entity).is_err());

        let missing_root = "<!-- no root -->";
        assert!(parse_manifest_identity(missing_root).is_err());
    }

    #[test]
    fn manifest_identity_only_reads_metadata_identity() {
        let xml = r#"<PackageManifest>
  <Assets><Identity Id="fake" Publisher="evil" Version="9.9.9" /></Assets>
  <Metadata><Identity Id="real" Publisher="acme" Version="1.0.0" /></Metadata>
</PackageManifest>"#;
        let identity = parse_manifest_identity(xml).unwrap().unwrap();
        assert_eq!(identity.name, "real");
        assert_eq!(identity.publisher, "acme");

        let no_metadata = r#"<PackageManifest><Assets><Identity Id="fake" Publisher="evil" Version="9.9.9" /></Assets></PackageManifest>"#;
        assert_eq!(parse_manifest_identity(no_metadata).unwrap(), None);
    }

    #[test]
    fn package_identity_rejects_oversized_package_json() {
        let dir = temp_dir("package-size");
        let path = dir.join("package.json");
        let file = File::create(&path).unwrap();
        file.set_len(MAX_VSIX_PACKAGE_JSON_SIZE + 1).unwrap();
        drop(file);
        let err = read_package_identity(&dir).unwrap_err();
        assert!(err.contains("too large"), "unexpected error: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn removal_requires_directory_inside_extensions_root() {
        let dir = temp_dir("remove-containment");
        let root = dir.join("extensions");
        let ext = root.join("acme.demo-1.0.0");
        let outside = dir.join("outside");
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(ext.join("package.json"), "{}").unwrap();
        std::fs::write(outside.join("keep.txt"), "keep").unwrap();

        assert!(is_removable_extension_dir(&ext, &root));
        assert!(!is_removable_extension_dir(&outside, &root));
        assert!(remove_extension_dir(&root, &root).is_err());
        assert!(remove_extension_dir(&outside, &root).is_err());
        assert!(outside.join("keep.txt").is_file());

        remove_extension_dir(&ext, &root).unwrap();
        assert!(!ext.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn removal_rejects_symlink_escaping_extensions_root() {
        let dir = temp_dir("remove-symlink");
        let root = dir.join("extensions");
        let outside = dir.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep.txt"), "keep").unwrap();
        let link = root.join("acme.evil-1.0.0");
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        assert!(!is_removable_extension_dir(&link, &root));
        let err = remove_extension_dir(&link, &root).unwrap_err();
        assert!(err.contains("outside"), "unexpected error: {err}");
        assert!(outside.join("keep.txt").is_file());
        assert!(std::fs::symlink_metadata(&link).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn copy_dir_recursive_rejects_symlinks() {
        let dir = temp_dir("copy-symlink");
        let src = dir.join("src");
        let dst = dir.join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("file.txt"), "ok").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", src.join("link")).unwrap();
        let result = copy_dir_recursive(&src, &dst);
        assert!(result.is_err(), "symlink must be rejected: {result:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn make_unwrapped_vsix(dir: &Path, name: &str, version: &str, src: &Path) -> PathBuf {
        let out = dir.join(format!("{name}-{version}.vsix"));
        fn add_dir(
            writer: &mut zip::ZipWriter<File>,
            root: &Path,
            dir: &Path,
            options: zip::write::SimpleFileOptions,
        ) {
            let mut entries: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .filter_map(Result::ok)
                .collect();
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let path = entry.path();
                if path.is_dir() {
                    add_dir(writer, root, &path, options);
                } else {
                    let rel = path
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    writer.start_file(rel, options).unwrap();
                    let data = std::fs::read(&path).unwrap();
                    writer.write_all(&data).unwrap();
                }
            }
        }
        let file = File::create(&out).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        add_dir(&mut writer, src, src, options);
        writer.finish().unwrap();
        out
    }

    #[test]
    fn install_unwrapped_vsix_succeeds_and_replaces_old_version() {
        let dir = temp_dir("install");
        let v1_src = dir.join("v1");
        std::fs::create_dir_all(&v1_src).unwrap();
        std::fs::write(
            v1_src.join("package.json"),
            r#"{"name":"demo","publisher":"acme","version":"1.0.0"}"#,
        )
        .unwrap();
        std::fs::write(v1_src.join("main.js"), "v1").unwrap();
        let v1 = make_unwrapped_vsix(&dir, "demo", "1.0.0", &v1_src);
        let ext_dir = dir.join("extensions");
        let installed = install_vsix(&v1, &ext_dir).unwrap();
        assert_eq!(installed.id, "acme.demo");
        assert!(installed.dir.join("package.json").is_file());
        assert_eq!(
            std::fs::read_to_string(installed.dir.join("main.js")).unwrap(),
            "v1"
        );

        let v2_src = dir.join("v2");
        std::fs::create_dir_all(&v2_src).unwrap();
        std::fs::write(
            v2_src.join("package.json"),
            r#"{"name":"demo","publisher":"acme","version":"2.0.0"}"#,
        )
        .unwrap();
        std::fs::write(v2_src.join("main.js"), "v2").unwrap();
        let v2 = make_unwrapped_vsix(&dir, "demo", "2.0.0", &v2_src);
        let installed2 = install_vsix(&v2, &ext_dir).unwrap();
        assert_eq!(installed2.version, "2.0.0");
        assert!(!ext_dir.join("acme.demo-1.0.0").exists());
        assert_eq!(
            std::fs::read_to_string(installed2.dir.join("main.js")).unwrap(),
            "v2"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&ext_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".vsix-"))
            .collect();
        assert!(leftovers.is_empty(), "staging leftovers: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_uses_manifest_identity_for_wrapped_vsix() {
        let dir = temp_dir("manifest-install");
        let manifest_v1 = r#"<?xml version="1.0" encoding="utf-8"?>
<vs:PackageManifest xmlns:vs="http://schemas.microsoft.com/developer/vsx-schema/2011">
  <vs:Metadata>
    <vs:Identity vs:Id="widget" vs:Version="1.0.0" vs:Publisher="Acme &amp; Co" />
  </vs:Metadata>
</vs:PackageManifest>"#;
        let package_v1 = r#"{"name":"wrong","publisher":"other","version":"9.9.9"}"#;
        let v1 = dir.join("v1.vsix");
        make_zip(
            &v1,
            &[
                ("extension.vsixmanifest", manifest_v1),
                ("extension/package.json", package_v1),
                ("extension/main.js", "v1"),
            ],
        );
        let ext_dir = dir.join("extensions");
        let installed = install_vsix(&v1, &ext_dir).unwrap();
        assert_eq!(installed.id, "Acme & Co.widget");
        assert_eq!(installed.name, "widget");
        assert_eq!(installed.publisher, "Acme & Co");
        assert_eq!(installed.version, "1.0.0");
        assert_eq!(
            std::fs::read_to_string(installed.dir.join("main.js")).unwrap(),
            "v1"
        );
        assert!(installed.dir.join("extension.vsixmanifest").is_file());

        let first_dir = installed.dir.clone();
        let manifest_v2 = manifest_v1.replace("1.0.0", "2.0.0");
        let v2 = dir.join("v2.vsix");
        make_zip(
            &v2,
            &[
                ("extension.vsixmanifest", &manifest_v2),
                ("extension/package.json", package_v1),
                ("extension/main.js", "v2"),
            ],
        );
        let installed2 = install_vsix(&v2, &ext_dir).unwrap();
        assert_eq!(installed2.version, "2.0.0");
        assert!(!first_dir.exists());
        assert_eq!(
            std::fs::read_to_string(installed2.dir.join("main.js")).unwrap(),
            "v2"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_update_preserves_existing_extension_and_replaces_same_version() {
        let dir = temp_dir("update-fail");
        let v1_src = dir.join("v1");
        std::fs::create_dir_all(&v1_src).unwrap();
        let package = r#"{"name":"demo","publisher":"acme","version":"1.0.0"}"#;
        std::fs::write(v1_src.join("package.json"), package).unwrap();
        std::fs::write(v1_src.join("main.js"), "v1").unwrap();
        let v1 = make_unwrapped_vsix(&dir, "demo-v1", "1.0.0", &v1_src);
        let ext_dir = dir.join("extensions");
        let installed = install_vsix(&v1, &ext_dir).unwrap();

        let bad_manifest = r#"<PackageManifest><Metadata><Identity Id="demo" Publisher="acme" Version="1.0.0" /></Metadata></PackageManifest>junk"#;
        let bad = dir.join("bad.vsix");
        make_zip(
            &bad,
            &[
                ("extension.vsixmanifest", bad_manifest),
                ("extension/package.json", package),
                ("extension/main.js", "v2"),
            ],
        );
        let err = install_vsix(&bad, &ext_dir).unwrap_err();
        assert!(err.contains("extension.vsixmanifest"), "unexpected error: {err}");
        assert_eq!(
            std::fs::read_to_string(installed.dir.join("main.js")).unwrap(),
            "v1"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&ext_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".vsix-"))
            .collect();
        assert!(leftovers.is_empty(), "staging leftovers: {leftovers:?}");

        let v2 = dir.join("v2.vsix");
        make_zip(
            &v2,
            &[
                ("extension/package.json", package),
                ("extension/main.js", "v2"),
            ],
        );
        let installed2 = install_vsix(&v2, &ext_dir).unwrap();
        assert_eq!(installed2.version, "1.0.0");
        assert_eq!(
            std::fs::read_to_string(installed2.dir.join("main.js")).unwrap(),
            "v2"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&ext_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".vsix-"))
            .collect();
        assert!(leftovers.is_empty(), "staging leftovers: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_manifest_only_wrapped_vsix() {
        let dir = temp_dir("manifest-only");
        let manifest = r#"<PackageManifest xmlns="http://schemas.microsoft.com/developer/vsx-schema/2011">
  <Metadata><Identity Id="solo" Version="3.0.0" Publisher="acme" /></Metadata>
</PackageManifest>"#;
        let vsix = dir.join("solo.vsix");
        make_zip(
            &vsix,
            &[
                ("extension.vsixmanifest", manifest),
                ("extension/main.js", "solo"),
            ],
        );
        let installed = install_vsix(&vsix, &dir.join("extensions")).unwrap();
        assert_eq!(installed.id, "acme.solo");
        assert_eq!(installed.version, "3.0.0");
        assert!(installed.dir.join("extension.vsixmanifest").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
