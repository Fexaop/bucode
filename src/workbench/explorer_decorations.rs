//! Explorer file decorations derived from Source Control status and
//! diagnostics (LSP and task problem matchers).
//!
//! The decoration snapshot is rebuilt only when git status or diagnostics
//! change, then looked up per row in O(1) during rendering.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::model::git::{self, GitStatus};
use crate::services::lsp::Diagnostic;

use super::Workbench;

/// Visual colour family for an Explorer row decoration. The CSS classes are
/// shared with the Source Control panel's status letters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecorationColor {
    Error,
    Warning,
    Modified,
    Added,
    Deleted,
    Renamed,
    Conflict,
    Untracked,
}

impl DecorationColor {
    pub fn css_class(self) -> &'static str {
        match self {
            Self::Error => "dec-error",
            Self::Warning => "dec-warning",
            Self::Modified => "dec-m",
            Self::Added => "dec-a",
            Self::Deleted => "dec-d",
            Self::Renamed => "dec-r",
            Self::Conflict => "dec-u",
            Self::Untracked => "dec-q",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExplorerDecoration {
    pub color: DecorationColor,
    pub badge: Option<String>,
    pub tooltip: String,
}

/// Precomputed decorations for every decorated path and its ancestor folders.
#[derive(Clone, Debug, Default)]
pub struct ExplorerDecorations {
    entries: HashMap<PathBuf, ExplorerDecoration>,
}

impl ExplorerDecorations {
    pub fn get(&self, path: &Path) -> Option<&ExplorerDecoration> {
        self.entries.get(path)
    }

    pub fn build(
        root: &Path,
        git_status: &GitStatus,
        diagnostics: &HashMap<PathBuf, Vec<Diagnostic>>,
        task_diagnostics: &HashMap<PathBuf, Vec<Diagnostic>>,
    ) -> Self {
        let mut out = Self::default();
        let mut git_direct: HashMap<PathBuf, char> = HashMap::new();
        let mut git_folders: HashMap<PathBuf, char> = HashMap::new();
        let mut diag_counts: HashMap<PathBuf, (usize, usize)> = HashMap::new();

        if git_status.is_repo {
            for changes in [
                &git_status.conflicts,
                &git_status.staged,
                &git_status.unstaged,
            ] {
                for change in changes {
                    let full = git::resolve_workspace_path(root, &change.path);
                    let full = normalize_path(root, &full);
                    if !full.starts_with(root) {
                        continue;
                    }
                    merge_git_status(&mut git_direct, &full, change.status);
                    add_git_ancestors(root, &mut git_folders, &full, change.status);
                }
            }
        }

        for (path, list) in diagnostics.iter().chain(task_diagnostics.iter()) {
            let mut errors = 0usize;
            let mut warnings = 0usize;
            for diagnostic in list {
                if diagnostic.is_error() {
                    errors += 1;
                } else if diagnostic.is_warning() {
                    warnings += 1;
                }
            }
            if errors == 0 && warnings == 0 {
                continue;
            }
            let full = normalize_path(root, path);
            if !full.starts_with(root) {
                continue;
            }
            let entry = diag_counts.entry(full.clone()).or_insert((0, 0));
            entry.0 += errors;
            entry.1 += warnings;
            add_diag_ancestors(root, &mut diag_counts, &full, errors, warnings);
        }

        // Git file and folder decorations first; diagnostics take precedence
        // when a path has both problems and working-tree changes.
        for (path, status) in git_direct {
            let label = git_status_letter(status);
            out.entries.insert(
                path,
                ExplorerDecoration {
                    color: git_status_color(status),
                    badge: Some(label.to_string()),
                    tooltip: git_status_tooltip(status),
                },
            );
        }
        for (path, status) in git_folders {
            let color = git_status_color(status);
            out.entries.entry(path).or_insert(ExplorerDecoration {
                color,
                badge: None,
                tooltip: format!("Contains {}", git_status_tooltip(status).to_lowercase()),
            });
        }
        for (path, (errors, warnings)) in diag_counts {
            let (color, badge, tooltip) = diagnostic_decoration(errors, warnings);
            out.entries.insert(
                path,
                ExplorerDecoration {
                    color,
                    badge,
                    tooltip,
                },
            );
        }
        out
    }
}

fn normalize_path(root: &Path, path: &Path) -> PathBuf {
    if path.starts_with(root) {
        return path.to_path_buf();
    }
    match path.canonicalize() {
        Ok(canonical) if canonical.starts_with(root) => canonical,
        _ => path.to_path_buf(),
    }
}

fn merge_git_status(map: &mut HashMap<PathBuf, char>, path: &Path, status: char) {
    match map.get(path) {
        Some(existing) if git_status_priority(*existing) >= git_status_priority(status) => {}
        _ => {
            map.insert(path.to_path_buf(), status);
        }
    }
}

fn add_git_ancestors(
    root: &Path,
    map: &mut HashMap<PathBuf, char>,
    path: &Path,
    status: char,
) {
    let mut current = path.parent();
    while let Some(parent) = current {
        if !parent.starts_with(root) || parent == root {
            break;
        }
        merge_git_status(map, parent, status);
        current = parent.parent();
    }
}

fn add_diag_ancestors(
    root: &Path,
    map: &mut HashMap<PathBuf, (usize, usize)>,
    path: &Path,
    errors: usize,
    warnings: usize,
) {
    let mut current = path.parent();
    while let Some(parent) = current {
        if !parent.starts_with(root) || parent == root {
            break;
        }
        let entry = map
            .entry(parent.to_path_buf())
            .or_insert((0, 0));
        entry.0 += errors;
        entry.1 += warnings;
        current = parent.parent();
    }
}

fn git_status_priority(status: char) -> u8 {
    match status {
        'U' => 8,
        'D' => 7,
        'R' => 6,
        'A' => 5,
        'M' => 4,
        'C' => 3,
        '?' => 2,
        _ => 1,
    }
}

fn git_status_letter(status: char) -> char {
    match status {
        '?' => 'U',
        'U' => '!',
        other => other,
    }
}

fn git_status_color(status: char) -> DecorationColor {
    match status {
        'U' => DecorationColor::Conflict,
        'D' => DecorationColor::Deleted,
        'R' | 'C' => DecorationColor::Renamed,
        'A' => DecorationColor::Added,
        '?' => DecorationColor::Untracked,
        _ => DecorationColor::Modified,
    }
}

fn git_status_tooltip(status: char) -> String {
    match status {
        'M' => "Modified",
        'A' => "Added",
        'D' => "Deleted",
        'R' => "Renamed",
        'C' => "Copied",
        'U' => "Conflicted",
        '?' => "Untracked",
        _ => "Changed",
    }
    .to_string()
}

fn format_badge_count(count: usize) -> String {
    if count > 99 {
        "99+".to_string()
    } else {
        count.to_string()
    }
}

fn diagnostic_decoration(errors: usize, warnings: usize) -> (DecorationColor, Option<String>, String) {
    if errors > 0 {
        let mut tooltip = format!(
            "{errors} {}",
            if errors == 1 { "error" } else { "errors" }
        );
        if warnings > 0 {
            tooltip.push_str(&format!(
                ", {warnings} {}",
                if warnings == 1 { "warning" } else { "warnings" }
            ));
        }
        (
            DecorationColor::Error,
            Some(format_badge_count(errors)),
            tooltip,
        )
    } else {
        let tooltip = format!(
            "{warnings} {}",
            if warnings == 1 { "warning" } else { "warnings" }
        );
        (
            DecorationColor::Warning,
            Some(format_badge_count(warnings)),
            tooltip,
        )
    }
}

impl Workbench {
    /// Cached Explorer decoration snapshot, rebuilt only when git status or
    /// diagnostics change. `Rc` keeps the snapshot alive across the row loop
    /// without cloning the maps.
    pub(super) fn explorer_decorations(&mut self) -> std::rc::Rc<ExplorerDecorations> {
        let root = self.workspace.root.clone();
        let git_rev = self.git_status_revision;
        let diag_rev = self.diagnostics_cache_revision();
        if let Some((cached_git, cached_diag, cached_root, cached)) =
            self.explorer_decorations_cache.borrow().as_ref()
        {
            if *cached_git == git_rev
                && *cached_diag == diag_rev
                && cached_root == &root
            {
                return cached.clone();
            }
        }
        let decorations = match &root {
            Some(root) => std::rc::Rc::new(ExplorerDecorations::build(
                root,
                &self.git_status,
                &self.diagnostics,
                &self.task_diagnostics,
            )),
            None => std::rc::Rc::new(ExplorerDecorations::default()),
        };
        *self.explorer_decorations_cache.borrow_mut() =
            Some((git_rev, diag_rev, root, decorations.clone()));
        decorations
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::lsp::{LspPosition, LspRange};

    fn diag(severity: u8) -> Diagnostic {
        Diagnostic {
            range: LspRange {
                start: LspPosition {
                    line: 0,
                    character: 0,
                },
                end: LspPosition {
                    line: 0,
                    character: 1,
                },
            },
            severity: Some(severity),
            code: None,
            source: None,
            message: "problem".to_string(),
            tags: None,
        }
    }

    fn git_change(path: &str, status: char) -> git::GitChange {
        git::GitChange {
            path: PathBuf::from(path),
            orig_path: None,
            status,
        }
    }

    #[test]
    fn builds_git_file_and_folder_decorations() {
        let root = Path::new("/ws").to_path_buf();
        let status = GitStatus {
            is_repo: true,
            staged: vec![git_change("src/lib.rs", 'M')],
            unstaged: vec![
                git_change("src/new.rs", '?'),
                git_change("README.md", 'D'),
            ],
            conflicts: vec![git_change("src/conflict.rs", 'U')],
            ..Default::default()
        };
        let decorations = ExplorerDecorations::build(
            &root,
            &status,
            &HashMap::new(),
            &HashMap::new(),
        );
        let lib = decorations.get(Path::new("/ws/src/lib.rs")).unwrap();
        assert_eq!(lib.color, DecorationColor::Modified);
        assert_eq!(lib.badge.as_deref(), Some("M"));
        let untracked = decorations.get(Path::new("/ws/src/new.rs")).unwrap();
        assert_eq!(untracked.color, DecorationColor::Untracked);
        assert_eq!(untracked.badge.as_deref(), Some("U"));
        let deleted = decorations.get(Path::new("/ws/README.md")).unwrap();
        assert_eq!(deleted.color, DecorationColor::Deleted);
        assert_eq!(deleted.badge.as_deref(), Some("D"));
        let conflict = decorations.get(Path::new("/ws/src/conflict.rs")).unwrap();
        assert_eq!(conflict.color, DecorationColor::Conflict);
        assert_eq!(conflict.badge.as_deref(), Some("!"));
        // Folder colour uses the highest-priority child status and carries no
        // SCM badge.
        let src = decorations.get(Path::new("/ws/src")).unwrap();
        assert_eq!(src.color, DecorationColor::Conflict);
        assert_eq!(src.badge, None);
        assert_eq!(decorations.get(&root), None);
    }

    #[test]
    fn diagnostics_override_git_and_propagate_counts_to_folders() {
        let root = Path::new("/ws").to_path_buf();
        let status = GitStatus {
            is_repo: true,
            unstaged: vec![git_change("src/a.rs", 'M')],
            ..Default::default()
        };
        let mut diagnostics = HashMap::new();
        diagnostics.insert(
            PathBuf::from("/ws/src/a.rs"),
            vec![diag(1), diag(2), diag(2)],
        );
        let mut task = HashMap::new();
        task.insert(PathBuf::from("/ws/src/b.rs"), vec![diag(2)]);
        let decorations = ExplorerDecorations::build(&root, &status, &diagnostics, &task);
        let a = decorations.get(Path::new("/ws/src/a.rs")).unwrap();
        assert_eq!(a.color, DecorationColor::Error);
        assert_eq!(a.badge.as_deref(), Some("1"));
        assert_eq!(a.tooltip, "1 error, 2 warnings");
        let b = decorations.get(Path::new("/ws/src/b.rs")).unwrap();
        assert_eq!(b.color, DecorationColor::Warning);
        assert_eq!(b.badge.as_deref(), Some("1"));
        let src = decorations.get(Path::new("/ws/src")).unwrap();
        assert_eq!(src.color, DecorationColor::Error);
        assert_eq!(src.badge.as_deref(), Some("1"));
        assert_eq!(src.tooltip, "1 error, 3 warnings");
    }
}
