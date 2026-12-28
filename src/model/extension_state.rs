//! Per-user and per-workspace extension enable/disable state.
//!
//! Global state lives in `<config>/extensions.json`; workspace overrides live
//! in `<workspace>/.bucode/extensions.json`. Both are small JSON objects:
//!
//! ```json
//! { "disabled": ["publisher.extension"], "enabled": ["other.extension"] }
//! ```
//!
//! The workspace `enabled` list overrides a global disable for that workspace;
//! workspace `disabled` always wins.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::settings::parse_jsonc;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtensionState {
    /// Extension ids disabled globally (lowercase).
    pub global_disabled: BTreeSet<String>,
    /// Extension ids disabled for this workspace (lowercase).
    pub workspace_disabled: BTreeSet<String>,
    /// Extension ids explicitly enabled for this workspace, overriding a
    /// global disable (lowercase).
    pub workspace_enabled: BTreeSet<String>,
}

pub fn global_state_path(config: &Path) -> PathBuf {
    config.join("extensions.json")
}

pub fn workspace_state_path(root: &Path) -> PathBuf {
    root.join(".bucode").join("extensions.json")
}

fn read_set(value: Option<&Value>, key: &str) -> BTreeSet<String> {
    value
        .and_then(|v| v.get(key))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn read_state(path: &Path) -> Value {
    super::read_text_file_limited(path, super::MAX_WORKSPACE_TEXT_BYTES)
        .ok()
        .and_then(|text| parse_jsonc(&text).ok())
        .unwrap_or_else(|| Value::Object(Map::new()))
}

/// Refuse to write through a symlink or other non-regular file; workspace
/// extension state lives in a repository-controlled path.
fn ensure_regular_or_missing(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "{}: refusing symlinked extension state file",
            path.display()
        )),
        Ok(meta) if !meta.file_type().is_file() => Err(format!(
            "{}: extension state path is not a regular file",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn ensure_workspace_state_dir(root: &Path) -> Result<(), String> {
    let dir = root.join(".bucode");
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "{}: refusing symlinked workspace state directory",
            dir.display()
        )),
        Ok(meta) if !meta.file_type().is_dir() => Err(format!(
            "{}: workspace extension state path is not a directory",
            dir.display()
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", dir.display())),
    }
}

fn write_state(path: &Path, disabled: &BTreeSet<String>, enabled: &BTreeSet<String>) -> Result<(), String> {
    ensure_regular_or_missing(path)?;
    let mut obj = Map::new();
    obj.insert(
        "disabled".to_string(),
        Value::Array(disabled.iter().cloned().map(Value::String).collect()),
    );
    if !enabled.is_empty() {
        obj.insert(
            "enabled".to_string(),
            Value::Array(enabled.iter().cloned().map(Value::String).collect()),
        );
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let pretty =
        serde_json::to_string_pretty(&Value::Object(obj)).map_err(|e| e.to_string())?;
    crate::services::persist::write_atomic(path, &format!("{pretty}\n"))
        .map_err(|e| format!("{}: {e}", path.display()))
}

impl ExtensionState {
    pub fn load(config: &Path, root: Option<&Path>) -> Self {
        let global = read_state(&global_state_path(config));
        let mut state = ExtensionState {
            global_disabled: read_set(Some(&global), "disabled"),
            ..Default::default()
        };
        if let Some(root) = root {
            let ws = read_state(&workspace_state_path(root));
            state.workspace_disabled = read_set(Some(&ws), "disabled");
            state.workspace_enabled = read_set(Some(&ws), "enabled");
        }
        state
    }

    pub fn save_global(&self, config: &Path) -> Result<(), String> {
        write_state(
            &global_state_path(config),
            &self.global_disabled,
            &BTreeSet::new(),
        )
    }

    pub fn save_workspace(&self, root: &Path) -> Result<(), String> {
        ensure_workspace_state_dir(root)?;
        write_state(
            &workspace_state_path(root),
            &self.workspace_disabled,
            &self.workspace_enabled,
        )
    }

    pub fn is_globally_disabled(&self, id: &str) -> bool {
        self.global_disabled.contains(&id.to_ascii_lowercase())
    }

    pub fn is_workspace_overridden(&self, id: &str) -> bool {
        let key = id.to_ascii_lowercase();
        self.workspace_disabled.contains(&key) || self.workspace_enabled.contains(&key)
    }

    /// Effective enabled/disabled state for a workspace.
    pub fn is_disabled(&self, id: &str) -> bool {
        let key = id.to_ascii_lowercase();
        if self.workspace_disabled.contains(&key) {
            true
        } else if self.workspace_enabled.contains(&key) {
            false
        } else {
            self.global_disabled.contains(&key)
        }
    }

    /// Ids to pass to the extension host as disabled.
    pub fn effective_disabled_ids(&self) -> Vec<String> {
        let mut all: BTreeSet<String> = self.global_disabled.clone();
        all.extend(self.workspace_disabled.iter().cloned());
        all.into_iter()
            .filter(|id| self.is_disabled(id))
            .collect()
    }

    pub fn toggle_global(&mut self, id: &str) {
        let key = id.trim().to_ascii_lowercase();
        if key.is_empty() {
            return;
        }
        if !self.global_disabled.remove(&key) {
            self.global_disabled.insert(key);
        }
    }

    pub fn toggle_workspace(&mut self, id: &str) {
        let key = id.trim().to_ascii_lowercase();
        if key.is_empty() {
            return;
        }
        if self.is_disabled(&key) {
            self.workspace_disabled.remove(&key);
            self.workspace_enabled.insert(key);
        } else {
            self.workspace_enabled.remove(&key);
            self.workspace_disabled.insert(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "bucode-extstate-{}-{}-{}",
            name,
            std::process::id(),
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn global_and_workspace_toggles_persist_and_override() {
        let config = temp_dir("cfg");
        let root = temp_dir("ws");
        let mut state = ExtensionState::load(&config, Some(&root));
        assert!(!state.is_disabled("acme.tools"));

        state.toggle_global("acme.tools");
        state.save_global(&config).unwrap();
        let loaded = ExtensionState::load(&config, Some(&root));
        assert!(loaded.is_disabled("acme.tools"));
        assert_eq!(loaded.effective_disabled_ids(), vec!["acme.tools".to_string()]);

        // Workspace override enables it only in this workspace.
        state.toggle_workspace("acme.tools");
        state.save_workspace(&root).unwrap();
        let loaded = ExtensionState::load(&config, Some(&root));
        assert!(!loaded.is_disabled("acme.tools"));
        assert!(loaded.effective_disabled_ids().is_empty());
        assert!(loaded.is_globally_disabled("acme.tools"));
        assert!(loaded.is_workspace_overridden("acme.tools"));

        // Fresh workspace still sees the global disable.
        let other = temp_dir("ws2");
        let other_state = ExtensionState::load(&config, Some(&other));
        assert!(other_state.is_disabled("acme.tools"));

        // Workspace disable works without a global disable.
        let mut state2 = ExtensionState::load(&config, Some(&other));
        state2.toggle_workspace("acme.other");
        state2.save_workspace(&other).unwrap();
        let loaded = ExtensionState::load(&config, Some(&other));
        assert!(loaded.is_disabled("acme.other"));
        assert_eq!(
            loaded.effective_disabled_ids(),
            vec!["acme.other".to_string(), "acme.tools".to_string()]
        );

        let _ = std::fs::remove_dir_all(&config);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[cfg(unix)]
    #[test]
    fn workspace_state_refuses_symlinks_and_symlinked_directory() {
        use std::os::unix::fs::symlink;

        let root = temp_dir("ws-symlink");
        let outside = temp_dir("outside");
        let victim = outside.join("victim.json");
        std::fs::write(&victim, "sentinel").unwrap();
        std::fs::create_dir_all(root.join(".bucode")).unwrap();
        symlink(&victim, root.join(".bucode/extensions.json")).unwrap();

        let mut state = ExtensionState::load(&outside, Some(&root));
        state.toggle_workspace("acme.tools");
        assert!(state.save_workspace(&root).is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "sentinel");

        // A symlinked `.bucode` directory is rejected too.
        let root2 = temp_dir("ws-symlink-dir");
        let link_target = temp_dir("link-target");
        std::fs::create_dir_all(&link_target).unwrap();
        symlink(&link_target, root2.join(".bucode")).unwrap();
        let mut state2 = ExtensionState::load(&outside, Some(&root2));
        state2.toggle_workspace("acme.tools");
        assert!(state2.save_workspace(&root2).is_err());
        assert!(!Path::new(&link_target).join("extensions.json").exists());

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&root2);
        let _ = std::fs::remove_dir_all(&link_target);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
