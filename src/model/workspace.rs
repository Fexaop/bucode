//! Workspace: the opened folder, a lazily-loaded file tree and a flat file
//! index for quick open and search.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use fancy_regex::Regex;
use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};

use super::document::{is_word_boundary, is_word_boundary_bytes, preserve_case_replace};

pub const IGNORED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".venv",
    "venv",
    "__pycache__",
    ".cache",
    ".idea",
    ".vscode",
];

#[derive(Clone, Debug)]
pub struct TreeNode {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    /// `None` until a directory is expanded and listed.
    pub children: Option<Vec<TreeNode>>,
}

/// `explorer.sortOrder`: how sibling entries in the Explorer tree are ordered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ExplorerSortOrder {
    /// Names; folders before files.
    #[default]
    Default,
    /// Names; files interwoven with folders.
    Mixed,
    /// Names; files before folders.
    FilesFirst,
    /// Folders by name first, then files grouped by extension and name.
    Type,
    /// Folders and files by modified time descending (folders before files).
    Modified,
    /// Names with folders first and nested files before other files.
    FoldersNestsFiles,
}

impl ExplorerSortOrder {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "default" => Some(Self::Default),
            "mixed" => Some(Self::Mixed),
            "filesFirst" => Some(Self::FilesFirst),
            "type" => Some(Self::Type),
            "modified" => Some(Self::Modified),
            "foldersNestsFiles" => Some(Self::FoldersNestsFiles),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Mixed => "mixed",
            Self::FilesFirst => "filesFirst",
            Self::Type => "type",
            Self::Modified => "modified",
            Self::FoldersNestsFiles => "foldersNestsFiles",
        }
    }

    /// Cycle order used by the Settings editor row.
    pub fn next(self) -> Self {
        match self {
            Self::Default => Self::Mixed,
            Self::Mixed => Self::FilesFirst,
            Self::FilesFirst => Self::Type,
            Self::Type => Self::Modified,
            Self::Modified => Self::FoldersNestsFiles,
            Self::FoldersNestsFiles => Self::Default,
        }
    }
}

/// `explorer.sortOrderLexicographicOptions`: name comparison for the tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ExplorerLexicographicOrder {
    /// Mixed case, case-insensitive alphabetical with a raw tie-break.
    #[default]
    Default,
    /// Uppercase names grouped before lowercase names.
    Upper,
    /// Lowercase names grouped before uppercase names.
    Lower,
    /// Raw Unicode code-point order.
    Unicode,
}

impl ExplorerLexicographicOrder {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "default" => Some(Self::Default),
            "upper" => Some(Self::Upper),
            "lower" => Some(Self::Lower),
            "unicode" => Some(Self::Unicode),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Upper => "upper",
            Self::Lower => "lower",
            Self::Unicode => "unicode",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Default => Self::Upper,
            Self::Upper => Self::Lower,
            Self::Lower => Self::Unicode,
            Self::Unicode => Self::Default,
        }
    }
}

/// Explorer tree sorting settings applied when directories are listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExplorerSortOptions {
    pub order: ExplorerSortOrder,
    pub lexicographic: ExplorerLexicographicOrder,
    pub reverse: bool,
}

impl Default for ExplorerSortOptions {
    fn default() -> Self {
        Self {
            order: ExplorerSortOrder::Default,
            lexicographic: ExplorerLexicographicOrder::Default,
            reverse: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct TreeRow {
    /// Filesystem path represented by the row (top folder for compact rows).
    pub path: PathBuf,
    /// Path toggled by expand/collapse (deepest folder in a compact chain).
    pub toggle_path: PathBuf,
    pub name: String,
    pub depth: usize,
    pub is_dir: bool,
    pub expanded: bool,
}

#[derive(Debug)]
pub struct Workspace {
    pub root: Option<PathBuf>,
    pub root_name: String,
    pub tree: Option<TreeNode>,
    pub expanded: HashSet<PathBuf>,
    pub selected: Option<PathBuf>,
    pub file_index: Vec<PathBuf>,
    /// Bumped whenever `file_index` is rebuilt so UI caches can reuse an
    /// `Arc` snapshot without hashing or cloning all paths every search.
    pub file_index_generation: u64,
    pub git_branch: Option<String>,
    /// Extra exclude globs (`files.exclude` settings).
    pub excludes: Vec<String>,
    /// Cached flattened tree rows, invalidated by tree/expand mutations.
    rows_cache: std::cell::RefCell<Option<std::rc::Rc<Vec<TreeRow>>>>,
    /// Compiled exclude matcher rebuilt alongside `excludes`.
    exclude_matcher: ExcludeMatcher,
    /// `explorer.sortOrder` / lexicographic / reverse settings.
    sort_options: ExplorerSortOptions,
    /// `explorer.compactFolders`: collapse single-child folder chains.
    compact_folders: bool,
}

impl Default for Workspace {
    fn default() -> Self {
        Self {
            root: None,
            root_name: String::new(),
            tree: None,
            expanded: HashSet::new(),
            selected: None,
            file_index: Vec::new(),
            file_index_generation: 0,
            git_branch: None,
            excludes: Vec::new(),
            rows_cache: std::cell::RefCell::new(None),
            exclude_matcher: ExcludeMatcher::default(),
            sort_options: ExplorerSortOptions::default(),
            compact_folders: false,
        }
    }
}

impl Workspace {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open(&mut self, root: PathBuf) -> std::io::Result<()> {
        self.open_inner(root, None)
    }

    /// Open `root` with `excludes` as its `files.exclude` globs in one pass.
    ///
    /// Startup settings are known before the folder is opened; using this
    /// instead of `open` + `set_excludes` + `reload` avoids listing the tree
    /// and walking the file index twice. On error no workspace state
    /// (including `excludes`) is modified.
    pub fn open_with_excludes(
        &mut self,
        root: PathBuf,
        excludes: &[String],
    ) -> std::io::Result<()> {
        self.open_inner(root, Some(excludes))
    }

    fn open_inner(
        &mut self,
        root: PathBuf,
        excludes: Option<&[String]>,
    ) -> std::io::Result<()> {
        let root = root.canonicalize().unwrap_or(root);
        if !root.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("not a directory: {}", root.display()),
            ));
        }
        if let Some(excludes) = excludes {
            self.excludes.clear();
            self.excludes.extend_from_slice(excludes);
        }
        self.root = Some(root.clone());
        self.root_name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| root.display().to_string());
        self.expanded.clear();
        self.expanded.insert(root.clone());
        self.selected = None;
        self.rows_cache.get_mut().take();
        self.exclude_matcher = ExcludeMatcher::from_patterns(&self.excludes);
        let opts = TreeListOptions {
            sort: self.sort_options,
            compact: self.compact_folders,
        };
        let children = list_dir_in(&root, &root, &self.exclude_matcher, opts);
        self.tree = Some(TreeNode {
            name: self.root_name.clone(),
            path: root.clone(),
            is_dir: true,
            children: Some(children),
        });
        let file_index = collect_files_in(&root, 50_000, &self.exclude_matcher);
        self.file_index = file_index;
        self.file_index_generation = self.file_index_generation.wrapping_add(1);
        self.git_branch = read_git_branch(&root);
        Ok(())
    }

    /// Close the open folder while keeping configured exclude globs so they
    /// still apply to the file index and any folder opened later.
    pub fn close(&mut self) {
        self.root = None;
        self.root_name.clear();
        self.tree = None;
        self.expanded.clear();
        self.selected = None;
        self.file_index.clear();
        self.file_index_generation = self.file_index_generation.wrapping_add(1);
        self.git_branch = None;
        self.rows_cache.get_mut().take();
    }

    /// Replace the exclude globs; returns true when they changed.
    pub fn set_excludes(&mut self, patterns: &[String]) -> bool {
        if self.excludes == patterns {
            return false;
        }
        self.excludes = patterns.to_vec();
        self.exclude_matcher = ExcludeMatcher::from_patterns(&self.excludes);
        self.rows_cache.get_mut().take();
        true
    }

    /// Apply `explorer.sortOrder`/lexicographic/reverse settings, reloading
    /// an open workspace so already-listed directories pick up the new order.
    pub fn set_sort_options(&mut self, options: ExplorerSortOptions) -> bool {
        if self.sort_options == options {
            return false;
        }
        self.sort_options = options;
        self.rows_cache.get_mut().take();
        if self.root.is_some() {
            self.reload();
        }
        true
    }

    /// Apply `explorer.compactFolders`, reloading so single-child chains are
    /// resolved or discarded.
    pub fn set_compact_folders(&mut self, enabled: bool) -> bool {
        if self.compact_folders == enabled {
            return false;
        }
        self.compact_folders = enabled;
        self.rows_cache.get_mut().take();
        if self.root.is_some() {
            self.reload();
        }
        true
    }

    /// Expand or collapse a directory row, loading its children on demand.
    pub fn toggle_dir(&mut self, path: &Path) {
        let is_dir = path.is_dir();
        if !is_dir {
            return;
        }
        if self.expanded.contains(path) {
            self.expanded.remove(path);
            self.rows_cache.get_mut().take();
            return;
        }
        self.ensure_children(path);
        self.expanded.insert(path.to_path_buf());
        self.rows_cache.get_mut().take();
    }

    pub fn expand(&mut self, path: &Path) {
        if path.is_dir() {
            self.ensure_children(path);
            self.expanded.insert(path.to_path_buf());
            self.rows_cache.get_mut().take();
        }
    }

    fn ensure_children(&mut self, path: &Path) {
        let root = self.root.clone();
        if let Some(node) = find_node_mut(self.tree.as_mut(), path) {
            if node.children.is_none() {
                let root = root.as_deref().unwrap_or(path);
                let opts = TreeListOptions {
                    sort: self.sort_options,
                    compact: self.compact_folders,
                };
                node.children = Some(list_dir_in(root, path, &self.exclude_matcher, opts));
            }
        } else if let Some(root) = root {
            // Path outside the loaded tree (e.g. revealed from search)
            if path.starts_with(&root) {
                let mut chain = Vec::new();
                let mut cur = path.to_path_buf();
                while cur != root {
                    chain.push(cur.clone());
                    if !cur.pop() {
                        break;
                    }
                }
                chain.reverse();
                for dir in chain {
                    if let Some(node) = find_node_mut(self.tree.as_mut(), &dir) {
                        if node.children.is_none() {
                            let opts = TreeListOptions {
                                sort: self.sort_options,
                                compact: self.compact_folders,
                            };
                            node.children =
                                Some(list_dir_in(&root, &dir, &self.exclude_matcher, opts));
                        }
                    }
                    self.expanded.insert(dir);
                }
            }
        }
    }

    /// Reveal a file in the tree: expand its ancestors and select it.
    pub fn reveal(&mut self, path: &Path) {
        if let Some(parent) = path.parent() {
            self.expand(parent);
            // expand() walks the chain for paths inside the root
        }
        self.selected = Some(path.to_path_buf());
    }

    /// Flattened visible rows of the tree, depth-first. Returns a cheap shared
    /// handle to a cached vector so per-frame renders don't rebuild the tree.
    pub fn rows_shared(&self) -> std::rc::Rc<Vec<TreeRow>> {
        if let Some(cached) = self.rows_cache.borrow().as_ref() {
            return cached.clone();
        }
        let mut out = Vec::new();
        if let Some(tree) = &self.tree {
            push_rows(
                tree,
                0,
                &self.expanded,
                self.compact_folders,
                &mut out,
            );
        }
        let rows = std::rc::Rc::new(out);
        *self.rows_cache.borrow_mut() = Some(rows.clone());
        rows
    }

    /// Flattened visible rows of the tree, depth-first.
    pub fn rows(&self) -> Vec<TreeRow> {
        self.rows_shared().as_ref().clone()
    }

    pub fn reload(&mut self) {
        if let Some(root) = self.root.clone() {
            let expanded: Vec<PathBuf> = self.expanded.iter().cloned().collect();
            let selected = self.selected.clone();
            let _ = self.open(root);
            self.expanded.clear();
            for p in expanded {
                self.expand(&p);
            }
            self.selected = selected;
        }
    }

    /// Collapse every expanded folder except the workspace root.
    pub fn collapse_all(&mut self) {
        self.expanded.clear();
        if let Some(root) = &self.root {
            self.expanded.insert(root.clone());
        }
        self.rows_cache.get_mut().take();
    }

    fn workspace_root(&self) -> std::io::Result<&Path> {
        self.root.as_deref().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no workspace folder is open",
            )
        })
    }

    /// Resolve a directory inside the workspace for a new child entry.
    fn resolve_parent(&self, parent: &Path) -> std::io::Result<PathBuf> {
        let root = self.workspace_root()?;
        let parent = parent.canonicalize()?;
        if !parent.starts_with(root) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "path is outside the workspace",
            ));
        }
        let meta = std::fs::symlink_metadata(&parent)?;
        if !meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotADirectory,
                "parent is not a directory",
            ));
        }
        Ok(parent)
    }

    /// Resolve an existing entry inside the workspace without following a
    /// symlink at the final component.
    fn resolve_existing(&self, path: &Path) -> std::io::Result<PathBuf> {
        let root = self.workspace_root()?;
        let name = path.file_name().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cannot modify the workspace root",
            )
        })?;
        let parent = path.parent().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid workspace path",
            )
        })?;
        let parent = self.resolve_parent(parent)?;
        let resolved = parent.join(name);
        if resolved == root {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cannot modify the workspace root",
            ));
        }
        Ok(resolved)
    }

    /// Create an empty file under `parent` inside the workspace.
    pub fn create_file(&self, parent: &Path, name: &str) -> std::io::Result<PathBuf> {
        validate_entry_name(name)?;
        let parent = self.resolve_parent(parent)?;
        let path = parent.join(name);
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        Ok(path)
    }

    /// Create a directory under `parent` inside the workspace.
    pub fn create_dir(&self, parent: &Path, name: &str) -> std::io::Result<PathBuf> {
        validate_entry_name(name)?;
        let parent = self.resolve_parent(parent)?;
        let path = parent.join(name);
        std::fs::create_dir(&path)?;
        Ok(path)
    }

    /// Rename an existing file or directory inside the workspace without
    /// overwriting an existing sibling entry.
    pub fn rename_entry(&self, path: &Path, new_name: &str) -> std::io::Result<PathBuf> {
        validate_entry_name(new_name)?;
        let source = self.resolve_existing(path)?;
        let parent = source.parent().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid workspace path")
        })?;
        // Ensure the entry still exists and is not the root.
        std::fs::symlink_metadata(&source)?;
        if source.file_name().and_then(|n| n.to_str()) == Some(new_name) {
            return Ok(source);
        }
        let destination = parent.join(new_name);
        if std::fs::symlink_metadata(&destination).is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("an entry named {new_name:?} already exists"),
            ));
        }
        std::fs::rename(&source, &destination)?;
        Ok(destination)
    }

    /// Delete a file, symlink, or directory tree inside the workspace. The
    /// workspace root itself cannot be deleted.
    pub fn delete_entry(&self, path: &Path) -> std::io::Result<()> {
        let target = self.resolve_existing(path)?;
        let meta = std::fs::symlink_metadata(&target)?;
        if meta.file_type().is_dir() {
            std::fs::remove_dir_all(&target)
        } else {
            std::fs::remove_file(&target)
        }
    }

    /// Resolve a not-yet-existing destination entry inside the workspace.
    fn resolve_destination(&self, destination: &Path) -> std::io::Result<PathBuf> {
        let root = self.workspace_root()?;
        let name = destination
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "invalid file or folder name",
                )
            })?;
        validate_entry_name(name)?;
        let parent = destination.parent().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid workspace path",
            )
        })?;
        let parent = self.resolve_parent(parent)?;
        let resolved = parent.join(name);
        if resolved == root {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cannot modify the workspace root",
            ));
        }
        Ok(resolved)
    }

    /// Compute a paste destination for `source` inside `target_dir`. With
    /// `IncrementalNaming::Simple`/`Smart` an existing sibling is skipped using
    /// VS Code's incremental naming; `Disabled` refuses to overwrite silently.
    pub fn paste_destination(
        &self,
        source: &Path,
        target_dir: &Path,
        mode: IncrementalNaming,
    ) -> std::io::Result<PathBuf> {
        let source = self.resolve_existing(source)?;
        let is_dir = std::fs::symlink_metadata(&source)?.file_type().is_dir();
        let target = self.resolve_parent(target_dir)?;
        if is_dir && target.starts_with(&source) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cannot paste a folder into itself",
            ));
        }
        let name = source
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "invalid file or folder name",
                )
            })?
            .to_string();
        let mut candidate_name = name.clone();
        let mut candidate = target.join(&candidate_name);
        if mode == IncrementalNaming::Disabled {
            if std::fs::symlink_metadata(&candidate).is_ok() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("an entry named {candidate_name:?} already exists"),
                ));
            }
        } else {
            while std::fs::symlink_metadata(&candidate).is_ok() {
                candidate_name = increment_file_name(&candidate_name, is_dir, mode);
                candidate = target.join(&candidate_name);
            }
        }
        Ok(candidate)
    }

    /// Copy a file, symlink, or directory tree to a new path inside the
    /// workspace without overwriting an existing entry.
    pub fn copy_entry(&self, source: &Path, destination: &Path) -> std::io::Result<PathBuf> {
        self.copy_entry_with_overwrite(source, destination, false)
    }

    /// Copy a file, symlink, or directory tree to a path inside the workspace,
    /// optionally replacing an existing destination (VS Code's Duplicate
    /// overwrite confirmation).
    pub fn copy_entry_with_overwrite(
        &self,
        source: &Path,
        destination: &Path,
        overwrite: bool,
    ) -> std::io::Result<PathBuf> {
        let source = self.resolve_existing(source)?;
        let destination = self.resolve_destination(destination)?;
        copy_path_with_overwrite(&source, &destination, overwrite)
    }

    /// Move a file, symlink, or directory tree to a new path inside the
    /// workspace without overwriting an existing entry. Falls back to a copy
    /// plus remove when source and destination are on different filesystems.
    pub fn move_entry(&self, source: &Path, destination: &Path) -> std::io::Result<PathBuf> {
        let source = self.resolve_existing(source)?;
        let destination = self.resolve_destination(destination)?;
        move_path(&source, &destination)
    }
}

