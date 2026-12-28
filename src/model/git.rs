//! Git integration: working-tree status via `git status --porcelain=v1 -z`
//! and the small set of actions the Source Control panel needs.
//!
//! Plain model with no UI: runs `git` in a given directory and returns
//! structured results. All functions are blocking and are called from worker
//! threads by the workbench. Startup only queries status/branch in one
//! process; log and stash lists load separately via [`query_extras`].

use std::path::{Component, Path, PathBuf};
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

fn run_git_command(root: &Path, args: &[&str], c_locale: bool) -> Result<String, String> {
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0");
    if c_locale {
        // Parsed query output (porcelain branch header, line-oriented log and
        // stash lists) must not depend on the user's locale.
        command.env("LC_ALL", "C");
    }
    let output = command.output().map_err(|e| format!("git: {e}"))?;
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

fn run_git(root: &Path, args: &[&str]) -> Result<String, String> {
    run_git_command(root, args, false)
}

/// Run a read-only query whose output is parsed by this module.
fn run_git_query(root: &Path, args: &[&str]) -> Result<String, String> {
    run_git_command(root, args, true)
}

fn non_empty_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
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

fn parse_status_output(out: &str) -> Option<GitStatus> {
    let (header, body) = match out.split_once('\0') {
        Some((header, body)) => (header, body),
        None => (out, ""),
    };
    if !header.starts_with("## ") {
        return None;
    }
    let (branch, upstream, ahead, behind) = parse_branch_header(header);
    let (staged, unstaged, conflicts) = parse_porcelain_z(body);
    Some(GitStatus {
        is_repo: true,
        branch,
        upstream,
        ahead,
        behind,
        staged,
        unstaged,
        conflicts,
        recent_commits: Vec::new(),
        stashes: Vec::new(),
    })
}

/// Query only the branch header and working-tree changes for `root` in one
/// `git status` call. Commit log and stash lists stay empty; load them with
/// [`query_extras`] when the Source Control panel actually needs them.
pub fn query_status_core(root: &Path) -> GitStatus {
    // One `git status --branch` supplies branch, upstream, ahead/behind and
    // the working-tree entries instead of five separate git processes.
    let out = match run_git_query(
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
    parse_status_output(&out).unwrap_or_default()
}

/// Recent commit summaries and stashes, loaded independently from status.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GitExtras {
    pub recent_commits: Vec<String>,
    pub stashes: Vec<String>,
}

fn query_log(root: &Path) -> Vec<String> {
    run_git_query(root, &["log", "--pretty=format:%h %s", "-n", "8"])
        .map(|out| non_empty_lines(&out))
        .unwrap_or_default()
}

fn query_stashes(root: &Path) -> Vec<String> {
    run_git_query(root, &["stash", "list", "-n", "5"])
        .map(|out| non_empty_lines(&out))
        .unwrap_or_default()
}

/// Fetch commit log and stash list. Both commands are independent, so they
/// run concurrently on one scoped helper thread (bounded, joined before
/// return) to keep extra data from adding their latencies together.
pub fn query_extras(root: &Path) -> GitExtras {
    let (recent_commits, stashes) = std::thread::scope(|scope| {
        let log = scope.spawn(|| query_log(root));
        let stashes = query_stashes(root);
        (log.join().unwrap_or_default(), stashes)
    });
    GitExtras {
        recent_commits,
        stashes,
    }
}

/// Query the repository containing `root`: branch, ahead/behind, changes,
/// recent commits and stashes. Startup paths should use [`query_status_core`]
/// and load [`query_extras`] on demand.
pub fn query_status(root: &Path) -> GitStatus {
    let mut status = query_status_core(root);
    if status.is_repo {
        let extras = query_extras(root);
        status.recent_commits = extras.recent_commits;
        status.stashes = extras.stashes;
    }
    status
}

/// Resolve the repository top-level directory containing `root`.
fn repo_top_level(root: &Path) -> Result<PathBuf, String> {
    let out = run_git(root, &["rev-parse", "--show-toplevel"])?;
    let top = out.trim();
    if top.is_empty() {
        return Err("git: repository root not found".into());
    }
    Ok(PathBuf::from(top))
}

/// Join a repo-root-relative path onto the repository top-level, rejecting
/// absolute paths and parent traversal so filesystem deletion stays inside
/// the repository.
fn repo_path(top: &Path, path: &str) -> Result<PathBuf, String> {
    if path.is_empty() {
        return Err("empty path".into());
    }
    let rel = Path::new(path);
    if rel.is_absolute()
        || rel
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
    {
        return Err(format!("path escapes repository: {path}"));
    }
    let full = top.join(rel);
    if full == top {
        return Err(format!("invalid repository path: {path}"));
    }
    Ok(full)
}

pub fn stage(root: &Path, path: &str) -> Result<String, String> {
    let top = repo_top_level(root)?;
    repo_path(&top, path)?;
    run_git(&top, &["add", "--", path]).map(|_| format!("Staged {path}"))
}

pub fn unstage(root: &Path, path: &str) -> Result<String, String> {
    let top = repo_top_level(root)?;
    repo_path(&top, path)?;
    match run_git(&top, &["reset", "-q", "HEAD", "--", path]) {
        Ok(_) => Ok(format!("Unstaged {path}")),
        Err(_) => run_git(&top, &["rm", "--cached", "-q", "--", path])
            .map(|_| format!("Unstaged {path}")),
    }
}

pub fn discard(root: &Path, path: &str, untracked: bool) -> Result<String, String> {
    let top = repo_top_level(root)?;
    let full = repo_path(&top, path)?;
    if untracked {
        let meta = match std::fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!("{path} does not exist"));
            }
            Err(e) => return Err(format!("inspect {path}: {e}")),
        };
        if meta.is_dir() {
            std::fs::remove_dir_all(&full)
                .map_err(|e| format!("delete {path}: {e}"))?;
        } else {
            std::fs::remove_file(&full).map_err(|e| format!("delete {path}: {e}"))?;
        }
        Ok(format!("Deleted {path}"))
    } else {
        run_git(&top, &["checkout", "--", path])
            .map(|_| format!("Discarded changes in {path}"))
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
    let mut out: Vec<String> = run_git_query(
        root,
        &["branch", "--format=%(refname:short)", "--sort=-committerdate"],
    )
    .map(|text| non_empty_lines(&text))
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
    fn parses_branch_headers_and_status_output() {
        let (branch, upstream, ahead, behind) =
            parse_branch_header("## main...origin/main [ahead 2, behind 1]");
        assert_eq!(branch.as_deref(), Some("main"));
        assert_eq!(upstream.as_deref(), Some("origin/main"));
        assert_eq!((ahead, behind), (2, 1));

        let (branch, upstream, ahead, behind) = parse_branch_header("## feature");
        assert_eq!(branch.as_deref(), Some("feature"));
        assert_eq!(upstream, None);
        assert_eq!((ahead, behind), (0, 0));

        let (branch, _, _, _) = parse_branch_header("## No commits yet on develop");
        assert_eq!(branch.as_deref(), Some("develop"));
        let (branch, _, _, _) = parse_branch_header("## HEAD (no branch)");
        assert_eq!(branch.as_deref(), Some("HEAD"));

        let status = parse_status_output("## main...origin/main [ahead 1]\0 M src/a.rs\0")
            .expect("valid status output");
        assert!(status.is_repo);
        assert_eq!(status.branch.as_deref(), Some("main"));
        assert_eq!(status.ahead, 1);
        assert_eq!(status.unstaged.len(), 1);
        assert!(status.recent_commits.is_empty());
        assert!(status.stashes.is_empty());
        assert!(parse_status_output("fatal: not a git repository").is_none());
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
        assert_eq!(st.recent_commits.len(), 1);
        assert!(st.stashes.is_empty());

        // Core status is one query; extras/branches load on demand.
        let core = query_status_core(&dir);
        assert!(core.is_repo);
        assert_eq!(core.branch, st.branch);
        assert!(core.recent_commits.is_empty());
        assert!(core.stashes.is_empty());
        let extras = query_extras(&dir);
        assert_eq!(extras.recent_commits.len(), 1);
        assert!(extras.stashes.is_empty());
        assert!(branches(&dir).contains(core.branch.as_ref().unwrap()));

        std::fs::write(dir.join("a.txt"), "two\n").unwrap();
        stash_push(&dir, "wip").unwrap();
        assert_eq!(query_extras(&dir).stashes.len(), 1);
        assert!(query_status_core(&dir).change_count() == 0);
        stash_pop(&dir).unwrap();
        assert!(query_extras(&dir).stashes.is_empty());
        let st = query_status(&dir);
        assert_eq!(st.unstaged.len(), 1);
        assert_eq!(st.unstaged[0].status, 'M');
        discard(&dir, "a.txt", false).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");

        // Untracked discard deletes the file.
        std::fs::write(dir.join("tmp.txt"), "x\n").unwrap();
        discard(&dir, "tmp.txt", true).unwrap();
        assert!(!dir.join("tmp.txt").exists());
        // Missing untracked paths must report an error.
        assert!(discard(&dir, "tmp.txt", true).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn actions_from_subdirectory_use_repo_root_relative_paths() {
        if !git_available() {
            return;
        }
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("bucode-git-sub-{}-{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("workspace")).unwrap();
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
        let sub = dir.join("workspace");
        std::fs::write(sub.join("a.txt"), "one\n").unwrap();
        let st = query_status(&sub);
        assert!(st.is_repo);
        assert_eq!(st.unstaged.len(), 1);
        assert_eq!(st.unstaged[0].status, '?');
        stage(&sub, "workspace/a.txt").unwrap();
        let st = query_status(&sub);
        assert_eq!(st.staged.len(), 1);
        assert_eq!(st.staged[0].path, "workspace/a.txt");
        unstage(&sub, "workspace/a.txt").unwrap();
        assert!(query_status(&sub).staged.is_empty());
        // Commit baseline, modify and discard through the subdirectory.
        stage(&sub, "workspace/a.txt").unwrap();
        commit(&sub, "initial").unwrap();
        std::fs::write(sub.join("a.txt"), "two\n").unwrap();
        let st = query_status(&sub);
        assert_eq!(st.unstaged.len(), 1);
        assert_eq!(st.unstaged[0].path, "workspace/a.txt");
        discard(&sub, "workspace/a.txt", false).unwrap();
        assert_eq!(std::fs::read_to_string(sub.join("a.txt")).unwrap(), "one\n");
        // Untracked directory is removed; missing path errors.
        std::fs::create_dir_all(sub.join("untracked-dir/nested")).unwrap();
        std::fs::write(sub.join("untracked-dir/nested/x.txt"), "x").unwrap();
        discard(&sub, "workspace/untracked-dir", true).unwrap();
        assert!(!sub.join("untracked-dir").exists());
        assert!(discard(&sub, "workspace/missing.txt", true).is_err());
        assert!(discard(&sub, "../escape.txt", true).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
