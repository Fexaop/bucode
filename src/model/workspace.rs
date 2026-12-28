//! Workspace: the opened folder, a lazily-loaded file tree and a flat file
//! index for quick open and search.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use fancy_regex::Regex;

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

#[derive(Clone, Debug)]
pub struct TreeRow {
    pub path: PathBuf,
    pub name: String,
    pub depth: usize,
    pub is_dir: bool,
    pub expanded: bool,
}

#[derive(Debug, Default)]
pub struct Workspace {
    pub root: Option<PathBuf>,
    pub root_name: String,
    pub tree: Option<TreeNode>,
    pub expanded: HashSet<PathBuf>,
    pub selected: Option<PathBuf>,
    pub file_index: Vec<PathBuf>,
    pub git_branch: Option<String>,
    /// Extra exclude globs (`files.exclude` settings).
    pub excludes: Vec<String>,
    /// Cached flattened tree rows, invalidated by tree/expand mutations.
    rows_cache: std::cell::RefCell<Option<std::rc::Rc<Vec<TreeRow>>>>,
}

impl Workspace {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open(&mut self, root: PathBuf) -> std::io::Result<()> {
        let root = root.canonicalize().unwrap_or(root);
        if !root.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("not a directory: {}", root.display()),
            ));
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
        let children = list_dir_ex(&root, &self.excludes);
        self.tree = Some(TreeNode {
            name: self.root_name.clone(),
            path: root.clone(),
            is_dir: true,
            children: Some(children),
        });
        self.file_index = collect_files_ex(&root, 50_000, &self.excludes);
        self.git_branch = read_git_branch(&root);
        Ok(())
    }

    /// Replace the exclude globs; returns true when they changed.
    pub fn set_excludes(&mut self, patterns: &[String]) -> bool {
        if self.excludes == patterns {
            return false;
        }
        self.excludes = patterns.to_vec();
        self.rows_cache.get_mut().take();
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
        if let Some(node) = find_node_mut(self.tree.as_mut(), path) {
            if node.children.is_none() {
                node.children = Some(list_dir_ex(path, &self.excludes));
            }
        } else if let Some(root) = &self.root {
            // Path outside the loaded tree (e.g. revealed from search)
            if path.starts_with(root) {
                let mut chain = Vec::new();
                let mut cur = path.to_path_buf();
                while cur != *root {
                    chain.push(cur.clone());
                    if !cur.pop() {
                        break;
                    }
                }
                chain.reverse();
                for dir in chain {
                    if let Some(node) = find_node_mut(self.tree.as_mut(), &dir) {
                        if node.children.is_none() {
                            node.children = Some(list_dir_ex(&dir, &self.excludes));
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
            push_rows(tree, 0, &self.expanded, &mut out);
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
}

fn push_rows(node: &TreeNode, depth: usize, expanded: &HashSet<PathBuf>, out: &mut Vec<TreeRow>) {
    if depth > 0 {
        let is_expanded = expanded.contains(&node.path);
        out.push(TreeRow {
            path: node.path.clone(),
            name: node.name.clone(),
            depth: depth - 1,
            is_dir: node.is_dir,
            expanded: is_expanded,
        });
    }
    if node.is_dir && expanded.contains(&node.path) {
        if let Some(children) = &node.children {
            for c in children {
                push_rows(c, depth + 1, expanded, out);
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

/// Simple glob matcher supporting `*` (any run) and `?` (one char).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = pi;
            mark = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Does an exclude glob match this entry? Patterns without `/` match the file
/// name; patterns with `/` (or a `**/` prefix) match the relative path.
pub fn is_excluded(name: &str, rel: &str, excludes: &[String]) -> bool {
    for raw in excludes {
        let pat = raw.trim();
        if pat.is_empty() {
            continue;
        }
        let pat = pat.strip_prefix("**/").unwrap_or(pat);
        let matched = if pat.contains('/') {
            glob_match(pat, rel) || glob_match(pat.trim_end_matches("/**"), rel)
        } else {
            glob_match(pat, name)
        };
        if matched {
            return true;
        }
    }
    false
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
    let mut dirs: Vec<TreeNode> = Vec::new();
    let mut files: Vec<TreeNode> = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let has_excludes = !excludes.is_empty();
    for entry in rd.flatten() {
        let name_os = entry.file_name();
        let name = name_os.to_string_lossy();
        if is_ignored_name(&name) {
            continue;
        }
        if has_excludes && is_excluded(&name, &name, excludes) {
            continue;
        }
        let path = entry.path();
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let is_dir = meta.is_dir();
        let node = TreeNode {
            name: name.into_owned(),
            path,
            is_dir,
            children: None,
        };
        if is_dir {
            dirs.push(node);
        } else {
            files.push(node);
        }
    }
    dirs.sort_by(|a, b| cmp_names_ci(&a.name, &b.name));
    files.sort_by(|a, b| cmp_names_ci(&a.name, &b.name));
    dirs.extend(files);
    dirs
}

pub fn collect_files(root: &Path, limit: usize) -> Vec<PathBuf> {
    collect_files_ex(root, limit, &[])
}

pub fn collect_files_ex(root: &Path, limit: usize, excludes: &[String]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let has_excludes = !excludes.is_empty();
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_cached_key(|e| e.file_name());
        // push dirs in reverse so they are visited in order
        for entry in entries.into_iter().rev() {
            let name_os = entry.file_name();
            let name = name_os.to_string_lossy();
            if is_ignored_name(&name) {
                continue;
            }
            let path = entry.path();
            if has_excludes {
                let rel_path = path
                    .strip_prefix(root)
                    .ok()
                    .map(|p| p.to_string_lossy());
                let rel = rel_path.as_deref().unwrap_or(name.as_ref());
                if is_excluded(&name, rel, excludes) {
                    continue;
                }
            }
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                out.push(path);
                if out.len() >= limit {
                    return out;
                }
            }
        }
    }
    out.sort();
    out
}

pub fn read_git_branch(root: &Path) -> Option<String> {
    let head = root.join(".git").join("HEAD");
    let text = std::fs::read_to_string(head).ok()?;
    let line = text.lines().next()?;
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

fn is_word_boundary(text: &str, start: usize, end: usize) -> bool {
    let before = text[..start].chars().next_back();
    let after = text[end..].chars().next();
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    !word(before) && !word(after)
}

#[inline]
fn is_word_boundary_bytes(text: &[u8], start: usize, end: usize) -> bool {
    let word = |b: Option<&u8>| {
        b.is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'_')
    };
    !word(start.checked_sub(1).and_then(|i| text.get(i))) && !word(text.get(end))
}

/// Search with options: case sensitivity and whole-word matching. Returns
/// every match on a line (up to a per-file cap), with the cursor column
/// measured against the original line.
pub fn search_text_options(
    root: &Path,
    query: &str,
    limit: usize,
    excludes: &[String],
    case_sensitive: bool,
    whole_word: bool,
) -> Vec<SearchHit> {
    let query = query.trim();
    if query.is_empty() || limit == 0 {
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

fn search_path_matches(pattern: &str, name: &str, rel: &str) -> bool {
    let pat = pattern.trim().trim_start_matches("./");
    if pat.is_empty() {
        return false;
    }
    if let Some(open) = pat.find('{') {
        if let Some(close_rel) = pat[open + 1..].find('}') {
            let close = open + 1 + close_rel;
            let prefix = &pat[..open];
            let suffix = &pat[close + 1..];
            return pat[open + 1..close].split(',').any(|alt| {
                search_path_matches(&format!("{prefix}{alt}{suffix}"), name, rel)
            });
        }
    }
    let norm = pat.strip_prefix("**/").unwrap_or(pat);
    if norm.ends_with('/') {
        return rel.starts_with(norm)
            || rel.starts_with(&format!("{}/", norm.trim_end_matches('/')));
    }
    if !norm.contains('*') && !norm.contains('?') {
        return name == norm
            || rel == norm
            || rel.starts_with(&format!("{}/", norm.trim_end_matches('/')));
    }
    if norm.contains('/') {
        glob_match(norm, rel) || glob_match(norm.trim_end_matches("/**"), rel)
    } else {
        glob_match(norm, name)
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
    let query = query.trim();
    if query.is_empty() || limit == 0 {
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
    let includes: Vec<String> = options
        .include
        .iter()
        .map(|pattern| pattern.trim().to_string())
        .filter(|pattern| !pattern.is_empty())
        .collect();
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
    let needle = if options.case_sensitive {
        query.to_string()
    } else {
        query.to_lowercase()
    };
    let finder = memchr::memmem::Finder::new(query.as_bytes());
    let ascii_query = query.is_ascii();
    let has_excludes = !all_excludes.is_empty();
    let mut hits = Vec::new();
    for path in files {
        if hits.len() >= limit {
            break;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        let rel_owned = path
            .strip_prefix(root)
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
        let rel = rel_owned.as_deref().unwrap_or(name.as_ref());
        if !includes.is_empty()
            && !includes
                .iter()
                .any(|pattern| search_path_matches(pattern, &name, rel))
        {
            continue;
        }
        if has_excludes && is_excluded(&name, rel, &all_excludes) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        if meta.len() > 512 * 1024 {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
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
                let hay = if options.case_sensitive {
                    Cow::Borrowed(line)
                } else {
                    Cow::Owned(line.to_lowercase())
                };
                let hay_str: &str = &hay;
                let mut from = 0usize;
                while from <= hay_str.len() {
                    let Some(rel) = hay_str[from..].find(&needle) else {
                        break;
                    };
                    let byte = from + rel;
                    let end = byte + needle.len();
                    from = end.max(byte + 1);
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
}