/// Copy a resolved file, symlink, or directory tree to a destination path,
/// optionally replacing an existing entry. Shared by workspace-scoped copy and
/// external active-file Duplicate.
pub fn copy_path_with_overwrite(
    source: &Path,
    destination: &Path,
    overwrite: bool,
) -> std::io::Result<PathBuf> {
    if source == destination {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "source and destination are the same entry",
        ));
    }
    let source_meta = std::fs::symlink_metadata(source)?;
    if source_meta.file_type().is_dir() && destination.starts_with(source) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cannot copy a folder into itself",
        ));
    }
    if let Ok(existing) = std::fs::symlink_metadata(destination) {
        if !overwrite {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!(
                    "an entry named {:?} already exists",
                    destination
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("")
                ),
            ));
        }
        if existing.file_type().is_dir() {
            std::fs::remove_dir_all(destination)?;
        } else {
            std::fs::remove_file(destination)?;
        }
    }
    if let Err(err) = copy_entry_inner(source, destination) {
        if let Ok(meta) = std::fs::symlink_metadata(destination) {
            if meta.file_type().is_dir() {
                let _ = std::fs::remove_dir_all(destination);
            } else {
                let _ = std::fs::remove_file(destination);
            }
        }
        return Err(err);
    }
    Ok(destination.to_path_buf())
}

/// Move a resolved file, symlink, or directory tree to a destination path
/// without overwriting an existing entry. Falls back to a copy plus remove
/// when source and destination are on different filesystems.
pub fn move_path(source: &Path, destination: &Path) -> std::io::Result<PathBuf> {
    if source == destination {
        return Ok(destination.to_path_buf());
    }
    let source_meta = std::fs::symlink_metadata(source)?;
    if source_meta.file_type().is_dir() && destination.starts_with(source) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cannot move a folder into itself",
        ));
    }
    if std::fs::symlink_metadata(destination).is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "an entry named {:?} already exists",
                destination
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("")
            ),
        ));
    }
    match std::fs::rename(source, destination) {
        Ok(()) => Ok(destination.to_path_buf()),
        Err(err) if err.kind() == std::io::ErrorKind::CrossesDevices => {
            if let Err(err) = copy_entry_inner(source, destination) {
                if let Ok(meta) = std::fs::symlink_metadata(destination) {
                    if meta.file_type().is_dir() {
                        let _ = std::fs::remove_dir_all(destination);
                    } else {
                        let _ = std::fs::remove_file(destination);
                    }
                }
                return Err(err);
            }
            let remove = if source_meta.file_type().is_dir() {
                std::fs::remove_dir_all(source)
            } else {
                std::fs::remove_file(source)
            };
            match remove {
                Ok(()) => Ok(destination.to_path_buf()),
                Err(err) => {
                    // Roll back the copy when the source could not be removed
                    // so a failed move does not leave two copies.
                    if destination.is_dir() {
                        let _ = std::fs::remove_dir_all(destination);
                    } else {
                        let _ = std::fs::remove_file(destination);
                    }
                    Err(err)
                }
            }
        }
        Err(err) => Err(err),
    }
}

/// Strategy used when pasting a conflicting file or folder name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IncrementalNaming {
    Simple,
    Smart,
    Disabled,
}

impl IncrementalNaming {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "simple" => Some(Self::Simple),
            "smart" => Some(Self::Smart),
            "disabled" => Some(Self::Disabled),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Simple => "simple",
            Self::Smart => "smart",
            Self::Disabled => "disabled",
        }
    }
}

impl Default for IncrementalNaming {
    fn default() -> Self {
        Self::Simple
    }
}

const MAX_SAFE_SMALL_INTEGER: u64 = 9_007_199_254_740_991;

fn file_extension(name: &str) -> &str {
    match name.rfind('.') {
        Some(idx) if idx > 0 => &name[idx..],
        _ => "",
    }
}

fn trailing_digits_split(name: &str) -> (&str, &str) {
    let bytes = name.as_bytes();
    let mut start = bytes.len();
    while start > 0 && bytes[start - 1].is_ascii_digit() {
        start -= 1;
    }
    (&name[..start], &name[start..])
}

fn leading_digits_split(name: &str) -> (&str, &str) {
    let bytes = name.as_bytes();
    let mut end = 0;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    (&name[..end], &name[end..])
}

/// Increment a decimal run the way JavaScript's `padStart(originalLength, '0')`
/// does, or return `None` past the max-safe-integer limit so callers can use
/// VS Code's fallback suffix.
fn bump_padded(digits: &str) -> Option<String> {
    let number = digits.parse::<u64>().ok()?;
    if number >= MAX_SAFE_SMALL_INTEGER {
        return None;
    }
    let next = (number + 1).to_string();
    if next.len() < digits.len() {
        Some(format!("{}{next}", "0".repeat(digits.len() - next.len())))
    } else {
        Some(next)
    }
}

struct SmartNameRegexes {
    suffix_file: regex::Regex,
    prefix_file: regex::Regex,
    prefix_no_name: regex::Regex,
}

fn smart_name_regexes() -> &'static SmartNameRegexes {
    static REGEXES: OnceLock<SmartNameRegexes> = OnceLock::new();
    REGEXES.get_or_init(|| SmartNameRegexes {
        suffix_file: regex::Regex::new(r"^(.*[._-])([0-9]+)(\..*)$").unwrap(),
        prefix_file: regex::Regex::new(r"^([0-9]+)([._-].*)(\..*)$").unwrap(),
        prefix_no_name: regex::Regex::new(r"^([0-9]+)(\..*)$").unwrap(),
    })
}

/// Port of VS Code's `incrementFileName`: produce the next duplicate name for
/// a colliding paste target using either `"simple"` (`name copy`, `name copy 2`)
/// or `"smart"` (`file.1.txt`, `file.2.txt`, numeric prefix/suffix handling).
pub fn increment_file_name(name: &str, is_folder: bool, mode: IncrementalNaming) -> String {
    match mode {
        IncrementalNaming::Disabled => name.to_string(),
        IncrementalNaming::Simple => {
            let ext = if is_folder { "" } else { file_extension(name) };
            let prefix = &name[..name.len() - ext.len()];
            let split = prefix.rfind(" copy").and_then(|idx| {
                if idx == 0 {
                    return None;
                }
                let rest = &prefix[idx + " copy".len()..];
                if rest.is_empty() {
                    Some((&prefix[..idx + " copy".len()], None))
                } else {
                    let digits = rest.strip_prefix(' ')?;
                    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                        Some((&prefix[..idx + " copy".len()], Some(digits)))
                    } else {
                        None
                    }
                }
            });
            if let Some((base, number)) = split {
                let value = number
                    .and_then(|digits| digits.parse::<u64>().ok())
                    .unwrap_or(1);
                let next = if value == 0 {
                    base.to_string()
                } else if value < MAX_SAFE_SMALL_INTEGER {
                    format!("{base} {}", value + 1)
                } else {
                    format!("{base}{} copy", number.map(|d| format!(" {d}")).unwrap_or_default())
                };
                return format!("{next}{ext}");
            }
            format!("{prefix} copy{ext}")
        }
        IncrementalNaming::Smart => {
            let regexes = smart_name_regexes();
            if !is_folder {
                if let Some(caps) = regexes.suffix_file.captures(name) {
                    let g1 = caps.get(1).map_or("", |m| m.as_str());
                    let g2 = caps.get(2).map_or("", |m| m.as_str());
                    let g3 = caps.get(3).map_or("", |m| m.as_str());
                    let bumped = bump_padded(g2).unwrap_or_else(|| format!("{g2}.1"));
                    return format!("{g1}{bumped}{g3}");
                }
                if let Some(caps) = regexes.prefix_file.captures(name) {
                    let g1 = caps.get(1).map_or("", |m| m.as_str());
                    let g2 = caps.get(2).map_or("", |m| m.as_str());
                    let g3 = caps.get(3).map_or("", |m| m.as_str());
                    return match bump_padded(g1) {
                        Some(next) => format!("{next}{g2}{g3}"),
                        None => format!("{g1}{g2}.1{g3}"),
                    };
                }
                if let Some(caps) = regexes.prefix_no_name.captures(name) {
                    let g1 = caps.get(1).map_or("", |m| m.as_str());
                    let g2 = caps.get(2).map_or("", |m| m.as_str());
                    return match bump_padded(g1) {
                        Some(next) => format!("{next}{g2}"),
                        None => format!("{g1}.1{g2}"),
                    };
                }
                if let Some(dot) = name.rfind('.') {
                    return format!("{}.1{}", &name[..dot], &name[dot..]);
                }
                let (prefix, digits) = trailing_digits_split(name);
                if !digits.is_empty() {
                    return match bump_padded(digits) {
                        Some(next) => format!("{prefix}{next}"),
                        None => format!("{prefix}{digits}.1"),
                    };
                }
                // No dot and no trailing number: append 1.
                return format!("{name}1");
            }
            let (prefix, digits) = trailing_digits_split(name);
            if !digits.is_empty() {
                return match bump_padded(digits) {
                    Some(next) => format!("{prefix}{next}"),
                    None => format!("{prefix}{digits}.1"),
                };
            }
            let (digits, rest) = leading_digits_split(name);
            if !digits.is_empty() {
                return match bump_padded(digits) {
                    Some(next) => format!("{next}{rest}"),
                    None => format!("{digits}{rest}.1"),
                };
            }
            format!("{name}.1")
        }
    }
}

