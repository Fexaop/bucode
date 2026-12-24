//! Workspace: the opened folder, a lazily-loaded file tree and a flat file
//! index for quick open and search.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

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
        let children = list_dir(&root);
        self.tree = Some(TreeNode {
            name: self.root_name.clone(),
            path: root.clone(),
            is_dir: true,
            children: Some(children),
        });
        self.file_index = collect_files(&root, 50_000);
        self.git_branch = read_git_branch(&root);
        Ok(())
    }

    /// Expand or collapse a directory row, loading its children on demand.
    pub fn toggle_dir(&mut self, path: &Path) {
        let is_dir = path.is_dir();
        if !is_dir {
            return;
        }
        if self.expanded.contains(path) {
            self.expanded.remove(path);
            return;
        }
        self.ensure_children(path);
        self.expanded.insert(path.to_path_buf());
    }

    pub fn expand(&mut self, path: &Path) {
        if path.is_dir() {
            self.ensure_children(path);
            self.expanded.insert(path.to_path_buf());
        }
    }

    fn ensure_children(&mut self, path: &Path) {
        if let Some(node) = find_node_mut(self.tree.as_mut(), path) {
            if node.children.is_none() {
                node.children = Some(list_dir(path));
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
                            node.children = Some(list_dir(&dir));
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

    /// Flattened visible rows of the tree, depth-first.
    pub fn rows(&self) -> Vec<TreeRow> {
        let mut out = Vec::new();
        if let Some(tree) = &self.tree {
            push_rows(tree, 0, &self.expanded, &mut out);
        }
        out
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

pub fn list_dir(dir: &Path) -> Vec<TreeNode> {
    let mut dirs: Vec<TreeNode> = Vec::new();
    let mut files: Vec<TreeNode> = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_ignored_name(&name) {
            continue;
        }
        let path = entry.path();
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let is_dir = meta.is_dir();
        let node = TreeNode {
            name,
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
    let by_name = |a: &TreeNode, b: &TreeNode| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    };
    dirs.sort_by(by_name);
    files.sort_by(by_name);
    dirs.extend(files);
    dirs
}

pub fn collect_files(root: &Path, limit: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        // push dirs in reverse so they are visited in order
        for entry in entries.into_iter().rev() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_ignored_name(&name) {
                continue;
            }
            let path = entry.path();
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
    let query = query.trim();
    if query.is_empty() {
        return Vec::new();
    }
    let needle = query.to_lowercase();
    let mut hits = Vec::new();
    let files = collect_files(root, 20_000);
    for path in files {
        if hits.len() >= limit {
            break;
        }
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.len() > 512 * 1024 {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        // skip binary files
        if bytes.iter().take(1024).any(|&b| b == 0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        for (li, line) in text.lines().enumerate() {
            if let Some(byte) = line.to_lowercase().find(&needle) {
                let col = line.to_lowercase()[..byte].chars().count();
                let preview = line.trim().chars().take(200).collect();
                hits.push(SearchHit {
                    path: path.clone(),
                    line: li,
                    col,
                    preview,
                });
                if hits.len() >= limit {
                    break;
                }
            }
        }
    }
    hits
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
