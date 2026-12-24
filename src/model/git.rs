//! Git integration: working-tree status via `git status --porcelain=v1 -z`
//! and the small set of actions the Source Control panel needs.
//!
//! Plain model with no UI: runs `git` in a given directory and returns
//! structured results. All functions are blocking and are called from worker
//! threads by the workbench.

use std::path::Path;
use std::process::Command;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitChange {
    /// Path relative to the repository root (as git reports it).
    pub path: String,
    /// Previous path for renames/copies.
    pub orig_path: Option<String>,
    /// Porcelain status letter: M, A, D, R, C, U (conflict), ? (untracked), ...
    pub status: char,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GitStatus {
    pub is_repo: bool,
    pub branch: Option<String>,
    pub ahead: usize,
    pub behind: usize,
    /// Index changes (already staged).
    pub staged: Vec<GitChange>,
    /// Working-tree changes, including untracked files with status '?'.
    pub unstaged: Vec<GitChange>,
    pub conflicts: Vec<GitChange>,
}

impl GitStatus {
    pub fn change_count(&self) -> usize {
        self.staged.len() + self.unstaged.len() + self.conflicts.len()
    }
}

fn run_git(root: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if err.is_empty() {
            format!("git {} failed", args.first().copied().unwrap_or(""))
        } else {
            err
        })
    }
}

fn is_conflict_xy(x: char, y: char) -> bool {
    matches!(
        (x, y),
        ('D', 'D') | ('A', 'U') | ('U', 'D') | ('U', 'A') | ('D', 'U') | ('A', 'A') | ('U', 'U')
    )
}

/// Parse `git status --porcelain=v1 -z` output into staged, unstaged and
/// conflicted lists.
pub fn parse_porcelain_z(input: &str) -> (Vec<GitChange>, Vec<GitChange>, Vec<GitChange>) {
    let mut staged = Vec::new();
    let mut unstaged = Vec::new();
    let mut conflicts = Vec::new();
    let tokens: Vec<&str> = input.split('\0').collect();
    let mut i = 0usize;
    while i < tokens.len() {
        let entry = tokens[i];
        i += 1;
        if entry.is_empty() {
            continue;
        }
        let mut chars = entry.chars();
        let x = chars.next().unwrap_or(' ');
        let y = chars.next().unwrap_or(' ');
        // Third char is a space; the path starts at byte 3.
        let path = entry.get(3..).unwrap_or("").to_string();
        let is_rename = matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C');
        let orig_path = if is_rename || matches!(x, 'R') || matches!(y, 'R') {
            let orig = tokens.get(i).copied().filter(|s| !s.is_empty());
            if is_rename && orig.is_some() {
                i += 1;
            }
            orig.filter(|_| matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C')).map(str::to_string)
        } else {
            None
        };
        if x == '?' && y == '?' {
            unstaged.push(GitChange {
                path,
                orig_path: None,
                status: '?',
            });
            continue;
        }
        if x == '!' && y == '!' {
            continue;
        }
        if is_conflict_xy(x, y) {
            conflicts.push(GitChange {
                path,
                orig_path,
                status: 'U',
            });
            continue;
        }
        if x != ' ' {
            staged.push(GitChange {
                path: path.clone(),
                orig_path: orig_path.clone(),
                status: x,
            });
        }
        if y != ' ' {
            unstaged.push(GitChange {
                path,
                orig_path,
                status: y,
            });
        }
    }
    (staged, unstaged, conflicts)
}

/// Query the repository containing `root`: branch, ahead/behind and changes.
pub fn query_status(root: &Path) -> GitStatus {
    let inside = run_git(root, &["rev-parse", "--is-inside-work-tree"])
        .map(|s| s.trim() == "true")
        .unwrap_or(false);
    if !inside {
        return GitStatus::default();
    }
    let branch = run_git(root, &["symbolic-ref", "--short", "HEAD"])
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            run_git(root, &["rev-parse", "--abbrev-ref", "HEAD"])
                .map(|s| s.trim().to_string())
                .ok()
                .filter(|s| !s.is_empty())
        });
    let (ahead, behind) = run_git(root, &["rev-list", "--left-right", "--count", "HEAD...@{upstream}"])
        .ok()
        .and_then(|s| {
            let mut parts = s.split_whitespace();
            let a = parts.next()?.parse::<usize>().ok()?;
            let b = parts.next()?.parse::<usize>().ok()?;
            Some((a, b))
        })
        .unwrap_or((0, 0));
    let (staged, unstaged, conflicts) =
        match run_git(root, &["status", "--porcelain=v1", "-z", "--untracked-files=normal"]) {
            Ok(out) => parse_porcelain_z(&out),
            Err(_) => (Vec::new(), Vec::new(), Vec::new()),
        };
    GitStatus {
        is_repo: true,
        branch,
        ahead,
        behind,
        staged,
        unstaged,
        conflicts,
    }
}