fn copy_entry_inner(source: &Path, destination: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(source)?;
    let file_type = meta.file_type();
    if file_type.is_symlink() {
        let target = std::fs::read_link(source)?;
        return copy_symlink(source, &target, destination);
    }
    if file_type.is_dir() {
        std::fs::create_dir(destination)?;
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            copy_entry_inner(&entry.path(), &destination.join(entry.file_name()))?;
        }
        std::fs::set_permissions(destination, meta.permissions())?;
        return Ok(());
    }
    if file_type.is_file() {
        let mut input = File::open(source)?;
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(destination)?;
        std::io::copy(&mut input, &mut output)?;
        output.set_permissions(meta.permissions())?;
        return Ok(());
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "unsupported file type",
    ))
}

#[cfg(unix)]
fn copy_symlink(_source: &Path, target: &Path, destination: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, destination)
}

#[cfg(windows)]
fn copy_symlink(source: &Path, target: &Path, destination: &Path) -> std::io::Result<()> {
    let is_dir = std::fs::metadata(source).map(|meta| meta.is_dir()).unwrap_or(false);
    if is_dir {
        std::os::windows::fs::symlink_dir(target, destination)
    } else {
        std::os::windows::fs::symlink_file(target, destination)
    }
}

#[cfg(not(any(unix, windows)))]
fn copy_symlink(_source: &Path, _target: &Path, _destination: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "copying symlinks is not supported on this platform",
    ))
}

/// Validate a single file or folder name entered in the Explorer.
pub fn validate_entry_name(name: &str) -> std::io::Result<()> {
    let invalid = name.is_empty()
        || name.trim().is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', '\0']);
    if invalid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid file or folder name",
        ));
    }
    Ok(())
}

/// Parse a relative file path entered for File: Duplicate or File: Rename into
/// its validated path components. Rejects absolute paths, Windows drive
/// prefixes, `.`/`..` and invalid entry names, accepting `/` or `\`
/// separators like VS Code's input box.
pub fn parse_relative_entry_path(raw: &str) -> Result<Vec<String>, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("A file path must be provided.");
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err("The file path must be relative.");
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return Err("The file path must be relative.");
    }
    let mut parts = Vec::new();
    for part in trimmed.split(['/', '\\']) {
        validate_entry_name(part)
            .map_err(|_| "The name is not valid as a file or folder name.")?;
        parts.push(part.to_string());
    }
    Ok(parts)
}

fn push_rows(
    node: &TreeNode,
    depth: usize,
    expanded: &HashSet<PathBuf>,
    compact: bool,
    out: &mut Vec<TreeRow>,
) {
    if depth > 0 {
        let mut label = node.name.clone();
        let mut leaf = node;
        if compact && node.is_dir {
            while let Some(children) = leaf.children.as_ref() {
                if children.len() == 1 && children[0].is_dir {
                    leaf = &children[0];
                    label.push('/');
                    label.push_str(&leaf.name);
                } else {
                    break;
                }
            }
        }
        let is_expanded = leaf.is_dir && expanded.contains(&leaf.path);
        out.push(TreeRow {
            path: node.path.clone(),
            toggle_path: leaf.path.clone(),
            name: label,
            depth: depth - 1,
            is_dir: node.is_dir,
            expanded: is_expanded,
        });
        if leaf.is_dir && is_expanded {
            if let Some(children) = &leaf.children {
                for c in children {
                    push_rows(c, depth + 1, expanded, compact, out);
                }
            }
        }
    } else if node.is_dir && expanded.contains(&node.path) {
        if let Some(children) = &node.children {
            for c in children {
                push_rows(c, depth + 1, expanded, compact, out);
            }
        }
    }
}

fn find_node_mut<'a>(tree: Option<&'a mut TreeNode>, path: &Path) -> Option<&'a mut TreeNode> {
    let node = tree?;
    if node.path == path {
        return Some(node);
    }
    if let Some(children) = &mut node.children {
        for child in children.iter_mut() {
            if let Some(found) = find_node_mut(Some(child), path) {
                return Some(found);
            }
        }
    }
    None
}

pub fn is_ignored_name(name: &str) -> bool {
    IGNORED_DIRS.contains(&name) || (name.starts_with('.') && name != ".env.example")
}

/// Build a workspace glob with the historical matching semantics: matching is
/// case-sensitive, `*`/`?` may cross `/`, and backslashes are literal. Braces
/// and character classes use globset syntax.
fn workspace_glob(pattern: &str) -> Option<Glob> {
    GlobBuilder::new(pattern)
        .case_insensitive(false)
        .literal_separator(false)
        .backslash_escape(false)
        .empty_alternates(true)
        .allow_unclosed_class(true)
        .build()
        .ok()
}

fn add_workspace_glob(builder: &mut GlobSetBuilder, pattern: &str) {
    if let Some(glob) = workspace_glob(pattern) {
        builder.add(glob);
    }
}

fn build_glob_set(builder: GlobSetBuilder) -> GlobSet {
    builder.build().unwrap_or_else(|_| GlobSet::empty())
}

/// Glob matcher supporting `*`, `**`, `?`, `{a,b}` alternation and character
/// classes. Invalid patterns match nothing.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    match workspace_glob(pattern) {
        Some(glob) => glob.compile_matcher().is_match(text),
        None => false,
    }
}

/// Compiled exclude globs, split by whether they match file names or paths
/// relative to the workspace root.
#[derive(Clone, Debug, Default)]
struct ExcludeMatcher {
    names: GlobSet,
    paths: GlobSet,
}

impl ExcludeMatcher {
    fn from_patterns(patterns: &[String]) -> Self {
        let mut names = GlobSetBuilder::new();
        let mut paths = GlobSetBuilder::new();
        for raw in patterns {
            let pat = raw.trim();
            if pat.is_empty() {
                continue;
            }
            let (recursive, rest) = match pat.strip_prefix("**/") {
                Some(rest) => (true, rest),
                None => (false, pat),
            };
            if rest.is_empty() {
                continue;
            }
            if rest.ends_with('/') {
                let base = rest.trim_end_matches('/');
                if !base.is_empty() {
                    let qualified = if recursive {
                        format!("**/{base}")
                    } else {
                        base.to_string()
                    };
                    add_workspace_glob(&mut paths, &qualified);
                    add_workspace_glob(&mut paths, &format!("{qualified}/**"));
                }
                continue;
            }
            if rest.contains('/') {
                let full = if recursive {
                    format!("**/{rest}")
                } else {
                    rest.to_string()
                };
                add_workspace_glob(&mut paths, &full);
                let mut trimmed = full.as_str();
                while let Some(next) = trimmed.strip_suffix("/**") {
                    trimmed = next;
                    if !trimmed.is_empty() {
                        add_workspace_glob(&mut paths, trimmed);
                    }
                }
            } else {
                add_workspace_glob(&mut names, rest);
            }
        }
        Self {
            names: build_glob_set(names),
            paths: build_glob_set(paths),
        }
    }

    fn is_empty(&self) -> bool {
        self.names.is_empty() && self.paths.is_empty()
    }

    fn has_path_patterns(&self) -> bool {
        !self.paths.is_empty()
    }

    fn is_excluded(&self, name: &str, rel: &str) -> bool {
        self.names.is_match(name) || self.paths.is_match(rel)
    }
}

/// Does an exclude glob match this entry? Patterns without `/` match the file
/// name; patterns with `/` (or a `**/` prefix) match the relative path.
pub fn is_excluded(name: &str, rel: &str, excludes: &[String]) -> bool {
    if excludes.is_empty() {
        return false;
    }
    ExcludeMatcher::from_patterns(excludes).is_excluded(name, rel)
}

fn cmp_names_ci(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ai = a.chars().flat_map(char::to_lowercase);
    let mut bi = b.chars().flat_map(char::to_lowercase);
    loop {
        match (ai.next(), bi.next()) {
            (Some(x), Some(y)) => match x.cmp(&y) {
                std::cmp::Ordering::Equal => {}
                other => return other,
            },
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (None, None) => break,
        }
    }
    a.cmp(b)
}

pub fn list_dir(dir: &Path) -> Vec<TreeNode> {
    list_dir_ex(dir, &[])
}

pub fn list_dir_ex(dir: &Path, excludes: &[String]) -> Vec<TreeNode> {
    let matcher = ExcludeMatcher::from_patterns(excludes);
    list_dir_in(
        dir,
        dir,
        &matcher,
        TreeListOptions {
            sort: ExplorerSortOptions::default(),
            compact: false,
        },
    )
}

#[derive(Clone, Copy)]
struct TreeListOptions {
    sort: ExplorerSortOptions,
    compact: bool,
}

struct ListedEntry {
    node: TreeNode,
    modified: Option<SystemTime>,
}

/// List a directory, matching path-style exclude patterns against paths
/// relative to `root`.
fn list_dir_in(
    root: &Path,
    dir: &Path,
    excludes: &ExcludeMatcher,
    opts: TreeListOptions,
) -> Vec<TreeNode> {
    let mut nodes = list_dir_raw(root, dir, excludes, opts.sort);
    if opts.compact {
        for node in &mut nodes {
            if node.is_dir {
                compact_single_folder_chain(root, node, excludes, opts);
            }
        }
    }
    nodes
}

/// Resolve a folder's children only when it forms a single-child folder
/// chain that compact rendering can collapse. Keeps other directories lazy.
fn compact_single_folder_chain(
    root: &Path,
    node: &mut TreeNode,
    excludes: &ExcludeMatcher,
    opts: TreeListOptions,
) {
    let children = list_dir_raw(root, &node.path, excludes, opts.sort);
    if children.len() == 1 && children[0].is_dir {
        let mut only = children.into_iter().next().unwrap();
        compact_single_folder_chain(root, &mut only, excludes, opts);
        node.children = Some(vec![only]);
    }
}

fn list_dir_raw(
    root: &Path,
    dir: &Path,
    excludes: &ExcludeMatcher,
    sort: ExplorerSortOptions,
) -> Vec<TreeNode> {
    // Refuse to list a directory that is itself a symlink (e.g. a tree path
    // replaced after it was listed), which could escape the workspace.
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_dir() => {}
        _ => return Vec::new(),
    }
    let mut entries: Vec<ListedEntry> = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let wants_modified = sort.order == ExplorerSortOrder::Modified;
    let has_excludes = !excludes.is_empty();
    let path_excludes = excludes.has_path_patterns();
    for entry in rd.flatten() {
        let name_os = entry.file_name();
        let name = name_os.to_string_lossy();
        if is_ignored_name(&name) {
            continue;
        }
        // Name-only excludes are decided before allocating the entry path.
        if has_excludes && !path_excludes && excludes.names.is_match(&*name) {
            continue;
        }
        let path = entry.path();
        if has_excludes && path_excludes {
            // Borrow UTF-8 relative paths as `Cow` instead of allocating a
            // String for every entry while filtering.
            let rel_cow = path
                .strip_prefix(root)
                .ok()
                .map(|p| p.to_string_lossy());
            let rel = rel_cow.as_deref().unwrap_or(name.as_ref());
            if excludes.is_excluded(&name, rel) {
                continue;
            }
        }
        let Ok(ft) = entry.file_type() else { continue };
        // Use the non-following file type: skip symlinks so the tree cannot
        // expose or expand paths outside the workspace root.
        if !ft.is_dir() && !ft.is_file() {
            continue;
        }
        let is_dir = ft.is_dir();
        let modified = if wants_modified {
            entry.metadata().ok().and_then(|m| m.modified().ok())
        } else {
            None
        };
        entries.push(ListedEntry {
            node: TreeNode {
                name: name.into_owned(),
                path,
                is_dir,
                children: None,
            },
            modified,
        });
    }
    entries.sort_by(|a, b| compare_entries(a, b, sort));
    entries.into_iter().map(|entry| entry.node).collect()
}

fn compare_names(a: &str, b: &str, lex: ExplorerLexicographicOrder) -> std::cmp::Ordering {
    match lex {
        ExplorerLexicographicOrder::Default => cmp_names_ci(a, b),
        ExplorerLexicographicOrder::Unicode => a.cmp(b),
        ExplorerLexicographicOrder::Upper => {
            let a_lower = a.chars().next().is_some_and(|c| c.is_lowercase());
            let b_lower = b.chars().next().is_some_and(|c| c.is_lowercase());
            a_lower
                .cmp(&b_lower)
                .then_with(|| cmp_names_ci(a, b))
                .then_with(|| a.cmp(b))
        }
        ExplorerLexicographicOrder::Lower => {
            let a_upper = a.chars().next().is_some_and(|c| c.is_uppercase());
            let b_upper = b.chars().next().is_some_and(|c| c.is_uppercase());
            a_upper
                .cmp(&b_upper)
                .then_with(|| cmp_names_ci(a, b))
                .then_with(|| a.cmp(b))
        }
    }
}

