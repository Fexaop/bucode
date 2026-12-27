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
    pub upstream: Option<String>,
    pub ahead: usize,
    pub behind: usize,
    /// Index changes (already staged).
    pub staged: Vec<GitChange>,
    /// Working-tree changes, including untracked files with status '?'.
    pub unstaged: Vec<GitChange>,
    pub conflicts: Vec<GitChange>,
    /// Recent commit summaries (`<short-sha> <subject>`), newest first.
    pub recent_commits: Vec<String>,
    /// Stash entries (`stash@{0}: ...`), newest first.
    pub stashes: Vec<String>,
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

/// Parse the `## ...` branch header emitted by
/// `git status --porcelain=v1 --branch`: branch, upstream, ahead, behind.
fn parse_branch_header(header: &str) -> (Option<String>, Option<String>, usize, usize) {
    let rest = header.strip_prefix("## ").unwrap_or(header).trim();
    if let Some(branch) = rest.strip_prefix("No commits yet on ") {
        return (Some(branch.trim().to_string()), None, 0, 0);
    }
    let (branch_part, tracking) = rest
        .split_once("...")
        .map(|(b, t)| (b.trim(), Some(t.trim())))
        .unwrap_or((rest, None));
    let branch = if branch_part == "HEAD (no branch)" || branch_part == "HEAD" {
        Some("HEAD".to_string())
    } else if branch_part.is_empty() {
        None
    } else {
        Some(branch_part.to_string())
    };
    let Some(tracking) = tracking else {
        return (branch, None, 0, 0);
    };
    let mut parts = tracking.split_whitespace();
    let upstream = parts.next().filter(|u| !u.is_empty()).map(str::to_string);
    let mut ahead = 0usize;
    let mut behind = 0usize;
    if let Some(open) = tracking.find('[') {
        let info = &tracking[open + 1..tracking.rfind(']').unwrap_or(tracking.len())];
        for part in info.split(',') {
            let part = part.trim();
            if let Some(n) = part.strip_prefix("ahead ") {
                ahead = n.trim().parse().unwrap_or(0);
            } else if let Some(n) = part.strip_prefix("behind ") {
                behind = n.trim().parse().unwrap_or(0);
            }
        }
    }
    (branch, upstream, ahead, behind)
}

/// Query the repository containing `root`: branch, ahead/behind and changes.
pub fn query_status(root: &Path) -> GitStatus {
    // One `git status --branch` call supplies branch, upstream, ahead/behind
    // and the working-tree entries (instead of five separate git processes).
    let out = match run_git(
        root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--branch",
            "--untracked-files=normal",
        ],
    ) {
        Ok(out) => out,
        Err(_) => return GitStatus::default(),
    };
    let (header, body) = match out.split_once('\0') {
        Some((header, body)) => (header, body),
        None => (out.as_str(), ""),
    };
    if !header.starts_with("## ") {
        return GitStatus::default();
    }
    let (branch, upstream, ahead, behind) = parse_branch_header(header);
    let (staged, unstaged, conflicts) = parse_porcelain_z(body);
    let recent_commits = run_git(root, &["log", "--pretty=format:%h %s", "-n", "8"])
        .map(|out| {
            out.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let stashes = run_git(root, &["stash", "list", "-n", "5"])
        .map(|out| {
            out.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    GitStatus {
        is_repo: true,
        branch,
        upstream,
        ahead,
        behind,
        staged,
        unstaged,
        conflicts,
        recent_commits,
        stashes,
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

pub fn unstage_all(root: &Path) -> Result<String, String> {
    match run_git(root, &["reset", "-q", "HEAD"]) {
        Ok(_) => Ok("Unstaged all changes".to_string()),
        Err(_) => run_git(root, &["rm", "-r", "--cached", "-q", "."])
            .map(|_| "Unstaged all changes".to_string()),
    }
}

pub fn amend_commit(root: &Path, message: &str) -> Result<String, String> {
    let message = message.trim();
    let args: Vec<&str> = if message.is_empty() {
        vec!["commit", "--amend", "--no-edit"]
    } else {
        vec!["commit", "--amend", "-m", message]
    };
    run_git(root, &args).map(|out| {
        out.lines()
            .find(|l| l.contains("] "))
            .unwrap_or("Amended commit")
            .trim()
            .to_string()
    })
}

pub fn fetch(root: &Path) -> Result<String, String> {
    run_git(root, &["fetch", "--prune"]).map(|_| "Fetched remote changes".to_string())
}

pub fn pull(root: &Path) -> Result<String, String> {
    let out = run_git(root, &["pull"])?;
    let summary = out
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("Pulled")
        .trim()
        .to_string();
    Ok(summary)
}

pub fn push(root: &Path) -> Result<String, String> {
    match run_git(root, &["push"]) {
        Ok(out) => Ok(out
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("Pushed")
            .trim()
            .to_string()),
        Err(first_err) => {
            // A fresh local branch without an upstream: publish it to origin.
            let branch = run_git(root, &["symbolic-ref", "--short", "HEAD"])?;
            let branch = branch.trim();
            if branch.is_empty() {
                return Err(first_err);
            }
            run_git(root, &["push", "-u", "origin", branch])
                .map(|_| format!("Published branch {branch}"))
                .map_err(|_| first_err)
        }
    }
}

pub fn branches(root: &Path) -> Vec<String> {
    let mut out: Vec<String> = run_git(
        root,
        &["branch", "--format=%(refname:short)", "--sort=-committerdate"],
    )
    .map(|text| {
        text.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect()
    })
    .unwrap_or_default();
    out.sort();
    out.dedup();
    out
}

pub fn checkout_branch(root: &Path, name: &str) -> Result<String, String> {
    if name.trim().is_empty() {
        return Err("empty branch name".into());
    }
    run_git(root, &["checkout", name.trim()]).map(|_| format!("Switched to branch {name}"))
}

pub fn create_branch(root: &Path, name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("empty branch name".into());
    }
    run_git(root, &["checkout", "-b", name]).map(|_| format!("Created and checked out {name}"))
}

pub fn stash_push(root: &Path, message: &str) -> Result<String, String> {
    let message = message.trim();
    let args: Vec<&str> = if message.is_empty() {
        vec!["stash", "push", "--include-untracked"]
    } else {
        vec!["stash", "push", "--include-untracked", "-m", message]
    };
    run_git(root, &args).map(|out| {
        let first = out.lines().next().unwrap_or("Saved stash").trim();
        if first.is_empty() {
            "Saved stash".to_string()
        } else {
            first.to_string()
        }
    })
}

pub fn stash_pop(root: &Path) -> Result<String, String> {
    run_git(root, &["stash", "pop"]).map(|out| {
        let first = out.lines().next().unwrap_or("Popped stash").trim();
        if first.is_empty() {
            "Popped stash".to_string()
        } else {
            first.to_string()
        }
    })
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