pub fn stage(root: &Path, path: &str) -> Result<String, String> {
    run_git(root, &["add", "--", path]).map(|_| format!("Staged {path}"))
}

pub fn unstage(root: &Path, path: &str) -> Result<String, String> {
    match run_git(root, &["reset", "-q", "HEAD", "--", path]) {
        Ok(_) => Ok(format!("Unstaged {path}")),
        Err(_) => run_git(root, &["rm", "--cached", "-q", "--", path])
            .map(|_| format!("Unstaged {path}")),
    }
}

pub fn discard(root: &Path, path: &str, untracked: bool) -> Result<String, String> {
    if untracked {
        let full = root.join(path);
        match std::fs::remove_file(&full) {
            Ok(()) => Ok(format!("Deleted {path}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(format!("Deleted {path}")),
            Err(e) => Err(format!("delete {path}: {e}")),
        }
    } else {
        run_git(root, &["checkout", "--", path]).map(|_| format!("Discarded changes in {path}"))
    }
}

pub fn commit(root: &Path, message: &str) -> Result<String, String> {
    let message = message.trim();
    if message.is_empty() {
        return Err("empty commit message".into());
    }
    run_git(root, &["commit", "-m", message]).map(|out| {
        let first = out.lines().find(|l| l.contains("] ")).unwrap_or("Committed").trim();
        first.to_string()
    })
}

pub fn stage_all(root: &Path) -> Result<String, String> {
    run_git(root, &["add", "-A"]).map(|_| "Staged all changes".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn git_available() -> bool {
        Command::new("git")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    #[test]
    fn parses_porcelain_entries() {
        let input = " M src/a.rs\0MM src/b.rs\0A  new.rs\0?? untracked.txt\0R  newname.rs\0oldname.rs\0UU conflict.rs\0D  gone.rs\0";
        let (staged, unstaged, conflicts) = parse_porcelain_z(input);
        assert_eq!(staged.len(), 4, "{staged:?}");
        assert!(staged.iter().any(|c| c.path == "new.rs" && c.status == 'A' && c.orig_path.is_none()));
        assert!(staged.iter().any(|c| c.path == "src/b.rs" && c.status == 'M'));
        let renamed = staged.iter().find(|c| c.status == 'R').unwrap();
        assert_eq!(renamed.path, "newname.rs");
        assert_eq!(renamed.orig_path.as_deref(), Some("oldname.rs"));
        assert!(staged.iter().any(|c| c.path == "gone.rs" && c.status == 'D'));
        assert_eq!(unstaged.len(), 3, "{unstaged:?}");
        assert_eq!(unstaged[0], GitChange { path: "src/a.rs".into(), orig_path: None, status: 'M' });
        assert!(unstaged.iter().any(|c| c.path == "src/b.rs" && c.status == 'M'));
        assert!(unstaged.iter().any(|c| c.path == "untracked.txt" && c.status == '?'));
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].status, 'U');
        assert!(conflicts[0].path == "conflict.rs");
    }

    #[test]
    fn status_and_actions_on_real_repo() {
        if !git_available() {
            return;
        }
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("bucode-git-{}-{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let init = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .status()
            .unwrap();
        assert!(init.success());
        for (k, v) in [("user.email", "test@example.com"), ("user.name", "Test")] {
            let ok = Command::new("git")
                .args(["config", k, v])
                .current_dir(&dir)
                .status()
                .unwrap();
            assert!(ok.success());
        }
        let st = query_status(&dir);
        assert!(st.is_repo);
        assert!(st.branch.is_some());
        assert_eq!(st.change_count(), 0);

        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        let st = query_status(&dir);
        assert_eq!(st.unstaged.len(), 1);
        assert_eq!(st.unstaged[0].status, '?');
        assert!(st.staged.is_empty());

        stage(&dir, "a.txt").unwrap();
        let st = query_status(&dir);
        assert!(st.unstaged.is_empty());
        assert_eq!(st.staged.len(), 1);
        assert_eq!(st.staged[0].status, 'A');

        unstage(&dir, "a.txt").unwrap();
        let st = query_status(&dir);
        assert!(st.staged.is_empty());
        assert_eq!(st.unstaged.len(), 1);

        stage(&dir, "a.txt").unwrap();
        commit(&dir, "initial commit").unwrap();
        let st = query_status(&dir);
        assert_eq!(st.change_count(), 0, "clean after commit: {st:?}");

        std::fs::write(dir.join("a.txt"), "two\n").unwrap();
        let st = query_status(&dir);
        assert_eq!(st.unstaged.len(), 1);
        assert_eq!(st.unstaged[0].status, 'M');
        discard(&dir, "a.txt", false).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");

        // Untracked discard deletes the file.
        std::fs::write(dir.join("tmp.txt"), "x\n").unwrap();
        discard(&dir, "tmp.txt", true).unwrap();
        assert!(!dir.join("tmp.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