fn compare_entries(
    a: &ListedEntry,
    b: &ListedEntry,
    sort: ExplorerSortOptions,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let dirs_first = || b.node.is_dir.cmp(&a.node.is_dir);
    let group = match sort.order {
        ExplorerSortOrder::Mixed => Ordering::Equal,
        ExplorerSortOrder::FilesFirst => a.node.is_dir.cmp(&b.node.is_dir),
        ExplorerSortOrder::Default
        | ExplorerSortOrder::Type
        | ExplorerSortOrder::Modified
        | ExplorerSortOrder::FoldersNestsFiles => dirs_first(),
    };
    if group != Ordering::Equal {
        return group;
    }
    let primary = match sort.order {
        ExplorerSortOrder::Modified => b.modified.cmp(&a.modified),
        ExplorerSortOrder::Type if !a.node.is_dir && !b.node.is_dir => {
            let ea = file_extension(&a.node.name).to_lowercase();
            let eb = file_extension(&b.node.name).to_lowercase();
            ea.cmp(&eb)
                .then_with(|| compare_names(&a.node.name, &b.node.name, sort.lexicographic))
        }
        _ => Ordering::Equal,
    };
    if primary != Ordering::Equal {
        return if sort.reverse {
            primary.reverse()
        } else {
            primary
        };
    }
    let by_name = compare_names(&a.node.name, &b.node.name, sort.lexicographic);
    if sort.reverse {
        by_name.reverse()
    } else {
        by_name
    }
}

pub fn collect_files(root: &Path, limit: usize) -> Vec<PathBuf> {
    collect_files_ex(root, limit, &[])
}

pub fn collect_files_ex(root: &Path, limit: usize, excludes: &[String]) -> Vec<PathBuf> {
    let matcher = ExcludeMatcher::from_patterns(excludes);
    collect_files_in(root, limit, &matcher)
}

fn collect_files_in(root: &Path, limit: usize, excludes: &ExcludeMatcher) -> Vec<PathBuf> {
    if limit == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let has_excludes = !excludes.is_empty();
    let path_excludes = excludes.has_path_patterns();
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        // Store each file name alongside its entry so it is allocated once
        // instead of once as a sort key and again in the traversal loop.
        let mut entries: Vec<_> = rd
            .flatten()
            .map(|entry| {
                let name = entry.file_name();
                (name, entry)
            })
            .collect();
        // Names within a directory are unique, so an unstable sort keeps the
        // exact deterministic traversal order used when `limit` truncates.
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let stack_start = stack.len();
        for (name_os, entry) in entries {
            let name = name_os.to_string_lossy();
            if is_ignored_name(&name) {
                continue;
            }
            if has_excludes && !path_excludes && excludes.names.is_match(&*name) {
                continue;
            }
            let path = entry.path();
            if has_excludes && path_excludes {
                let rel_cow = path
                    .strip_prefix(root)
                    .ok()
                    .map(|p| p.to_string_lossy());
                let rel = rel_cow.as_deref().unwrap_or(name.as_ref());
                if excludes.is_excluded(&name, rel) {
                    continue;
                }
            }
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                out.push(path);
                if out.len() >= limit {
                    out.sort_unstable();
                    return out;
                }
            }
        }
        // Push dirs in reverse so the first alphabetical directory is popped
        // first, while files were collected in ascending order above.
        stack[stack_start..].reverse();
    }
    out.sort_unstable();
    out
}

/// Read the current branch (or short commit hash for a detached HEAD).
/// Supports `.git` directories, gitdir pointer files (worktrees/submodules),
/// and workspace folders opened below the repository root.
pub fn read_git_branch(root: &Path) -> Option<String> {
    const MAX_GIT_META_BYTES: u64 = 64 * 1024;
    let mut dir = root;
    let git_dir = loop {
        let dot_git = dir.join(".git");
        match std::fs::metadata(&dot_git) {
            Ok(meta) if meta.is_dir() => break dot_git,
            Ok(meta) if meta.is_file() => {
                let text =
                    super::read_text_file_limited(&dot_git, MAX_GIT_META_BYTES).ok()?;
                let target = text.lines().find_map(|line| {
                    line.trim().strip_prefix("gitdir:").map(str::trim)
                })?;
                if target.is_empty() {
                    return None;
                }
                let target = Path::new(target);
                break if target.is_absolute() {
                    target.to_path_buf()
                } else {
                    dir.join(target)
                };
            }
            _ => {}
        }
        dir = dir.parent()?;
    };
    let head = git_dir.join("HEAD");
    let text = super::read_text_file_limited(&head, MAX_GIT_META_BYTES).ok()?;
    let line = text.lines().next()?.trim();
    if let Some(rest) = line.strip_prefix("ref: refs/heads/") {
        Some(rest.to_string())
    } else if line.len() >= 7 {
        Some(line.chars().take(7).collect())
    } else {
        None
    }
}

/// Walks the workspace for a text query; returns (path, line, col, preview).
#[derive(Clone, Debug)]
pub struct SearchHit {
    pub path: PathBuf,
    pub line: usize,
    pub col: usize,
    pub preview: String,
}

pub fn search_text(root: &Path, query: &str, limit: usize) -> Vec<SearchHit> {
    search_text_ex(root, query, limit, &[])
}

pub fn search_text_ex(
    root: &Path,
    query: &str,
    limit: usize,
    excludes: &[String],
) -> Vec<SearchHit> {
    search_text_options(root, query, limit, excludes, false, false)
}

/// Search with options: case sensitivity and whole-word matching. Returns
/// every match on a line (up to a per-file cap), with the cursor column
/// measured against the original line.
fn is_blank_query(query: &str) -> bool {
    query.is_empty() || query.chars().all(char::is_whitespace)
}

/// Find non-overlapping case-insensitive matches of `needle_lower` (which
/// must already be lowercased) in `hay`, returning byte ranges into the
/// original `hay`. Unicode case mapping can change byte lengths, so offsets in
/// the lowercased string cannot be used directly on the original.
fn find_case_insensitive_matches(hay: &str, needle_lower: &str) -> Vec<(usize, usize)> {
    if needle_lower.is_empty() {
        return Vec::new();
    }
    let mut lower = String::with_capacity(hay.len());
    // (byte offset in lower, byte offset in original) for each original char
    // start, plus a final sentinel at the end.
    let mut bounds: Vec<(usize, usize)> = Vec::new();
    for (orig_byte, ch) in hay.char_indices() {
        bounds.push((lower.len(), orig_byte));
        for lc in ch.to_lowercase() {
            lower.push(lc);
        }
    }
    bounds.push((lower.len(), hay.len()));
    let orig_start = |pos: usize| -> usize {
        let idx = bounds.partition_point(|(lower_pos, _)| *lower_pos <= pos);
        bounds[idx.saturating_sub(1)].1
    };
    let orig_end = |pos: usize| -> usize {
        let idx = bounds.partition_point(|(lower_pos, _)| *lower_pos < pos);
        bounds
            .get(idx)
            .map(|(_, orig)| *orig)
            .unwrap_or(hay.len())
    };
    let mut matches = Vec::new();
    let mut from = 0usize;
    while from < lower.len() {
        let Some(rel) = lower[from..].find(needle_lower) else {
            break;
        };
        let lstart = from + rel;
        let lend = lstart + needle_lower.len();
        let start = orig_start(lstart);
        let end = orig_end(lend).max(start);
        matches.push((start, end));
        from = lend;
    }
    matches
}

pub fn search_text_options(
    root: &Path,
    query: &str,
    limit: usize,
    excludes: &[String],
    case_sensitive: bool,
    whole_word: bool,
) -> Vec<SearchHit> {
    if is_blank_query(query) || limit == 0 {
        return Vec::new();
    }
    let files = collect_files_ex(root, 20_000, excludes);
    search_text_in_files(
        root,
        &files,
        query,
        limit,
        excludes,
        case_sensitive,
        whole_word,
    )
}

/// Options for a workspace text search.
#[derive(Clone, Debug, Default)]
pub struct SearchOptions {
    pub case_sensitive: bool,
    pub whole_word: bool,
    /// Treat the query as a regular expression (`fancy-regex` syntax).
    pub regex: bool,
    /// Comma-separated or pre-split include globs (relative paths/file names).
    pub include: Vec<String>,
    /// Additional exclude globs applied on top of workspace excludes.
    pub exclude: Vec<String>,
}

/// Compiled include globs for workspace search: basename patterns match the
/// file name, path patterns match the workspace-relative path, and literal
/// patterns also include everything below a matching directory.
#[derive(Clone, Debug, Default)]
struct IncludeMatcher {
    names: GlobSet,
    paths: GlobSet,
}

impl IncludeMatcher {
    fn from_patterns(patterns: &[String]) -> Self {
        let mut names = GlobSetBuilder::new();
        let mut paths = GlobSetBuilder::new();
        for raw in patterns {
            let pat = raw.trim().trim_start_matches("./");
            if pat.is_empty() {
                continue;
            }
            let (recursive, norm) = match pat.strip_prefix("**/") {
                Some(norm) => (true, norm),
                None => (false, pat),
            };
            if norm.is_empty() {
                continue;
            }
            let qualify = |pattern: &str| -> String {
                if recursive {
                    format!("**/{pattern}")
                } else {
                    pattern.to_string()
                }
            };
            if norm.ends_with('/') {
                let base = norm.trim_end_matches('/');
                if !base.is_empty() {
                    add_workspace_glob(&mut paths, &qualify(&format!("{base}/**")));
                }
                continue;
            }
            let has_wildcards = norm.contains('*') || norm.contains('?');
            if has_wildcards {
                if norm.contains('/') {
                    let full = qualify(norm);
                    add_workspace_glob(&mut paths, &full);
                    let mut trimmed = full.as_str();
                    while let Some(next) = trimmed.strip_suffix("/**") {
                        trimmed = next;
                        if !trimmed.is_empty() {
                            add_workspace_glob(&mut paths, trimmed);
                        }
                    }
                } else {
                    add_workspace_glob(&mut names, norm);
                }
            } else {
                add_workspace_glob(&mut names, norm);
                let full = qualify(norm);
                add_workspace_glob(&mut paths, &full);
                add_workspace_glob(&mut paths, &format!("{full}/**"));
            }
        }
        Self {
            names: build_glob_set(names),
            paths: build_glob_set(paths),
        }
    }

    fn is_match(&self, name: &str, rel: &str) -> bool {
        self.names.is_match(name) || self.paths.is_match(rel)
    }
}

/// Same as [`search_text_options`] but over a pre-collected file list (the
/// workbench reuses its cached workspace file index to avoid re-walking the
/// directory tree on every debounced query).
pub fn search_text_in_files(
    root: &Path,
    files: &[PathBuf],
    query: &str,
    limit: usize,
    excludes: &[String],
    case_sensitive: bool,
    whole_word: bool,
) -> Vec<SearchHit> {
    search_text_in_files_with_options(
        root,
        files,
        query,
        limit,
        excludes,
        &SearchOptions {
            case_sensitive,
            whole_word,
            ..Default::default()
        },
    )
    .unwrap_or_default()
}

const MAX_SEARCH_FILE_BYTES: u64 = 512 * 1024;

/// Compiled include/exclude matchers shared by workspace search and replace so
/// both apply exactly the same file filtering rules.
struct SearchFileFilter {
    include: Option<IncludeMatcher>,
    exclude: ExcludeMatcher,
    has_excludes: bool,
    need_name: bool,
    need_paths: bool,
}

impl SearchFileFilter {
    fn new(excludes: &[String], options: &SearchOptions) -> Self {
        let has_include_filter = options
            .include
            .iter()
            .any(|pattern| !pattern.trim().is_empty());
        let include = has_include_filter
            .then(|| IncludeMatcher::from_patterns(&options.include));
        let mut all_excludes: Vec<String> = excludes
            .iter()
            .map(|pattern| pattern.trim().to_string())
            .filter(|pattern| !pattern.is_empty())
            .collect();
        for pattern in &options.exclude {
            let trimmed = pattern.trim();
            if !trimmed.is_empty() && !all_excludes.iter().any(|existing| existing == trimmed) {
                all_excludes.push(trimmed.to_string());
            }
        }
        let exclude = ExcludeMatcher::from_patterns(&all_excludes);
        let has_excludes = !exclude.is_empty();
        let need_names = include
            .as_ref()
            .is_some_and(|matcher| !matcher.names.is_empty())
            || (has_excludes && !exclude.names.is_empty());
        let need_paths = include
            .as_ref()
            .is_some_and(|matcher| !matcher.paths.is_empty())
            || (has_excludes && exclude.has_path_patterns());
        // Basename filters need the name; a relative fallback also needs it
        // when a path is not under root.
        Self {
            include,
            exclude,
            has_excludes,
            need_name: need_names || need_paths,
            need_paths,
        }
    }

    fn accepts(&self, root: &Path, path: &Path) -> bool {
        let name = if self.need_name {
            path.file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_else(|| Cow::Borrowed(""))
        } else {
            Cow::Borrowed("")
        };
        let rel_owned = if self.need_paths {
            path.strip_prefix(root)
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        } else {
            None
        };
        let rel = rel_owned.as_deref().unwrap_or(name.as_ref());
        if let Some(matcher) = &self.include {
            if !matcher.is_match(name.as_ref(), rel) {
                return false;
            }
        }
        if self.has_excludes && self.exclude.is_excluded(name.as_ref(), rel) {
            return false;
        }
        true
    }
}

/// Search a pre-collected file list with regex, whole-word/case options and
/// include/exclude glob filters. Invalid regular expressions return an error.
pub fn search_text_in_files_with_options(
    root: &Path,
    files: &[PathBuf],
    query: &str,
    limit: usize,
    excludes: &[String],
    options: &SearchOptions,
) -> Result<Vec<SearchHit>, String> {
    search_text_in_files_with_options_cancellable(
        root,
        files,
        query,
        limit,
        excludes,
        options,
        &|| false,
    )
}

/// Same as [`search_text_in_files_with_options`] but polls `cancelled`
/// between files so a superseded workspace search stops doing I/O promptly.
pub(crate) fn search_text_in_files_with_options_cancellable(
    root: &Path,
    files: &[PathBuf],
    query: &str,
    limit: usize,
    excludes: &[String],
    options: &SearchOptions,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<SearchHit>, String> {
    if is_blank_query(query) || limit == 0 || cancelled() {
        return Ok(Vec::new());
    }
    let regex = if options.regex {
        let pattern = if options.case_sensitive {
            query.to_string()
        } else {
            format!("(?i){query}")
        };
        Some(
            Regex::new(&pattern)
                .map_err(|error| format!("Invalid regular expression: {error}"))?,
        )
    } else {
        None
    };
    let filter = SearchFileFilter::new(excludes, options);
    let needle = if options.case_sensitive {
        query.to_string()
    } else {
        query.to_lowercase()
    };
    let finder = memchr::memmem::Finder::new(query.as_bytes());
    let ascii_query = query.is_ascii();
    let mut hits = Vec::new();
    for path in files {
        if hits.len() >= limit || cancelled() {
            break;
        }
        if !filter.accepts(root, path) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            continue;
        };
        // Skip symlinks and non-regular files, and bound the read so a file
        // that grows after the size check cannot trigger unbounded allocation.
        if !meta.file_type().is_file() || meta.len() > MAX_SEARCH_FILE_BYTES {
            continue;
        }
        let Ok(file) = std::fs::File::open(path) else {
            continue;
        };
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        if file
            .take(MAX_SEARCH_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() as u64 > MAX_SEARCH_FILE_BYTES
        {
            continue;
        }
        // skip binary files
        if bytes.iter().take(1024).any(|&b| b == 0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        for (li, line) in text.lines().enumerate() {
            if hits.len() >= limit {
                break;
            }
            let mut line_hits = 0usize;
            if let Some(regex) = &regex {
                for found in regex.find_iter(line).flatten() {
                    if found.end() <= found.start() {
                        continue;
                    }
                    if options.whole_word
                        && !is_word_boundary(line, found.start(), found.end())
                    {
                        continue;
                    }
                    let col = line
                        .get(..found.start())
                        .map(|prefix| prefix.chars().count())
                        .unwrap_or(0);
                    let preview = line.trim().chars().take(200).collect();
                    hits.push(SearchHit {
                        path: path.clone(),
                        line: li,
                        col,
                        preview,
                    });
                    line_hits += 1;
                    if hits.len() >= limit || line_hits >= 50 {
                        break;
                    }
                }
            } else if line.is_ascii() && ascii_query {
                let hay = line.as_bytes();
                let qbytes = query.as_bytes();
                let mut from = 0usize;
                while from <= hay.len() {
                    let (bstart, bend) = if options.case_sensitive {
                        let Some(rel) = finder.find(&hay[from..]) else {
                            break;
                        };
                        let start = from + rel;
                        let end = start + qbytes.len();
                        from = end.max(start + 1);
                        (start, end)
                    } else {
                        let first = qbytes[0].to_ascii_lowercase();
                        let upper = first.to_ascii_uppercase();
                        let found = if upper != first {
                            memchr::memchr2(first, upper, &hay[from..])
                        } else {
                            memchr::memchr(first, &hay[from..])
                        };
                        let Some(rel) = found else {
                            break;
                        };
                        let start = from + rel;
                        let end = start + qbytes.len();
                        if end > hay.len() {
                            from = start + 1;
                            continue;
                        }
                        if !hay[start..end].eq_ignore_ascii_case(qbytes) {
                            from = start + 1;
                            continue;
                        }
                        from = end.max(start + 1);
                        (start, end)
                    };
                    if options.whole_word && !is_word_boundary_bytes(hay, bstart, bend) {
                        continue;
                    }
                    let preview = line.trim().chars().take(200).collect();
                    hits.push(SearchHit {
                        path: path.clone(),
                        line: li,
                        col: bstart,
                        preview,
                    });
                    line_hits += 1;
                    if hits.len() >= limit || line_hits >= 50 {
                        break;
                    }
                }
            } else {
                let matches: Vec<(usize, usize)> = if options.case_sensitive {
                    let mut found = Vec::new();
                    let mut from = 0usize;
                    while from < line.len() {
                        let Some(rel) = line[from..].find(&needle) else {
                            break;
                        };
                        let start = from + rel;
                        let end = start + needle.len();
                        found.push((start, end));
                        from = end;
                    }
                    found
                } else {
                    find_case_insensitive_matches(line, &needle)
                };
                for (byte, end) in matches {
                    if options.whole_word && !is_word_boundary(line, byte, end) {
                        continue;
                    }
                    let col = line
                        .get(..byte)
                        .map(|prefix| prefix.chars().count())
                        .unwrap_or_else(|| line.chars().count());
                    let preview = line.trim().chars().take(200).collect();
                    hits.push(SearchHit {
                        path: path.clone(),
                        line: li,
                        col,
                        preview,
                    });
                    line_hits += 1;
                    if hits.len() >= limit || line_hits >= 50 {
                        break;
                    }
                }
            }
            if hits.len() >= limit {
                break;
            }
        }
    }
    Ok(hits)
}

/// Outcome of a workspace-wide replace operation.
#[derive(Clone, Debug, Default)]
pub struct ReplaceSummary {
    pub changed_files: Vec<PathBuf>,
    pub replacements: usize,
    pub errors: Vec<String>,
}

/// Replace every non-overlapping match in workspace files using the same
/// include/exclude, case, whole-word, and regex rules as workspace search.
/// Files are rewritten atomically while preserving their permissions.
pub fn replace_in_files_with_options(
    root: &Path,
    files: &[PathBuf],
    query: &str,
    replacement: &str,
    excludes: &[String],
    options: &SearchOptions,
    preserve_case: bool,
) -> Result<ReplaceSummary, String> {
    replace_in_files_with_options_cancellable(
        root,
        files,
        query,
        replacement,
        excludes,
        options,
        preserve_case,
        &|| false,
    )
}

/// Same as [`replace_in_files_with_options`] but polls `cancelled` between
/// files and lines so a superseded replace stops doing I/O promptly without
/// writing partially processed files.
pub(crate) fn replace_in_files_with_options_cancellable(
    root: &Path,
    files: &[PathBuf],
    query: &str,
    replacement: &str,
    excludes: &[String],
    options: &SearchOptions,
    preserve_case: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<ReplaceSummary, String> {
    let mut summary = ReplaceSummary::default();
    if is_blank_query(query) || cancelled() {
        return Ok(summary);
    }
    let regex = if options.regex {
        let pattern = if options.case_sensitive {
            query.to_string()
        } else {
            format!("(?i){query}")
        };
        Some(
            Regex::new(&pattern)
                .map_err(|error| format!("Invalid regular expression: {error}"))?,
        )
    } else {
        None
    };
    let needle_lower = if options.case_sensitive {
        query.to_string()
    } else {
        query.to_lowercase()
    };
    let filter = SearchFileFilter::new(excludes, options);
    for path in files {
        if cancelled() {
            break;
        }
        if !filter.accepts(root, path) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            continue;
        };
        // Skip symlinks and non-regular files, and bound the read so a file
        // that grows after the size check cannot trigger unbounded allocation.
        if !meta.file_type().is_file() || meta.len() > MAX_SEARCH_FILE_BYTES {
            continue;
        }
        let Ok(file) = std::fs::File::open(path) else {
            continue;
        };
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        if file
            .take(MAX_SEARCH_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() as u64 > MAX_SEARCH_FILE_BYTES
        {
            continue;
        }
        if bytes.iter().take(1024).any(|&b| b == 0) {
            continue;
        }
        // Replace only valid UTF-8 so lossy decoding can never corrupt a file.
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let mut out = String::with_capacity(text.len());
        let mut file_replacements = 0usize;
        let mut cancelled_file = false;
        for chunk in text.split_inclusive('\n') {
            if cancelled() {
                cancelled_file = true;
                break;
            }
            let (line, ending) = if let Some(body) = chunk.strip_suffix('\n') {
                match body.strip_suffix('\r') {
                    Some(stripped) => (stripped, "\r\n"),
                    None => (body, "\n"),
                }
            } else {
                (chunk, "")
            };
            match replace_line(
                line,
                query,
                &needle_lower,
                replacement,
                options,
                regex.as_ref(),
                preserve_case,
            ) {
                Some((replaced, count)) => {
                    out.push_str(&replaced);
                    out.push_str(ending);
                    file_replacements += count;
                }
                None => out.push_str(chunk),
            }
        }
        if cancelled_file {
            break;
        }
        if file_replacements == 0 {
            continue;
        }
        match write_atomic_preserving(path, &out, Some(meta.permissions())) {
            Ok(()) => {
                summary.changed_files.push(path.clone());
                summary.replacements += file_replacements;
            }
            Err(error) => summary.errors.push(format!(
                "{}: {error}",
                path.strip_prefix(root).unwrap_or(path).display()
            )),
        }
    }
    Ok(summary)
}

fn find_literal_matches(hay: &str, needle: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    if needle.is_empty() {
        return out;
    }
    let mut from = 0usize;
    while from <= hay.len() {
        let Some(rel) = hay[from..].find(needle) else {
            break;
        };
        let start = from + rel;
        let end = start + needle.len();
        out.push((start, end));
        from = end;
    }
    out
}

fn replace_line(
    line: &str,
    query: &str,
    needle_lower: &str,
    replacement: &str,
    options: &SearchOptions,
    regex: Option<&Regex>,
    preserve_case: bool,
) -> Option<(String, usize)> {
    let mut out = String::with_capacity(line.len());
    let mut last = 0usize;
    let mut count = 0usize;
    if let Some(regex) = regex {
        for caps in regex.captures_iter(line).flatten() {
            let Some(found) = caps.get(0) else { continue };
            let (start, end) = (found.start(), found.end());
            if end <= start || start < last {
                continue;
            }
            if options.whole_word && !is_word_boundary(line, start, end) {
                continue;
            }
            let mut expanded = String::new();
            caps.expand(replacement, &mut expanded);
            let expanded = if preserve_case {
                preserve_case_replace(found.as_str(), &expanded)
            } else {
                expanded
            };
            out.push_str(&line[last..start]);
            out.push_str(&expanded);
            last = end;
            count += 1;
        }
    } else {
        let ranges = if options.case_sensitive {
            find_literal_matches(line, query)
        } else {
            find_case_insensitive_matches(line, needle_lower)
        };
        for (start, end) in ranges {
            if options.whole_word && !is_word_boundary(line, start, end) {
                continue;
            }
            out.push_str(&line[last..start]);
            let matched = &line[start..end];
            if preserve_case {
                out.push_str(&preserve_case_replace(matched, replacement));
            } else {
                out.push_str(replacement);
            }
            last = end;
            count += 1;
        }
    }
    if count == 0 {
        return None;
    }
    out.push_str(&line[last..]);
    Some((out, count))
}

/// Write a replacement result through a unique sibling temp file and rename so
/// readers never observe a truncated file, preserving the original mode.
fn write_atomic_preserving(
    path: &Path,
    contents: &str,
    permissions: Option<std::fs::Permissions>,
) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "bucode".to_string());
    let pid = std::process::id();
    let mut last_err = None;
    for _ in 0..32 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_file_name(format!(".{name}.bucode-replace-{pid}-{seq}"));
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(error);
                continue;
            }
            Err(error) => return Err(error),
        };
        let result = (|| -> std::io::Result<()> {
            if let Some(permissions) = permissions {
                file.set_permissions(permissions)?;
            }
            file.write_all(contents.as_bytes())?;
            file.flush()?;
            file.sync_all().ok();
            drop(file);
            std::fs::rename(&tmp, path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        return result;
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not create temporary file",
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_workspace(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bucode-ws-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        std::fs::write(dir.join("README.md"), "# Hello\nworld\n").unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}\nlet needle = 1;\n").unwrap();
        std::fs::write(dir.join("node_modules/pkg/index.js"), "needle").unwrap();
        dir
    }

    #[test]
    fn open_and_toggle_directories() {
        let dir = temp_workspace("tree");
        let mut ws = Workspace::new();
        ws.open(dir.clone()).unwrap();
        let rows = ws.rows();
        // root children: src, README.md
        assert_eq!(rows.len(), 2);
        assert!(rows[0].is_dir);
        assert_eq!(rows[0].name, "src");
        assert_eq!(rows[1].name, "README.md");
        ws.toggle_dir(&dir.join("src"));
        let rows = ws.rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].name, "main.rs");
        assert_eq!(rows[1].depth, 1);
        ws.toggle_dir(&dir.join("src"));
        assert_eq!(ws.rows().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn explorer_names(ws: &Workspace) -> Vec<String> {
        ws.rows().into_iter().map(|row| row.name).collect()
    }

    #[test]
    fn explorer_tree_sort_orders_match_vscode() {
        let dir = temp_workspace("explorer-sort");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("b_dir")).unwrap();
        std::fs::create_dir_all(dir.join("d_dir")).unwrap();
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        std::fs::write(dir.join("c.rs"), "c\n").unwrap();
        let mut ws = Workspace::new();
        ws.open(dir.clone()).unwrap();

        // Default: folders first, names case-insensitive.
        assert_eq!(
            explorer_names(&ws),
            vec!["b_dir", "d_dir", "a.txt", "c.rs"]
        );

        ws.set_sort_options(ExplorerSortOptions {
            order: ExplorerSortOrder::Mixed,
            ..Default::default()
        });
        assert_eq!(
            explorer_names(&ws),
            vec!["a.txt", "b_dir", "c.rs", "d_dir"]
        );

        ws.set_sort_options(ExplorerSortOptions {
            order: ExplorerSortOrder::FilesFirst,
            ..Default::default()
        });
        assert_eq!(
            explorer_names(&ws),
            vec!["a.txt", "c.rs", "b_dir", "d_dir"]
        );

        ws.set_sort_options(ExplorerSortOptions {
            order: ExplorerSortOrder::Type,
            ..Default::default()
        });
        assert_eq!(
            explorer_names(&ws),
            vec!["b_dir", "d_dir", "c.rs", "a.txt"]
        );

        ws.set_sort_options(ExplorerSortOptions {
            order: ExplorerSortOrder::Default,
            reverse: true,
            ..Default::default()
        });
        assert_eq!(
            explorer_names(&ws),
            vec!["d_dir", "b_dir", "c.rs", "a.txt"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explorer_tree_sort_lexicographic_and_modified_orders() {
        let dir = temp_workspace("explorer-sort-lex");
        let _ = std::fs::remove_dir_all(&dir);
        for (sub, files) in [
            ("upper", vec!["a.rs", "B.txt"]),
            ("lower", vec!["A.txt", "b.rs"]),
            ("unicode", vec!["AB", "Aa", "z"]),
        ] {
            let path = dir.join(sub);
            std::fs::create_dir_all(&path).unwrap();
            for file in files {
                std::fs::write(path.join(file), "x\n").unwrap();
            }
        }
        let mut ws = Workspace::new();
        ws.open(dir.join("upper")).unwrap();
        assert_eq!(explorer_names(&ws), vec!["a.rs", "B.txt"]);
        ws.set_sort_options(ExplorerSortOptions {
            lexicographic: ExplorerLexicographicOrder::Upper,
            ..Default::default()
        });
        assert_eq!(explorer_names(&ws), vec!["B.txt", "a.rs"]);

        ws.open(dir.join("lower")).unwrap();
        assert_eq!(explorer_names(&ws), vec!["A.txt", "b.rs"]);
        ws.set_sort_options(ExplorerSortOptions {
            lexicographic: ExplorerLexicographicOrder::Lower,
            ..Default::default()
        });
        assert_eq!(explorer_names(&ws), vec!["b.rs", "A.txt"]);

        ws.open(dir.join("unicode")).unwrap();
        ws.set_sort_options(ExplorerSortOptions::default());
        assert_eq!(explorer_names(&ws), vec!["Aa", "AB", "z"]);
        ws.set_sort_options(ExplorerSortOptions {
            lexicographic: ExplorerLexicographicOrder::Unicode,
            ..Default::default()
        });
        assert_eq!(explorer_names(&ws), vec!["AB", "Aa", "z"]);

        // Modified sorts files by mtime descending while keeping folders first.
        let mdir = dir.join("modified");
        std::fs::create_dir_all(mdir.join("folder")).unwrap();
        let write_mtime = |name: &str, secs: u64| {
            let path = mdir.join(name);
            std::fs::write(&path, "x\n").unwrap();
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs),
            )
            .unwrap();
        };
        write_mtime("old.txt", 100);
        write_mtime("new.txt", 300);
        write_mtime("mid.txt", 200);
        ws.open(mdir).unwrap();
        ws.set_sort_options(ExplorerSortOptions {
            order: ExplorerSortOrder::Modified,
            ..Default::default()
        });
        assert_eq!(
            explorer_names(&ws),
            vec!["folder", "new.txt", "mid.txt", "old.txt"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explorer_compact_folders_collapse_single_child_chains() {
        let dir = temp_workspace("explorer-compact");
        let _ = std::fs::remove_dir_all(&dir);
        let chain_end = dir.join("a/b/c");
        std::fs::create_dir_all(&chain_end).unwrap();
        std::fs::write(chain_end.join("file.txt"), "f\n").unwrap();
        std::fs::create_dir_all(dir.join("z_dir")).unwrap();
        std::fs::write(dir.join("z_dir/keep.txt"), "k\n").unwrap();
        let mut ws = Workspace::new();
        ws.open(dir.clone()).unwrap();
        // Raw Workspace defaults to uncompacted rows.
        assert_eq!(explorer_names(&ws), vec!["a", "z_dir"]);
        assert!(ws.set_compact_folders(true));
        let rows = ws.rows();
        assert_eq!(
            rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            vec!["a/b/c", "z_dir"]
        );
        assert_eq!(rows[0].path, dir.join("a"));
        assert_eq!(rows[0].toggle_path, dir.join("a/b/c"));
        assert!(!rows[0].expanded);

        // Toggling the chain's deepest folder expands its children under the
        // compact display row.
        ws.toggle_dir(&rows[0].toggle_path);
        let rows = ws.rows();
        assert_eq!(
            rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            vec!["a/b/c", "file.txt", "z_dir"]
        );
        assert!(rows[0].expanded);
        assert_eq!(rows[1].depth, 1);
        ws.toggle_dir(&dir.join("a/b/c"));
        assert_eq!(ws.rows()[0].expanded, false);

        ws.set_compact_folders(false);
        assert_eq!(explorer_names(&ws), vec!["a", "z_dir"]);
        ws.set_compact_folders(true);
        assert_eq!(
            explorer_names(&ws),
            vec!["a/b/c", "z_dir"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_index_skips_ignored_dirs() {
        let dir = temp_workspace("index");
        let mut ws = Workspace::new();
        ws.open(dir.clone()).unwrap();
        assert!(ws.file_index.iter().any(|p| p.ends_with("main.rs")));
        assert!(
            !ws.file_index
                .iter()
                .any(|p| p.to_string_lossy().contains("node_modules"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_text_finds_and_skips_binary() {
        let dir = temp_workspace("search");
        std::fs::write(
            dir.join("bin.dat"),
            [0u8, b'n', b'e', b'e', b'd', b'l', b'e'],
        )
        .unwrap();
        let hits = search_text(&dir, "needle", 100);
        assert!(
            hits.iter()
                .any(|h| h.path.ends_with("main.rs") && h.line == 1)
        );
        assert!(!hits.iter().any(|h| h.path.ends_with("bin.dat")));
        assert!(
            !hits
                .iter()
                .any(|h| h.path.to_string_lossy().contains("node_modules"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recursive_exclude_patterns_match_nested_directories() {
        let dir = temp_workspace("recursive-excludes");
        std::fs::create_dir_all(dir.join("pkg/generated/deep")).unwrap();
        std::fs::write(dir.join("pkg/generated/deep/out.txt"), "needle\n").unwrap();
        std::fs::create_dir_all(dir.join("pkg/src")).unwrap();
        std::fs::write(dir.join("pkg/src/hidden.rs"), "needle\n").unwrap();
        std::fs::write(dir.join("pkg/src/keep.txt"), "needle\n").unwrap();
        std::fs::write(dir.join("pkg/keep.txt"), "needle\n").unwrap();
        let excludes = vec![
            "**/generated/**".to_string(),
            "**/src/*.rs".to_string(),
        ];
        assert!(is_excluded(
            "out.txt",
            "pkg/generated/deep/out.txt",
            &excludes
        ));
        assert!(is_excluded("generated", "pkg/generated", &excludes));
        assert!(is_excluded("hidden.rs", "pkg/src/hidden.rs", &excludes));
        assert!(is_excluded("hidden.rs", "src/hidden.rs", &excludes));
        assert!(!is_excluded("keep.txt", "pkg/src/keep.txt", &excludes));
        assert!(!is_excluded("keep.txt", "pkg/keep.txt", &excludes));

        let mut ws = Workspace::new();
        ws.set_excludes(&excludes);
        ws.open(dir.clone()).unwrap();
        assert!(
            !ws.file_index
                .iter()
                .any(|p| p.ends_with("out.txt") || p.ends_with("hidden.rs"))
        );
        assert!(ws.file_index.iter().any(|p| p.ends_with("keep.txt")));
        ws.expand(&dir.join("pkg"));
        let rows = ws.rows();
        assert!(!rows.iter().any(|r| r.name == "generated"));
        assert!(rows.iter().any(|r| r.name == "keep.txt"));
        let hits = search_text_ex(&dir, "needle", 100, &excludes);
        assert!(!hits.iter().any(|hit| {
            let path = hit.path.to_string_lossy();
            path.contains("generated") || path.ends_with("hidden.rs")
        }));
        assert!(hits.iter().any(|hit| hit.path.ends_with("keep.txt")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn excludes_filter_tree_index_and_search() {
        let dir = temp_workspace("excludes");
        std::fs::write(dir.join("debug.log"), "needle\n").unwrap();
        std::fs::write(dir.join("src/extra.log"), "needle\n").unwrap();
        let excludes = vec!["*.log".to_string()];
        let mut ws = Workspace::new();
        ws.set_excludes(&excludes);
        ws.open(dir.clone()).unwrap();
        let rows = ws.rows();
        assert!(!rows.iter().any(|r| r.name == "debug.log"));
        assert!(ws.file_index.iter().any(|p| p.ends_with("main.rs")));
        assert!(!ws.file_index.iter().any(|p| p.ends_with(".log")));
        let hits = search_text_ex(&dir, "needle", 100, &excludes);
        assert!(hits.iter().any(|h| h.path.ends_with("main.rs")));
        assert!(!hits.iter().any(|h| h.path.ends_with(".log")));
        assert!(glob_match("**/*.log", "a/b/c.log"));
        assert!(glob_match("target/**", "target/debug/x"));
        assert!(!glob_match("*.rs", "main.py"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_options_support_regex_and_include_exclude_filters() {
        let dir = temp_workspace("search-options");
        std::fs::write(
            dir.join("src/main.rs"),
            "alpha1 alpha22\nBETA beta\n",
        )
        .unwrap();
        std::fs::write(dir.join("notes.txt"), "alpha1\n").unwrap();
        let files = collect_files_ex(&dir, 1000, &[]);
        let options = SearchOptions {
            regex: true,
            include: vec!["*.rs".into()],
            ..Default::default()
        };
        let hits = search_text_in_files_with_options(
            &dir, &files, r"alpha\d+", 100, &[], &options,
        )
        .unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|hit| hit.path.ends_with("main.rs")));
        assert_eq!(hits[0].col, 0);
        assert_eq!(hits[1].col, 7);
        let options = SearchOptions {
            regex: true,
            case_sensitive: true,
            include: vec!["*.rs".into()],
            ..Default::default()
        };
        let hits = search_text_in_files_with_options(
            &dir, &files, "alpha|BETA", 100, &[], &options,
        )
        .unwrap();
        assert_eq!(hits.len(), 3);
        let options = SearchOptions {
            regex: true,
            whole_word: true,
            exclude: vec!["src/**".into(), "*.txt".into()],
            ..Default::default()
        };
        let hits = search_text_in_files_with_options(
            &dir, &files, "alpha", 100, &[], &options,
        )
        .unwrap();
        assert!(hits.is_empty());
        assert!(search_text_in_files_with_options(
            &dir,
            &files,
            "(",
            100,
            &[],
            &SearchOptions {
                regex: true,
                ..Default::default()
            },
        )
        .unwrap_err()
        .contains("Invalid regular expression"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_rename_and_delete_entries_are_confined_to_workspace() {
        let dir = temp_workspace("file-ops");
        let root = dir.canonicalize().unwrap();
        let mut ws = Workspace::new();
        ws.open(root.clone()).unwrap();

        // Create file and folder.
        let file = ws.create_file(&root.join("src"), "new.rs").unwrap();
        assert_eq!(file, root.join("src/new.rs"));
        assert!(file.is_file());
        let folder = ws.create_dir(&root, "docs").unwrap();
        assert!(folder.is_dir());
        assert!(ws.create_file(&root, "new.rs").unwrap().is_file());
        assert!(ws.create_file(&root, "new.rs").is_err());
        assert!(ws.create_dir(&root, "docs").is_err());

        // Invalid names and paths outside the workspace are rejected.
        for bad in ["", " ", ".", "..", "a/b", "a\\b", "a\0b"] {
            assert!(ws.create_file(&root, bad).is_err(), "accepted {bad:?}");
            assert!(ws.create_dir(&root, bad).is_err(), "accepted {bad:?}");
            assert!(ws.rename_entry(&file, bad).is_err(), "accepted {bad:?}");
        }
        let outside = std::env::temp_dir();
        assert!(ws.create_file(&outside, "escape.txt").is_err());
        assert!(ws.create_dir(&outside, "escape-dir").is_err());
        assert!(ws.rename_entry(&outside.join("nope"), "x").is_err());
        assert!(ws.delete_entry(&outside).is_err());

        // Symlinked parents that escape the workspace are rejected.
        #[cfg(unix)]
        {
            let link = root.join("link");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(ws.create_file(&link, "escape.txt").is_err());
            std::fs::remove_file(&link).unwrap();
        }

        // Rename files, folders, and refuse overwrites.
        let renamed = ws.rename_entry(&file, "renamed.rs").unwrap();
        assert_eq!(renamed, root.join("src/renamed.rs"));
        assert!(!file.exists());
        std::fs::write(root.join("src/other.rs"), "x").unwrap();
        assert!(ws.rename_entry(&renamed, "other.rs").is_err());
        assert!(renamed.exists());
        let moved = ws.rename_entry(&folder, "manuals").unwrap();
        assert_eq!(moved, root.join("manuals"));
        assert!(moved.is_dir());

        // The root itself can never be renamed or deleted.
        assert!(ws.rename_entry(&root, "elsewhere").is_err());
        assert!(ws.delete_entry(&root).is_err());

        // Reload refreshes the tree after filesystem mutations; collapse_all
        // keeps only the root expanded.
        ws.reload();
        ws.expand(&root.join("src"));
        ws.collapse_all();
        let rows = ws.rows();
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().all(|row| row.depth == 0));
        ws.delete_entry(&renamed).unwrap();
        assert!(!renamed.exists());
        ws.delete_entry(&moved).unwrap();
        assert!(!moved.exists());

        // Deleting a symlink removes the link, not its target.
        #[cfg(unix)]
        {
            let target = outside.join(format!("bucode-ws-delete-target-{}", std::process::id()));
            std::fs::write(&target, "keep").unwrap();
            let link = root.join("delete-link");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            ws.delete_entry(&link).unwrap();
            assert!(!link.exists());
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
            std::fs::remove_file(&target).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reveal_expands_chain() {
        let dir = temp_workspace("reveal");
        let mut ws = Workspace::new();
        ws.open(dir.clone()).unwrap();
        let file = dir.join("src/main.rs");
        ws.reveal(&file);
        let rows = ws.rows();
        assert!(rows.iter().any(|r| r.name == "main.rs" && r.depth == 1));
        assert_eq!(ws.selected.as_deref(), Some(file.as_path()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn case_insensitive_search_preserves_original_offsets_with_unicode() {
        let dir = temp_workspace("unicode-search");
        std::fs::write(dir.join("uni.txt"), "İé needle\nİé\n").unwrap();
        let files = vec![dir.join("uni.txt")];
        let hits = search_text_in_files_with_options(
            &dir,
            &files,
            "needle",
            10,
            &[],
            &SearchOptions::default(),
        )
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 0);
        // Columns are Unicode scalar counts in the original line: İ, é, space.
        assert_eq!(hits[0].col, 3);

        let hits = search_text_in_files_with_options(
            &dir,
            &files,
            "é",
            10,
            &[],
            &SearchOptions::default(),
        )
        .unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].col, 1);
        // Whole-word matching on the same line must not slice the original
        // line with lowercased byte offsets.
        let hits = search_text_in_files_with_options(
            &dir,
            &files,
            "é",
            10,
            &[],
            &SearchOptions {
                whole_word: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(hits.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_matching_supports_braces_questions_and_case_sensitivity() {
        assert!(glob_match("*.{rs,toml}", "main.rs"));
        assert!(glob_match("*.{rs,toml}", "Cargo.toml"));
        assert!(!glob_match("*.{rs,toml}", "main.py"));
        assert!(glob_match("{src,lib}/**/*.rs", "lib/a/b.rs"));
        assert!(!glob_match("{src,lib}/**/*.rs", "test/a.rs"));
        assert!(glob_match("file?.txt", "file1.txt"));
        assert!(!glob_match("file?.txt", "file10.txt"));
        assert!(glob_match("a?c", "a/c"));
        assert!(!glob_match("*.rs", "MAIN.RS"));
        assert!(glob_match("[abc", "[abc"));
        assert!(!glob_match("{unclosed", "unclosed"));
    }

    #[test]
    fn search_cancellation_skips_remaining_files() {
        let dir = temp_workspace("search-cancel");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        std::fs::write(&a, "hit a\n").unwrap();
        std::fs::write(&b, "hit b\n").unwrap();
        let files = vec![a.clone(), b.clone()];
        let calls = std::cell::Cell::new(0usize);
        let cancelled = || {
            let n = calls.get();
            calls.set(n + 1);
            // Allow the initial check and the first file, cancel before the second.
            n >= 2
        };
        let hits = search_text_in_files_with_options_cancellable(
            &dir,
            &files,
            "hit",
            100,
            &[],
            &SearchOptions::default(),
            &cancelled,
        )
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, a);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exclude_matcher_handles_braces_case_and_relative_paths() {
        let excludes = vec![
            "**/*.{log,tmp}".to_string(),
            "src/sub/**".to_string(),
        ];
        assert!(is_excluded("a.log", "nested/a.log", &excludes));
        assert!(is_excluded("a.tmp", "a.tmp", &excludes));
        assert!(is_excluded("nested.txt", "src/sub/nested.txt", &excludes));
        assert!(is_excluded("sub", "src/sub", &excludes));
        assert!(!is_excluded("a.rs", "src/a.rs", &excludes));
        assert!(!is_excluded("ROOT.LOG", "ROOT.LOG", &["*.log".to_string()]));
        assert!(!is_excluded("main.rs", "src/main.rs", &["**/".to_string()]));
    }

    #[test]
    fn workspace_rebuilds_exclude_matcher_when_excludes_change() {
        let dir = temp_workspace("exclude-refresh");
        std::fs::create_dir_all(dir.join("src/sub")).unwrap();
        std::fs::write(dir.join("src/sub/hidden.txt"), "x\n").unwrap();
        std::fs::write(dir.join("src/keep.txt"), "x\n").unwrap();
        let mut ws = Workspace::new();
        ws.open(dir.clone()).unwrap();
        ws.set_excludes(&["src/sub/**".to_string()]);
        ws.expand(&dir.join("src"));
        let rows = ws.rows();
        assert!(!rows.iter().any(|row| row.name == "sub"));
        assert!(rows.iter().any(|row| row.name == "keep.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_include_supports_braces_paths_and_directory_prefixes() {
        let dir = temp_workspace("search-include");
        std::fs::create_dir_all(dir.join("src/nested")).unwrap();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "hit\n").unwrap();
        std::fs::write(dir.join("src/lib.toml"), "hit\n").unwrap();
        std::fs::write(dir.join("src/nested/deep.md"), "hit\n").unwrap();
        std::fs::write(dir.join("docs/guide.md"), "hit\n").unwrap();
        std::fs::write(dir.join("notes.txt"), "hit\n").unwrap();
        let files = collect_files_ex(&dir, 1000, &[]);
        let run = |include: &[&str], exclude: &[&str]| -> Vec<String> {
            let options = SearchOptions {
                include: include.iter().map(|s| (*s).to_string()).collect(),
                exclude: exclude.iter().map(|s| (*s).to_string()).collect(),
                ..Default::default()
            };
            let mut hits = search_text_in_files_with_options(
                &dir, &files, "hit", 100, &[], &options,
            )
            .unwrap();
            hits.sort_by(|a, b| a.path.cmp(&b.path));
            hits.into_iter()
                .map(|hit| {
                    hit.path
                        .strip_prefix(&dir)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect()
        };
        assert_eq!(
            run(&["*.{rs,toml}"], &[]),
            vec!["src/lib.toml".to_string(), "src/main.rs".to_string()]
        );
        assert_eq!(
            run(&["src/{main.rs,nested/*.md}"], &[]),
            vec![
                "src/main.rs".to_string(),
                "src/nested/deep.md".to_string()
            ]
        );
        assert_eq!(run(&["docs/"], &[]), vec!["docs/guide.md".to_string()]);
        assert_eq!(
            run(&["src"], &[]),
            vec![
                "src/lib.toml".to_string(),
                "src/main.rs".to_string(),
                "src/nested/deep.md".to_string()
            ]
        );
        assert_eq!(
            run(&["**/guide.md"], &[]),
            vec!["docs/guide.md".to_string()]
        );
        let all = run(&[], &["*.{toml,txt}"]);
        assert!(!all.iter().any(|p| p.ends_with(".toml") || p.ends_with(".txt")));
        assert!(all.iter().any(|p| p.ends_with("src/main.rs")));
        assert!(all.iter().any(|p| p.ends_with("docs/guide.md")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_include_supports_recursive_prefix_patterns() {
        let dir = temp_workspace("search-include-recursive");
        std::fs::create_dir_all(dir.join("pkg/src")).unwrap();
        std::fs::create_dir_all(dir.join("pkg/generated")).unwrap();
        std::fs::create_dir_all(dir.join("generated")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "hit\n").unwrap();
        std::fs::write(dir.join("pkg/src/nested.rs"), "hit\n").unwrap();
        std::fs::write(dir.join("pkg/other.rs"), "hit\n").unwrap();
        std::fs::write(dir.join("pkg/generated/out.rs"), "hit\n").unwrap();
        std::fs::write(dir.join("generated/root.rs"), "hit\n").unwrap();
        let files = collect_files_ex(&dir, 1000, &[]);
        let run = |include: &[&str]| -> Vec<String> {
            let options = SearchOptions {
                include: include.iter().map(|s| (*s).to_string()).collect(),
                ..Default::default()
            };
            let mut hits = search_text_in_files_with_options(
                &dir, &files, "hit", 100, &[], &options,
            )
            .unwrap();
            hits.sort_by(|a, b| a.path.cmp(&b.path));
            hits.into_iter()
                .map(|hit| {
                    hit.path
                        .strip_prefix(&dir)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect()
        };
        assert_eq!(
            run(&["**/src/*.rs"]),
            vec![
                "pkg/src/nested.rs".to_string(),
                "src/main.rs".to_string()
            ]
        );
        assert_eq!(
            run(&["**/generated/"]),
            vec![
                "generated/root.rs".to_string(),
                "pkg/generated/out.rs".to_string()
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explorer_path_excludes_match_relative_paths() {
        let dir = temp_workspace("path-excludes");
        std::fs::write(dir.join("src/extra.log"), "x\n").unwrap();
        std::fs::write(dir.join("src/keep.log"), "x\n").unwrap();
        let mut ws = Workspace::new();
        ws.set_excludes(&["src/extra.log".to_string()]);
        ws.open(dir.clone()).unwrap();
        ws.expand(&dir.join("src"));
        let rows = ws.rows();
        assert!(rows.iter().any(|row| row.name == "keep.log"));
        assert!(!rows.iter().any(|row| row.name == "extra.log"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_with_excludes_applies_filters_in_one_open() {
        let dir = temp_workspace("open-with-excludes");
        std::fs::write(dir.join("debug.log"), "needle\n").unwrap();
        std::fs::write(dir.join("src/extra.log"), "needle\n").unwrap();
        let excludes = vec!["*.log".to_string()];
        let mut ws = Workspace::new();
        ws.open_with_excludes(dir.clone(), &excludes).unwrap();
        assert_eq!(ws.excludes, excludes);
        let rows = ws.rows();
        assert!(!rows.iter().any(|r| r.name == "debug.log"));
        assert!(ws.file_index.iter().any(|p| p.ends_with("main.rs")));
        assert!(!ws.file_index.iter().any(|p| p.ends_with(".log")));

        let canon = dir.canonicalize().unwrap();
        let missing = dir.join("does-not-exist");
        assert!(ws
            .open_with_excludes(missing, &["*.rs".to_string()])
            .is_err());
        assert_eq!(ws.excludes, excludes);
        assert_eq!(ws.root.as_deref(), Some(canon.as_path()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_not_listed_indexed_or_searched() {
        use std::os::unix::fs::symlink;
        let dir = temp_workspace("symlink");
        let outside =
            std::env::temp_dir().join(format!("bucode-ws-outside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "secret-needle\n").unwrap();
        symlink(&outside, dir.join("outside_link")).unwrap();
        symlink(outside.join("secret.txt"), dir.join("secret_link.txt")).unwrap();

        let mut ws = Workspace::new();
        ws.open(dir.clone()).unwrap();
        let rows = ws.rows();
        assert!(!rows
            .iter()
            .any(|r| r.name == "outside_link" || r.name == "secret_link.txt"));
        ws.expand(&dir.join("outside_link"));
        assert!(!ws.rows().iter().any(|r| r.name == "secret.txt"));
        assert!(!ws.file_index.iter().any(|p| {
            p.ends_with("outside_link") || p.ends_with("secret_link.txt")
        }));
        assert!(!collect_files_ex(&dir, 1000, &[])
            .iter()
            .any(|p| p.ends_with("outside_link") || p.ends_with("secret_link.txt")));
        assert!(!list_dir_ex(&dir, &[])
            .iter()
            .any(|node| node.name == "outside_link" || node.name == "secret_link.txt"));
        assert!(list_dir_ex(&dir.join("outside_link"), &[]).is_empty());
        assert!(search_text_ex(&dir, "secret-needle", 100, &[]).is_empty());
        let hits = search_text_in_files_with_options(
            &dir,
            &[dir.join("secret_link.txt")],
            "secret-needle",
            10,
            &[],
            &SearchOptions::default(),
        )
        .unwrap();
        assert!(hits.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn collect_files_limit_is_sorted_and_zero_is_empty() {
        let dir = std::env::temp_dir().join(format!(
            "bucode-ws-collect-limit-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("00")).unwrap();
        std::fs::write(dir.join("00/x.txt"), "x").unwrap();
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        std::fs::write(dir.join("b.txt"), "b").unwrap();
        std::fs::write(dir.join("c.txt"), "c").unwrap();
        assert_eq!(
            collect_files_ex(&dir, 2, &[]),
            vec![dir.join("a.txt"), dir.join("b.txt")]
        );
        assert!(collect_files_ex(&dir, 0, &[]).is_empty());
        let all = collect_files_ex(&dir, 100, &[]);
        assert_eq!(all.len(), 4);
        assert!(all.windows(2).all(|pair| pair[0] < pair[1]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_keeps_intentional_whitespace_in_query() {
        let dir = temp_workspace("whitespace-query");
        std::fs::write(dir.join("text.txt"), "needleX\nneedle Y\n").unwrap();
        let files = vec![dir.join("text.txt")];
        let hits = search_text_in_files_with_options(
            &dir,
            &files,
            "needle ",
            10,
            &[],
            &SearchOptions::default(),
        )
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 1);
        assert!(search_text_in_files_with_options(
            &dir,
            &files,
            "   ",
            10,
            &[],
            &SearchOptions::default(),
        )
        .unwrap()
        .is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trailing_slash_excludes_match_directory_and_contents() {
        let excludes = vec!["dist/".to_string(), "**/generated/".to_string()];
        assert!(is_excluded("dist", "dist", &excludes));
        assert!(is_excluded("a.js", "dist/a.js", &excludes));
        assert!(is_excluded("a.js", "dist/nested/a.js", &excludes));
        assert!(!is_excluded("a.js", "src/a.js", &excludes));
        assert!(is_excluded("generated", "pkg/generated", &excludes));
        assert!(is_excluded("out.rs", "pkg/generated/out.rs", &excludes));
        assert!(!is_excluded("src.rs", "pkg/src.rs", &excludes));
    }

    #[test]
    fn read_git_branch_handles_nested_dirs_worktrees_and_detached_head() {
        let dir = temp_workspace("git-branch");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert_eq!(read_git_branch(&dir).as_deref(), Some("main"));
        let nested = dir.join("src/deep");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(read_git_branch(&nested).as_deref(), Some("main"));

        // Worktree/submodule style `.git` pointer file.
        let gitdir = dir.join(".git/worktrees/wt");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/feature\n").unwrap();
        let wt = dir.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: ../.git/worktrees/wt\n").unwrap();
        assert_eq!(read_git_branch(&wt).as_deref(), Some("feature"));

        // Detached HEAD reports a short commit hash.
        std::fs::write(dir.join(".git/HEAD"), "0123456789abcdef\n").unwrap();
        assert_eq!(read_git_branch(&dir).as_deref(), Some("0123456"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_in_files_honors_options_case_filters_and_crlf() {
        let dir = temp_workspace("replace-options");
        let rust = dir.join("src/main.rs");
        let text = dir.join("notes.txt");
        std::fs::write(&rust, "foo Foo FOO\r\nfoobar foo\r\n").unwrap();
        std::fs::write(&text, "foo\r\n").unwrap();
        // Binary and invalid UTF-8 files are skipped untouched.
        let bin = dir.join("bin.dat");
        std::fs::write(&bin, [0u8, b'f', b'o', b'o']).unwrap();
        let invalid = dir.join("invalid.txt");
        std::fs::write(&invalid, [b'f', b'o', b'o', 0xff]).unwrap();
        let files = vec![rust.clone(), text.clone(), bin.clone(), invalid.clone()];

        let options = SearchOptions {
            whole_word: true,
            include: vec!["*.{rs,txt}".to_string()],
            ..Default::default()
        };
        let summary = replace_in_files_with_options(
            &dir,
            &files,
            "foo",
            "bar",
            &[],
            &options,
            true,
        )
        .unwrap();
        assert_eq!(summary.replacements, 5);
        assert_eq!(summary.changed_files.len(), 2);
        assert_eq!(
            std::fs::read_to_string(&rust).unwrap(),
            "bar Bar BAR\r\nfoobar bar\r\n"
        );
        assert_eq!(std::fs::read_to_string(&text).unwrap(), "bar\r\n");
        assert_eq!(std::fs::read(&bin).unwrap(), [0u8, b'f', b'o', b'o']);
        assert_eq!(std::fs::read(&invalid).unwrap(), [b'f', b'o', b'o', 0xff]);

        // Excludes filter out the text file; regex replacement expands captures.
        let options = SearchOptions {
            regex: true,
            case_sensitive: true,
            exclude: vec!["notes.txt".to_string()],
            ..Default::default()
        };
        let summary = replace_in_files_with_options(
            &dir,
            &files,
            r"(b)(ar)",
            "$2$1",
            &[],
            &options,
            false,
        )
        .unwrap();
        assert_eq!(summary.replacements, 3);
        assert_eq!(
            std::fs::read_to_string(&rust).unwrap(),
            "arb Bar BAR\r\nfooarb arb\r\n"
        );
        assert_eq!(std::fs::read_to_string(&text).unwrap(), "bar\r\n");

        // Invalid regex is reported without touching files.
        let bad = SearchOptions {
            regex: true,
            ..Default::default()
        };
        assert!(replace_in_files_with_options(
            &dir, &files, "(", "x", &[], &bad, false
        )
        .unwrap_err()
        .contains("Invalid regular expression"));
        assert_eq!(
            std::fs::read_to_string(&rust).unwrap(),
            "arb Bar BAR\r\nfooarb arb\r\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_in_files_preserves_permissions_and_stops_on_cancel() {
        let dir = temp_workspace("replace-cancel");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        std::fs::write(&a, "hit\n").unwrap();
        std::fs::write(&b, "hit\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        let files = vec![a.clone(), b.clone()];
        let calls = std::cell::Cell::new(0usize);
        let cancelled = || {
            let n = calls.get();
            calls.set(n + 1);
            n >= 3
        };
        let summary = replace_in_files_with_options_cancellable(
            &dir,
            &files,
            "hit",
            "replaced",
            &[],
            &SearchOptions::default(),
            false,
            &cancelled,
        )
        .unwrap();
        assert_eq!(summary.replacements, 1);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "replaced\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "hit\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&a).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o640);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn increment_file_name_matches_vscode_simple_and_smart() {
        for (input, folder, mode, expected) in [
            ("file.txt", false, IncrementalNaming::Simple, "file copy.txt"),
            ("file copy.txt", false, IncrementalNaming::Simple, "file copy 2.txt"),
            ("file copy 2.txt", false, IncrementalNaming::Simple, "file copy 3.txt"),
            ("file copy 0.txt", false, IncrementalNaming::Simple, "file copy.txt"),
            ("hello", false, IncrementalNaming::Simple, "hello copy"),
            (".env", false, IncrementalNaming::Simple, ".env copy"),
            ("folder", true, IncrementalNaming::Simple, "folder copy"),
            ("folder copy", true, IncrementalNaming::Simple, "folder copy 2"),
            ("file.1.txt", false, IncrementalNaming::Simple, "file.1 copy.txt"),
            ("file.1.txt", false, IncrementalNaming::Smart, "file.2.txt"),
            ("file.01.txt", false, IncrementalNaming::Smart, "file.02.txt"),
            ("file.9.txt", false, IncrementalNaming::Smart, "file.10.txt"),
            ("1.file.txt", false, IncrementalNaming::Smart, "2.file.txt"),
            ("01.file.txt", false, IncrementalNaming::Smart, "02.file.txt"),
            ("1.txt", false, IncrementalNaming::Smart, "2.txt"),
            ("README", false, IncrementalNaming::Smart, "README1"),
            ("README1", false, IncrementalNaming::Smart, "README2"),
            ("folder", true, IncrementalNaming::Smart, "folder.1"),
            ("1.folder", true, IncrementalNaming::Smart, "2.folder"),
            ("folder.9", true, IncrementalNaming::Smart, "folder.10"),
            ("file.1.txt", true, IncrementalNaming::Smart, "file.1.txt.1"),
            ("file.txt", false, IncrementalNaming::Disabled, "file.txt"),
        ] {
            assert_eq!(
                increment_file_name(input, folder, mode),
                expected,
                "input={input} folder={folder} mode={mode:?}"
            );
        }
    }

    #[test]
    fn paste_destination_increments_and_rejects_self_paste() {
        let dir = temp_workspace("paste-dest");
        let mut ws = Workspace::new();
        ws.open(dir.clone()).unwrap();
        let file = dir.join("README.md");
        let dest = ws
            .paste_destination(&file, &dir, IncrementalNaming::Simple)
            .unwrap();
        assert_eq!(dest, dir.join("README copy.md"));
        std::fs::write(dir.join("README copy.md"), "x").unwrap();
        let next = ws
            .paste_destination(&file, &dir, IncrementalNaming::Simple)
            .unwrap();
        assert_eq!(next, dir.join("README copy 2.md"));
        let smart = ws
            .paste_destination(&dir.join("README.md"), &dir, IncrementalNaming::Smart)
            .unwrap();
        assert_eq!(smart, dir.join("README.1.md"));

        // Disabled refuses to overwrite an existing destination.
        let err = ws
            .paste_destination(&file, &dir, IncrementalNaming::Disabled)
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);

        // Pasting a folder into itself or its descendant is rejected.
        let src = dir.join("src");
        assert_eq!(
            ws.paste_destination(&src, &src, IncrementalNaming::Simple)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        let outside = temp_workspace("paste-outside");
        assert!(ws
            .paste_destination(&outside.join("README.md"), &dir, IncrementalNaming::Simple)
            .is_err());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn copy_and_move_entries_handle_trees_symlinks_and_no_overwrite() {
        let dir = temp_workspace("copy-move");
        let mut ws = Workspace::new();
        ws.open(dir.clone()).unwrap();
        let src = dir.join("src");
        let nested = src.join("main.rs");
        let copy = ws.copy_entry(&src, &dir.join("src-copy")).unwrap();
        assert_eq!(std::fs::read_to_string(copy.join("main.rs")).unwrap(), "fn main() {}\nlet needle = 1;\n");
        assert_eq!(std::fs::read_to_string(&nested).unwrap(), "fn main() {}\nlet needle = 1;\n");

        // Copy refuses to overwrite an existing destination and to copy a
        // folder into itself.
        assert_eq!(
            ws.copy_entry(&src, &copy).unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            ws.copy_entry(&src, &src.join("inner"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );

        // Move preserves content and removes the source; moving onto itself
        // is a no-op.
        let moved = ws.move_entry(&copy, &dir.join("src-moved")).unwrap();
        assert!(!copy.exists());
        assert_eq!(
            std::fs::read_to_string(moved.join("main.rs")).unwrap(),
            "fn main() {}\nlet needle = 1;\n"
        );
        assert_eq!(ws.move_entry(&moved, &moved).unwrap(), moved);
        assert_eq!(
            ws.move_entry(&moved, &dir.join("src")).unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );

        // Symlinks are copied as links, not followed into a copy of the
        // target contents.
        #[cfg(unix)]
        {
            let link = dir.join("link.rs");
            std::os::unix::fs::symlink("src/main.rs", &link).unwrap();
            let copied = ws.copy_entry(&link, &dir.join("link-copy.rs")).unwrap();
            let meta = std::fs::symlink_metadata(&copied).unwrap();
            assert!(meta.file_type().is_symlink());
            assert_eq!(
                std::fs::read_link(&copied).unwrap(),
                PathBuf::from("src/main.rs")
            );
            let moved_link = ws.move_entry(&copied, &dir.join("link-moved.rs")).unwrap();
            assert!(std::fs::symlink_metadata(&moved_link)
                .unwrap()
                .file_type()
                .is_symlink());
        }

        // Copying or moving the workspace root is rejected.
        assert!(ws.copy_entry(&dir, &dir.join("root-copy")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_relative_entry_path_accepts_nested_and_rejects_escapes() {
        assert_eq!(
            parse_relative_entry_path("src/deep/file.ts").unwrap(),
            vec!["src", "deep", "file.ts"]
        );
        assert_eq!(
            parse_relative_entry_path("  src\\nested\\file.rs  ").unwrap(),
            vec!["src", "nested", "file.rs"]
        );
        for bad in [
            "",
            "   ",
            "/absolute/path.ts",
            "\\absolute\\path.ts",
            "C:\\Users\\file.ts",
            "c:file.ts",
            "../escape.ts",
            "src/../escape.ts",
            ".",
            "a//b",
            "bad\0name",
        ] {
            assert!(
                parse_relative_entry_path(bad).is_err(),
                "accepted {bad:?}"
            );
        }
    }

    #[test]
    fn copy_entry_with_overwrite_replaces_existing_destination() {
        let dir = temp_workspace("copy-overwrite");
        let mut ws = Workspace::new();
        ws.open(dir.clone()).unwrap();
        let src = dir.join("README.md");
        let dest = dir.join("copy.md");
        std::fs::write(&dest, "old\n").unwrap();
        assert_eq!(
            ws.copy_entry(&src, &dest).unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        let copied = ws.copy_entry_with_overwrite(&src, &dest, true).unwrap();
        assert_eq!(
            std::fs::read_to_string(&copied).unwrap(),
            "# Hello\nworld\n"
        );
        // Directory overwrite replaces the whole tree.
        let dst_dir = dir.join("src-copy");
        std::fs::create_dir_all(dst_dir.join("stale")).unwrap();
        std::fs::write(dst_dir.join("stale/old.txt"), "old").unwrap();
        let copied = ws
            .copy_entry_with_overwrite(&dir.join("src"), &dst_dir, true)
            .unwrap();
        assert!(!copied.join("stale").exists());
        assert_eq!(
            std::fs::read_to_string(copied.join("main.rs")).unwrap(),
            "fn main() {}\nlet needle = 1;\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
