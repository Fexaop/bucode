//! Git integration: working-tree status via `git status --porcelain=v1 -z`
//! and the small set of actions the Source Control panel needs.
//!
//! Plain model with no UI: runs `git` in a given directory and returns
//! structured results. All functions are blocking and are called from worker
//! threads by the workbench. Startup only queries status/branch in one
//! process; log and stash lists load separately via [`query_extras`].

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitChange {
    /// Path relative to the repository root, preserving the raw bytes git
    /// reported (filenames are not required to be valid UTF-8).
    pub path: PathBuf,
    /// Previous path for renames/copies.
    pub orig_path: Option<PathBuf>,
    /// Porcelain status letter: M, A, D, R, C, U (conflict), ? (untracked), ...
    pub status: char,
}

/// Multi-step git operation currently in progress (set by conflict/merge state
/// files inside the repository git directory).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitOperation {
    Merge,
    Rebase,
    CherryPick,
    Revert,
    Bisect,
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
    /// In-progress merge/rebase/cherry-pick/revert/bisect, if any.
    pub operation: Option<GitOperation>,
}

impl GitStatus {
    pub fn change_count(&self) -> usize {
        self.staged.len() + self.unstaged.len() + self.conflicts.len()
    }
}

fn git_command(root: &Path, c_locale: bool) -> Command {
    let mut command = Command::new("git");
    // Pass paths through literally so filenames containing glob or pathspec
    // magic characters (for example `*` or `:`) act on exactly that path.
    command
        .arg("--literal-pathspecs")
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        // Background UI commands must never wait on a terminal credential or
        // commit-message prompt (offline / missing-auth repositories).
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .env("GIT_PAGER", "cat");
    if c_locale {
        // Parsed query output (porcelain branch header, line-oriented log and
        // stash lists) must not depend on the user's locale.
        command.env("LC_ALL", "C");
    }
    command
}

/// Run git with arbitrary OS-string arguments and return raw stdout bytes.
fn run_git_raw<I, S>(root: &Path, args: I, c_locale: bool) -> Result<Vec<u8>, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut command = git_command(root, c_locale);
    let mut first: Option<String> = None;
    for arg in args {
        let arg = arg.as_ref();
        if first.is_none() {
            first = Some(arg.to_string_lossy().into_owned());
        }
        command.arg(arg);
    }
    let output = command.output().map_err(|e| format!("git: {e}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if err.is_empty() {
            format!("git {} failed", first.unwrap_or_default())
        } else {
            err
        })
    }
}

fn run_git_command(root: &Path, args: &[&str], c_locale: bool) -> Result<String, String> {
    run_git_raw(root, args.iter().copied(), c_locale)
        .map(|stdout| String::from_utf8_lossy(&stdout).into_owned())
}

/// Run git with arbitrary arguments and feed `stdin` to the process. Used by
/// `git apply --cached` for partial staging; stdin is written on a scoped
/// thread so large patches cannot deadlock against git's stderr pipe.
fn run_git_raw_with_stdin<I, S>(
    root: &Path,
    args: I,
    stdin: &[u8],
    c_locale: bool,
) -> Result<Vec<u8>, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    use std::io::Write;
    use std::process::Stdio;

    let mut command = git_command(root, c_locale);
    let mut first: Option<String> = None;
    for arg in args {
        let arg = arg.as_ref();
        if first.is_none() {
            first = Some(arg.to_string_lossy().into_owned());
        }
        command.arg(arg);
    }
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|e| format!("git: {e}"))?;
    let mut child_stdin = child.stdin.take();
    let output = std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            if let Some(mut pipe) = child_stdin.take() {
                let _ = pipe.write_all(stdin);
            }
        });
        let output = child.wait_with_output();
        let _ = writer.join();
        output
    })
    .map_err(|e| format!("git: {e}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if err.is_empty() {
            format!("git {} failed", first.unwrap_or_default())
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

#[cfg(unix)]
fn git_path_from_bytes(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    PathBuf::from(OsString::from_vec(bytes.to_vec()))
}

#[cfg(not(unix))]
fn git_path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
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
/// conflicted lists. Paths are kept as raw bytes so non-UTF-8 filenames round
/// trip through stage/unstage/discard and open actions unchanged.
pub fn parse_porcelain_z(input: impl AsRef<[u8]>) -> (Vec<GitChange>, Vec<GitChange>, Vec<GitChange>) {
    let input = input.as_ref();
    let mut staged = Vec::new();
    let mut unstaged = Vec::new();
    let mut conflicts = Vec::new();
    let tokens: Vec<&[u8]> = input.split(|b| *b == 0).collect();
    let mut i = 0usize;
    while i < tokens.len() {
        let entry = tokens[i];
        i += 1;
        if entry.is_empty() {
            continue;
        }
        // `XY PATH`: two ASCII status bytes, a space, then the raw path.
        // Ignore malformed entries instead of emitting empty paths.
        if entry.len() < 4 || entry[2] != b' ' || !entry[..3].is_ascii() {
            continue;
        }
        let x = entry[0] as char;
        let y = entry[1] as char;
        let path = git_path_from_bytes(&entry[3..]);
        let is_rename = matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C');
        let orig_path = if is_rename {
            // With `-z` renames/copies emit the original path as the next
            // NUL-terminated token, unquoted like the new path.
            let orig = tokens.get(i).copied();
            if orig.is_some() {
                i += 1;
            }
            orig.filter(|raw| !raw.is_empty())
                .map(git_path_from_bytes)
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
    if let Some(branch) = rest
        .strip_prefix("No commits yet on ")
        .or_else(|| rest.strip_prefix("Initial commit on "))
    {
        let branch = branch.trim();
        return (
            if branch.is_empty() {
                None
            } else {
                Some(branch.to_string())
            },
            None,
            0,
            0,
        );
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

fn parse_status_output(out: impl AsRef<[u8]>) -> Option<GitStatus> {
    let out = out.as_ref();
    let (header, body) = match out.iter().position(|b| *b == 0) {
        Some(pos) => (&out[..pos], &out[pos + 1..]),
        None => (out, &[][..]),
    };
    let header = String::from_utf8_lossy(header);
    if !header.starts_with("## ") {
        return None;
    }
    let (branch, upstream, ahead, behind) = parse_branch_header(&header);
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
        operation: None,
    })
}

/// Resolve the repository git directory containing `root` without spawning
/// git. Handles both regular `.git` directories and worktree/submodule
/// `gitdir:` pointer files.
fn resolve_git_dir(root: &Path) -> Option<PathBuf> {
    for ancestor in root.ancestors() {
        let dotgit = ancestor.join(".git");
        if dotgit.is_dir() {
            return Some(dotgit);
        }
        if dotgit.is_file() {
            let content = std::fs::read_to_string(&dotgit).ok()?;
            let rest = content.trim().strip_prefix("gitdir:")?.trim();
            if rest.is_empty() {
                return None;
            }
            let path = Path::new(rest);
            return Some(if path.is_absolute() {
                path.to_path_buf()
            } else {
                ancestor.join(path)
            });
        }
    }
    None
}

/// Detect an in-progress sequencer operation from repository state files.
fn detect_operation(root: &Path) -> Option<GitOperation> {
    let dir = resolve_git_dir(root)?;
    if dir.join("rebase-merge").exists() || dir.join("rebase-apply").exists() {
        Some(GitOperation::Rebase)
    } else if dir.join("MERGE_HEAD").exists() {
        Some(GitOperation::Merge)
    } else if dir.join("CHERRY_PICK_HEAD").exists() {
        Some(GitOperation::CherryPick)
    } else if dir.join("REVERT_HEAD").exists() {
        Some(GitOperation::Revert)
    } else if dir.join("BISECT_LOG").exists() {
        Some(GitOperation::Bisect)
    } else {
        None
    }
}

/// Query only the branch header and working-tree changes for `root` in one
/// `git status` call. Commit log and stash lists stay empty; load them with
/// [`query_extras`] when the Source Control panel actually needs them.
pub fn query_status_core(root: &Path) -> GitStatus {
    // One `git status --branch` supplies branch, upstream, ahead/behind and
    // the working-tree entries instead of five separate git processes.
    let out = match run_git_raw(
        root,
        [
            "status",
            "--porcelain=v1",
            "-z",
            "--branch",
            "--untracked-files=normal",
        ],
        true,
    ) {
        Ok(out) => out,
        Err(_) => return GitStatus::default(),
    };
    let mut status = parse_status_output(&out).unwrap_or_default();
    if status.is_repo {
        status.operation = detect_operation(root);
    }
    status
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
    let out = run_git_raw(root, ["rev-parse", "--show-toplevel"], false)?;
    // Strip only the line terminator so a repository path ending in whitespace
    // (or containing non-UTF-8 bytes) is preserved.
    let mut bytes = out.as_slice();
    while let Some((last, rest)) = bytes.split_last() {
        if *last == b'\n' || *last == b'\r' {
            bytes = rest;
        } else {
            break;
        }
    }
    if bytes.is_empty() {
        return Err("git: repository root not found".into());
    }
    Ok(git_path_from_bytes(bytes))
}

/// Resolve a repository-root-relative status path against the folder the
/// workspace was opened at. Walks up to the nearest `.git` marker (directory
/// or worktree file) without spawning git, so click handling stays cheap even
/// when the workspace is a subdirectory of the repository.
pub fn resolve_workspace_path(
    workspace_root: &Path,
    repo_relative: impl AsRef<Path>,
) -> PathBuf {
    let repo_relative = repo_relative.as_ref();
    for ancestor in workspace_root.ancestors() {
        if ancestor.join(".git").exists() {
            return ancestor.join(repo_relative);
        }
    }
    workspace_root.join(repo_relative)
}

/// Join a repo-root-relative path onto the repository top-level, rejecting
/// absolute paths and parent traversal so filesystem deletion stays inside
/// the repository.
fn repo_path(top: &Path, path: &Path) -> Result<PathBuf, String> {
    // Drop trailing slashes git uses for untracked directory entries; keeping
    // them on the joined path would make `symlink_metadata` follow a symlink.
    // `components()` also normalizes them without touching raw bytes.
    let rel: PathBuf = path.components().collect();
    if rel.as_os_str().is_empty() {
        return Err("empty path".into());
    }
    if rel.is_absolute()
        || rel
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
    {
        return Err(format!("path escapes repository: {}", path.display()));
    }
    let full = top.join(&rel);
    if full == top {
        return Err(format!("invalid repository path: {}", path.display()));
    }
    Ok(full)
}

/// Resolve the repository top-level directory for `root`.
pub fn repo_root(root: &Path) -> Result<PathBuf, String> {
    repo_top_level(root)
}

/// Read a file from the index (`git show :path`). Returns `None` when the
/// path is not in the index yet (for example an untracked file).
pub fn index_file(root: &Path, path: impl AsRef<Path>) -> Result<Option<String>, String> {
    let path = path.as_ref();
    let top = repo_top_level(root)?;
    repo_path(&top, path)?;
    let mut spec = OsString::from(":");
    spec.push(path.as_os_str());
    match run_git_raw(
        &top,
        [OsStr::new("show"), spec.as_os_str()],
        false,
    ) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(_) => Ok(None),
    }
}

/// Read a file from `HEAD` (`git show HEAD:path`). Returns `None` for files
/// that do not exist in `HEAD` (new files or an unborn branch).
pub fn head_file(root: &Path, path: impl AsRef<Path>) -> Result<Option<String>, String> {
    let path = path.as_ref();
    let top = repo_top_level(root)?;
    repo_path(&top, path)?;
    let mut spec = OsString::from("HEAD:");
    spec.push(path.as_os_str());
    match run_git_raw(
        &top,
        [OsStr::new("show"), spec.as_os_str()],
        false,
    ) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(_) => Ok(None),
    }
}

/// Apply a unified diff patch to the Git index only. `reverse` reverts the
/// change in the index (used for partial unstaging).
pub fn apply_patch_cached(
    root: &Path,
    patch: &str,
    reverse: bool,
) -> Result<(), String> {
    let top = repo_top_level(root)?;
    let mut args: Vec<&OsStr> = vec![
        OsStr::new("apply"),
        OsStr::new("--cached"),
        OsStr::new("--whitespace=nowarn"),
    ];
    if reverse {
        args.push(OsStr::new("--reverse"));
    }
    args.push(OsStr::new("-"));
    run_git_raw_with_stdin(&top, args, patch.as_bytes(), false).map(|_| ())
}

/// Stage one hunk patch into the index.
pub fn stage_patch(root: &Path, patch: &str) -> Result<String, String> {
    apply_patch_cached(root, patch, false).map(|()| "Staged hunk".to_string())
}

/// Unstage one hunk patch from the index.
pub fn unstage_patch(root: &Path, patch: &str) -> Result<String, String> {
    apply_patch_cached(root, patch, true).map(|()| "Unstaged hunk".to_string())
}

pub fn stage(root: &Path, path: impl AsRef<Path>) -> Result<String, String> {
    let path = path.as_ref();
    let top = repo_top_level(root)?;
    repo_path(&top, path)?;
    run_git_raw(
        &top,
        [OsStr::new("add"), OsStr::new("--"), path.as_os_str()],
        false,
    )
    .map(|_| format!("Staged {}", path.display()))
}

pub fn unstage(root: &Path, path: impl AsRef<Path>) -> Result<String, String> {
    unstage_change(root, path, None)
}

/// Unstage a status entry. Renames/copies need both the new path and the
/// original path reset; resetting only the new path leaves the old path's
/// staged deletion behind.
pub fn unstage_change(
    root: &Path,
    path: impl AsRef<Path>,
    orig_path: Option<&Path>,
) -> Result<String, String> {
    let path = path.as_ref();
    let top = repo_top_level(root)?;
    repo_path(&top, path)?;
    if let Some(orig) = orig_path {
        repo_path(&top, orig)?;
    }
    let reset = |prefix: &[&str]| -> Result<(), String> {
        let mut args: Vec<&OsStr> = prefix.iter().map(OsStr::new).collect();
        args.push(OsStr::new("--"));
        args.push(path.as_os_str());
        if let Some(orig) = orig_path {
            args.push(orig.as_os_str());
        }
        run_git_raw(&top, args, false).map(|_| ())
    };
    match reset(&["reset", "-q", "HEAD"]) {
        Ok(()) => Ok(format!("Unstaged {}", path.display())),
        Err(_) => reset(&["rm", "--cached", "-q"])
            .map(|_| format!("Unstaged {}", path.display())),
    }
}

pub fn discard(root: &Path, path: impl AsRef<Path>, untracked: bool) -> Result<String, String> {
    let path = path.as_ref();
    let display = path.display().to_string();
    let top = repo_top_level(root)?;
    let full = repo_path(&top, path)?;
    if untracked {
        // Reject paths whose parent traverses a symlink out of the
        // repository before deleting anything; the final component itself may
        // be a symlink (which is removed, not followed).
        if let Some(parent) = full.parent() {
            let parent = match parent.canonicalize() {
                Ok(parent) => parent,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(format!("{display} does not exist"));
                }
                Err(e) => return Err(format!("inspect {display}: {e}")),
            };
            let top_canon = top
                .canonicalize()
                .map_err(|e| format!("inspect repository root: {e}"))?;
            if !parent.starts_with(&top_canon) {
                return Err(format!("path escapes repository: {display}"));
            }
        }
        let meta = match std::fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!("{display} does not exist"));
            }
            Err(e) => return Err(format!("inspect {display}: {e}")),
        };
        if meta.is_dir() {
            std::fs::remove_dir_all(&full)
                .map_err(|e| format!("delete {display}: {e}"))?;
        } else {
            std::fs::remove_file(&full).map_err(|e| format!("delete {display}: {e}"))?;
        }
        Ok(format!("Deleted {display}"))
    } else {
        run_git_raw(
            &top,
            [OsStr::new("checkout"), OsStr::new("--"), path.as_os_str()],
            false,
        )
        .map(|_| format!("Discarded changes in {display}"))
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
            // Only fall back to publishing to origin for a branch with no
            // upstream. Otherwise the failure is a real push error (offline,
            // auth, rejected non-fast-forward) and retrying would double the
            // network wait.
            let has_upstream = run_git_query(
                root,
                &[
                    "rev-parse",
                    "--abbrev-ref",
                    "--symbolic-full-name",
                    "@{upstream}",
                ],
            )
            .map(|out| !out.trim().is_empty())
            .unwrap_or(false);
            if has_upstream {
                return Err(first_err);
            }
            let branch = run_git(root, &["symbolic-ref", "--short", "HEAD"])
                .map_err(|_| first_err.clone())?;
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

fn validate_branch_name(name: &str) -> Result<&str, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("empty branch name".into());
    }
    if name.starts_with('-') || name.chars().any(|c| c.is_control()) {
        return Err(format!("invalid branch name: {name}"));
    }
    Ok(name)
}

pub fn checkout_branch(root: &Path, name: &str) -> Result<String, String> {
    let name = validate_branch_name(name)?;
    run_git(root, &["checkout", name]).map(|_| format!("Switched to branch {name}"))
}

pub fn create_branch(root: &Path, name: &str) -> Result<String, String> {
    let name = validate_branch_name(name)?;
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

/// Build a safe `stash@{N}` ref; only digits are interpolated.
fn stash_spec(index: Option<usize>) -> String {
    format!("stash@{{{}}}", index.unwrap_or(0))
}

fn stash_result(out: String, fallback: &str) -> String {
    let first = out.lines().next().unwrap_or(fallback).trim();
    if first.is_empty() {
        fallback.to_string()
    } else {
        first.to_string()
    }
}

pub fn stash_apply(root: &Path, index: Option<usize>) -> Result<String, String> {
    let spec = stash_spec(index);
    run_git(root, &["stash", "apply", &spec])
        .map(|out| stash_result(out, &format!("Applied {spec}")))
}

pub fn stash_pop_at(root: &Path, index: Option<usize>) -> Result<String, String> {
    let spec = stash_spec(index);
    run_git(root, &["stash", "pop", &spec])
        .map(|out| stash_result(out, &format!("Popped {spec}")))
}

pub fn stash_pop(root: &Path) -> Result<String, String> {
    stash_pop_at(root, None)
}

pub fn stash_drop(root: &Path, index: usize) -> Result<String, String> {
    let spec = stash_spec(Some(index));
    run_git(root, &["stash", "drop", &spec])
        .map(|out| stash_result(out, &format!("Dropped {spec}")))
}

/// Merge another branch into the current branch. A conflict is a successful
/// operation state (the repository is now mid-merge) rather than an error.
pub fn merge_branch(root: &Path, name: &str) -> Result<String, String> {
    let name = validate_branch_name(name)?;
    match run_git(root, &["merge", "--no-edit", name]) {
        Ok(out) => Ok(stash_result(out, &format!("Merged {name}"))),
        Err(error) => {
            if detect_operation(root) == Some(GitOperation::Merge) {
                Ok(format!("Merge of {name} stopped with conflicts"))
            } else {
                Err(error)
            }
        }
    }
}

pub fn merge_abort(root: &Path) -> Result<String, String> {
    run_git(root, &["merge", "--abort"]).map(|_| "Aborted merge".to_string())
}

pub fn rebase_onto(root: &Path, name: &str) -> Result<String, String> {
    let name = validate_branch_name(name)?;
    match run_git(root, &["rebase", name]) {
        Ok(out) => Ok(stash_result(out, &format!("Rebased onto {name}"))),
        Err(error) => {
            if detect_operation(root) == Some(GitOperation::Rebase) {
                Ok(format!(
                    "Rebase onto {name} stopped with conflicts; resolve and continue or abort"
                ))
            } else {
                Err(error)
            }
        }
    }
}

fn rebase_step(root: &Path, args: &[&str], fallback: &str) -> Result<String, String> {
    match run_git(root, args) {
        Ok(out) => Ok(stash_result(out, fallback)),
        Err(error) => {
            if detect_operation(root) == Some(GitOperation::Rebase) {
                Ok("Rebase still in progress".to_string())
            } else {
                Err(error)
            }
        }
    }
}

pub fn rebase_continue(root: &Path) -> Result<String, String> {
    rebase_step(root, &["rebase", "--continue"], "Rebase continued")
}

pub fn rebase_skip(root: &Path) -> Result<String, String> {
    rebase_step(root, &["rebase", "--skip"], "Skipped rebase commit")
}

pub fn rebase_abort(root: &Path) -> Result<String, String> {
    run_git(root, &["rebase", "--abort"]).map(|_| "Aborted rebase".to_string())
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
        assert!(staged.iter().any(|c| c.path == Path::new("new.rs") && c.status == 'A' && c.orig_path.is_none()));
        assert!(staged.iter().any(|c| c.path == Path::new("src/b.rs") && c.status == 'M'));
        let renamed = staged.iter().find(|c| c.status == 'R').unwrap();
        assert_eq!(renamed.path, Path::new("newname.rs"));
        assert_eq!(renamed.orig_path.as_deref(), Some(Path::new("oldname.rs")));
        assert!(staged.iter().any(|c| c.path == Path::new("gone.rs") && c.status == 'D'));
        assert_eq!(unstaged.len(), 3, "{unstaged:?}");
        assert_eq!(unstaged[0], GitChange { path: PathBuf::from("src/a.rs"), orig_path: None, status: 'M' });
        assert!(unstaged.iter().any(|c| c.path == Path::new("src/b.rs") && c.status == 'M'));
        assert!(unstaged.iter().any(|c| c.path == Path::new("untracked.txt") && c.status == '?'));
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].status, 'U');
        assert!(conflicts[0].path == Path::new("conflict.rs"));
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

        // Apply and drop a specific stash entry.
        std::fs::write(dir.join("a.txt"), "three\n").unwrap();
        stash_push(&dir, "first").unwrap();
        std::fs::write(dir.join("a.txt"), "four\n").unwrap();
        stash_push(&dir, "second").unwrap();
        let stashes = query_extras(&dir).stashes;
        assert_eq!(stashes.len(), 2, "{stashes:?}");
        stash_apply(&dir, Some(1)).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "three\n");
        discard(&dir, "a.txt", false).unwrap();
        stash_drop(&dir, 1).unwrap();
        assert_eq!(query_extras(&dir).stashes.len(), 1);
        discard(&dir, "a.txt", false).unwrap();
        stash_pop_at(&dir, Some(0)).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "four\n");
        discard(&dir, "a.txt", false).unwrap();

        // Merge a branch and detect the in-progress operation on conflict.
        let main_branch = query_status_core(&dir).branch.unwrap();
        create_branch(&dir, "topic").unwrap();
        std::fs::write(dir.join("a.txt"), "topic\n").unwrap();
        stage(&dir, "a.txt").unwrap();
        commit(&dir, "topic change").unwrap();
        checkout_branch(&dir, &main_branch).unwrap();
        std::fs::write(dir.join("a.txt"), "main\n").unwrap();
        stage(&dir, "a.txt").unwrap();
        commit(&dir, "main change").unwrap();
        let merged = merge_branch(&dir, "topic").unwrap();
        assert!(merged.contains("conflicts"), "{merged}");
        let st = query_status_core(&dir);
        assert_eq!(st.operation, Some(GitOperation::Merge));
        assert_eq!(st.conflicts.len(), 1);
        merge_abort(&dir).unwrap();
        assert_eq!(query_status_core(&dir).operation, None);

        // Rebase detects conflicts and can be continued after resolving.
        create_branch(&dir, "feature").unwrap();
        std::fs::write(dir.join("a.txt"), "feature\n").unwrap();
        stage(&dir, "a.txt").unwrap();
        commit(&dir, "feature change").unwrap();
        checkout_branch(&dir, &main_branch).unwrap();
        std::fs::write(dir.join("a.txt"), "main2\n").unwrap();
        stage(&dir, "a.txt").unwrap();
        commit(&dir, "main change 2").unwrap();
        checkout_branch(&dir, "feature").unwrap();
        let rebased = rebase_onto(&dir, &main_branch).unwrap();
        assert!(rebased.contains("conflicts"), "{rebased}");
        assert_eq!(query_status_core(&dir).operation, Some(GitOperation::Rebase));
        rebase_abort(&dir).unwrap();
        assert_eq!(query_status_core(&dir).operation, None);
        checkout_branch(&dir, &main_branch).unwrap();
        // Clean rebase onto main succeeds.
        rebase_onto(&dir, &main_branch).unwrap();
        assert_eq!(query_status_core(&dir).operation, None);
        rebase_abort(&dir).ok();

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
        assert_eq!(st.staged[0].path, Path::new("workspace/a.txt"));
        unstage(&sub, "workspace/a.txt").unwrap();
        assert!(query_status(&sub).staged.is_empty());
        // Commit baseline, modify and discard through the subdirectory.
        stage(&sub, "workspace/a.txt").unwrap();
        commit(&sub, "initial").unwrap();
        std::fs::write(sub.join("a.txt"), "two\n").unwrap();
        let st = query_status(&sub);
        assert_eq!(st.unstaged.len(), 1);
        assert_eq!(st.unstaged[0].path, Path::new("workspace/a.txt"));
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

    fn init_test_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        for args in [
            vec!["init", "-q", "--template="],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test"],
            vec!["config", "commit.gpgsign", "false"],
            vec!["config", "core.autocrlf", "false"],
        ] {
            let ok = Command::new("git")
                .args(&args)
                .current_dir(dir)
                .status()
                .unwrap();
            assert!(ok.success(), "git {args:?}");
        }
    }

    #[test]
    fn parses_renames_copies_untracked_and_all_conflicts() {
        let input = concat!(
            "R  new name.rs\0old name.rs\0",
            "C  copy.rs\0source.rs\0",
            "RM mod-rename.rs\0mod-orig.rs\0",
            "?? dir/\0",
            "?? tab\tfile\0",
            "!! ignored\0",
            "DD dd.rs\0AU au.rs\0UD ud.rs\0UA ua.rs\0DU du.rs\0AA aa.rs\0UU uu.rs\0",
            " M plain.rs\0",
        );
        let (staged, unstaged, conflicts) = parse_porcelain_z(input);
        assert_eq!(staged.len(), 3, "{staged:?}");
        assert_eq!(
            staged[0],
            GitChange {
                path: PathBuf::from("new name.rs"),
                orig_path: Some(PathBuf::from("old name.rs")),
                status: 'R',
            }
        );
        assert_eq!(
            staged[1],
            GitChange {
                path: PathBuf::from("copy.rs"),
                orig_path: Some(PathBuf::from("source.rs")),
                status: 'C',
            }
        );
        assert_eq!(
            staged[2],
            GitChange {
                path: PathBuf::from("mod-rename.rs"),
                orig_path: Some(PathBuf::from("mod-orig.rs")),
                status: 'R',
            }
        );
        assert_eq!(unstaged.len(), 4, "{unstaged:?}");
        assert_eq!(unstaged[0].path, Path::new("mod-rename.rs"));
        assert_eq!(unstaged[0].status, 'M');
        assert_eq!(unstaged[0].orig_path.as_deref(), Some(Path::new("mod-orig.rs")));
        assert_eq!(unstaged[1].path, Path::new("dir/"));
        assert_eq!(unstaged[1].status, '?');
        assert_eq!(unstaged[2].path, Path::new("tab\tfile"));
        assert_eq!(unstaged[3].path, Path::new("plain.rs"));
        assert_eq!(conflicts.len(), 7, "{conflicts:?}");
        assert!(conflicts.iter().all(|c| c.status == 'U'));
        assert_eq!(
            conflicts.iter().map(|c| c.path.as_path()).collect::<Vec<_>>(),
            [Path::new("dd.rs"), Path::new("au.rs"), Path::new("ud.rs"), Path::new("ua.rs"), Path::new("du.rs"), Path::new("aa.rs"), Path::new("uu.rs")]
        );
        assert!(parse_porcelain_z("").0.is_empty());
    }

    #[test]
    fn skips_malformed_porcelain_entries_without_panicking() {
        let input = "bad\0M  \0abc xyz\0éM path\0 M good.txt\0";
        let (staged, unstaged, conflicts) = parse_porcelain_z(input);
        assert!(staged.is_empty());
        assert!(conflicts.is_empty());
        assert_eq!(
            unstaged,
            vec![GitChange {
                path: PathBuf::from("good.txt"),
                orig_path: None,
                status: 'M',
            }]
        );
    }

    #[test]
    fn parses_unborn_detached_gone_and_reordered_tracking_headers() {
        let (branch, upstream, ahead, behind) = parse_branch_header("## Initial commit on trunk");
        assert_eq!(branch.as_deref(), Some("trunk"));
        assert_eq!(upstream, None);
        assert_eq!((ahead, behind), (0, 0));
        let (branch, upstream, ahead, behind) =
            parse_branch_header("## work...upstream/work [behind 3, ahead 2]");
        assert_eq!(branch.as_deref(), Some("work"));
        assert_eq!(upstream.as_deref(), Some("upstream/work"));
        assert_eq!((ahead, behind), (2, 3));
        let (branch, upstream, ahead, behind) =
            parse_branch_header("## main...origin/main [gone]");
        assert_eq!(branch.as_deref(), Some("main"));
        assert_eq!(upstream.as_deref(), Some("origin/main"));
        assert_eq!((ahead, behind), (0, 0));
        let status = parse_status_output("## No commits yet on main\0?? a\0").unwrap();
        assert_eq!(status.branch.as_deref(), Some("main"));
        assert_eq!(status.unstaged.len(), 1);
    }

    #[test]
    fn literal_pathspecs_deleted_renames_and_untracked_directories() {
        if !git_available() {
            return;
        }
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!("bucode-git-paths-{}-{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&root);
        init_test_repo(&root);

        std::fs::write(root.join("glob*.txt"), "a\n").unwrap();
        std::fs::write(root.join("glob-match.txt"), "b\n").unwrap();
        std::fs::write(root.join(":colon.txt"), "c\n").unwrap();
        std::fs::write(root.join("space name.txt"), "v1\n").unwrap();

        // A literal wildcard filename must not stage the lookalike file.
        stage(&root, "glob*.txt").unwrap();
        let st = query_status(&root);
        assert_eq!(st.staged.len(), 1, "{st:?}");
        assert_eq!(st.staged[0].path, Path::new("glob*.txt"));
        assert!(st.unstaged.iter().any(|c| c.path == Path::new("glob-match.txt") && c.status == '?'));
        unstage(&root, "glob*.txt").unwrap();
        // Pathspec-magic colon filename.
        stage(&root, ":colon.txt").unwrap();
        assert_eq!(query_status(&root).staged[0].path, Path::new(":colon.txt"));
        unstage(&root, ":colon.txt").unwrap();

        for path in ["glob*.txt", ":colon.txt", "glob-match.txt", "space name.txt"] {
            stage(&root, path).unwrap();
        }
        commit(&root, "base").unwrap();
        assert_eq!(query_status(&root).change_count(), 0);

        // Modify and discard a tracked file with a space in its name.
        std::fs::write(root.join("space name.txt"), "v2\n").unwrap();
        let st = query_status(&root);
        assert_eq!(st.unstaged.len(), 1);
        assert_eq!(st.unstaged[0].path, Path::new("space name.txt"));
        assert_eq!(st.unstaged[0].status, 'M');
        discard(&root, "space name.txt", false).unwrap();
        assert_eq!(std::fs::read_to_string(root.join("space name.txt")).unwrap(), "v1\n");

        // Rename with spaces reports the new path and original path.
        let mv = Command::new("git")
            .args(["mv", "space name.txt", "renamed name.txt"])
            .current_dir(&root)
            .status()
            .unwrap();
        assert!(mv.success());
        let st = query_status(&root);
        let renamed = st.staged.iter().find(|c| c.status == 'R').expect("rename");
        assert_eq!(renamed.path, Path::new("renamed name.txt"));
        assert_eq!(renamed.orig_path.as_deref(), Some(Path::new("space name.txt")));
        unstage_change(&root, "renamed name.txt", Some(Path::new("space name.txt"))).unwrap();
        let st = query_status(&root);
        assert!(st.staged.is_empty(), "{st:?}");
        assert!(st
            .unstaged
            .iter()
            .any(|c| c.path == Path::new("space name.txt") && c.status == 'D'));
        assert!(st
            .unstaged
            .iter()
            .any(|c| c.path == Path::new("renamed name.txt") && c.status == '?'));
        discard(&root, "space name.txt", false).unwrap();
        discard(&root, "renamed name.txt", true).unwrap();

        // Deleted tracked files can be discarded or staged/unstaged.
        std::fs::remove_file(root.join("space name.txt")).unwrap();
        let st = query_status(&root);
        assert!(st
            .unstaged
            .iter()
            .any(|c| c.path == Path::new("space name.txt") && c.status == 'D'));
        discard(&root, "space name.txt", false).unwrap();
        assert_eq!(std::fs::read_to_string(root.join("space name.txt")).unwrap(), "v1\n");
        std::fs::remove_file(root.join("space name.txt")).unwrap();
        stage(&root, "space name.txt").unwrap();
        let st = query_status(&root);
        assert!(st.staged.iter().any(|c| c.path == Path::new("space name.txt") && c.status == 'D'));
        unstage(&root, "space name.txt").unwrap();
        discard(&root, "space name.txt", false).unwrap();

        // Untracked directories arrive as `dir/`; staging and discarding them
        // still resolves exact paths.
        std::fs::create_dir_all(root.join("untracked dir/nested")).unwrap();
        std::fs::write(root.join("untracked dir/nested/x.txt"), "x\n").unwrap();
        let st = query_status(&root);
        assert!(st
            .unstaged
            .iter()
            .any(|c| c.path == Path::new("untracked dir/") && c.status == '?'));
        stage(&root, "untracked dir/").unwrap();
        let st = query_status(&root);
        assert!(st
            .staged
            .iter()
            .any(|c| c.path == Path::new("untracked dir/nested/x.txt") && c.status == 'A'));
        unstage(&root, "untracked dir/nested/x.txt").unwrap();
        discard(&root, "untracked dir/", true).unwrap();
        assert!(!root.join("untracked dir").exists());

        #[cfg(unix)]
        {
            let outside = root.with_extension("outside");
            let _ = std::fs::remove_dir_all(&outside);
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join("sentinel.txt"), "keep\n").unwrap();
            std::os::unix::fs::symlink(&outside, root.join("escape-link")).unwrap();
            assert!(discard(&root, "escape-link/sentinel.txt", true).is_err());
            assert_eq!(
                std::fs::read_to_string(outside.join("sentinel.txt")).unwrap(),
                "keep\n"
            );
            // Removing the symlink itself is allowed and must not touch its target.
            discard(&root, "escape-link", true).unwrap();
            assert!(!root.join("escape-link").exists());
            assert_eq!(
                std::fs::read_to_string(outside.join("sentinel.txt")).unwrap(),
                "keep\n"
            );
            let _ = std::fs::remove_dir_all(&outside);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_survive_status_and_actions() {
        use std::os::unix::ffi::OsStringExt;
        if !git_available() {
            return;
        }
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!("bucode-git-raw-{}-{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&root);
        init_test_repo(&root);
        let raw_name = OsString::from_vec(vec![
            b'n', b'o', b'n', b'u', b't', b'f', 0xff, b'-', b'8', b'.', b't', b'x', b't',
        ]);
        let raw_path = PathBuf::from(&raw_name);
        std::fs::write(root.join(&raw_path), "x\n").unwrap();

        let st = query_status(&root);
        assert_eq!(st.unstaged.len(), 1, "{st:?}");
        assert_eq!(st.unstaged[0].status, '?');
        assert_eq!(st.unstaged[0].path.as_os_str(), raw_name.as_os_str());

        stage(&root, &st.unstaged[0].path).unwrap();
        let st = query_status(&root);
        assert_eq!(st.staged.len(), 1);
        assert_eq!(st.staged[0].path.as_os_str(), raw_name.as_os_str());
        unstage(&root, st.staged[0].path.clone()).unwrap();
        assert!(query_status(&root).staged.is_empty());

        discard(&root, &raw_path, true).unwrap();
        assert!(!root.join(&raw_path).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn partial_staging_applies_and_reverses_single_hunk_in_index() {
        if !git_available() {
            return;
        }
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("bucode-git-partial-{}-{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        init_test_repo(&dir);
        std::fs::write(dir.join("a.txt"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
        stage(&dir, "a.txt").unwrap();
        commit(&dir, "initial").unwrap();

        std::fs::write(dir.join("a.txt"), "one\nTWO\nthree\nfour\nFIVE\n").unwrap();
        let old = index_file(&dir, "a.txt").unwrap().unwrap();
        let new = std::fs::read_to_string(dir.join("a.txt")).unwrap();
        let diff = crate::model::diff::LineDiff::from_texts(&old, &new);
        assert_eq!(diff.hunks.len(), 2);
        let patch = diff.hunk_patch(0, "a/a.txt", "b/a.txt", 3).unwrap();
        stage_patch(&dir, &patch).unwrap();
        let staged_text = index_file(&dir, "a.txt").unwrap().unwrap();
        assert_eq!(staged_text, "one\nTWO\nthree\nfour\nfive\n");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "one\nTWO\nthree\nfour\nFIVE\n"
        );
        let status = query_status_core(&dir);
        assert_eq!(status.staged.len(), 1, "{status:?}");
        assert_eq!(status.unstaged.len(), 1, "{status:?}");

        // Reverse the staged hunk against HEAD to unstage just that hunk.
        let head = head_file(&dir, "a.txt").unwrap().unwrap();
        let staged_diff = crate::model::diff::LineDiff::from_texts(&head, &staged_text);
        assert_eq!(staged_diff.hunks.len(), 1);
        let patch = staged_diff.hunk_patch(0, "a/a.txt", "b/a.txt", 3).unwrap();
        unstage_patch(&dir, &patch).unwrap();
        assert_eq!(
            index_file(&dir, "a.txt").unwrap().unwrap(),
            "one\ntwo\nthree\nfour\nfive\n"
        );
        assert!(query_status_core(&dir).staged.is_empty());

        // Untracked files have no index or HEAD blob.
        assert_eq!(index_file(&dir, "new.txt").unwrap(), None);
        assert_eq!(head_file(&dir, "new.txt").unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_status_paths_for_subdirectory_workspaces() {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!("bucode-git-resolve-{}-{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        let sub = repo.join("workspace");
        std::fs::create_dir_all(sub.join("nested")).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        assert_eq!(
            resolve_workspace_path(&sub, "workspace/nested/a.txt"),
            sub.join("nested/a.txt")
        );
        assert_eq!(
            resolve_workspace_path(&repo, Path::new("workspace/nested/a.txt")),
            sub.join("nested/a.txt")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_option_like_branch_names_and_publishes_new_branch() {
        if !git_available() {
            return;
        }
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!("bucode-git-push-{}-{}", std::process::id(), n));
        let remote = root.with_extension("remote");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&remote);
        init_test_repo(&root);
        std::fs::create_dir_all(&remote).unwrap();
        let bare = Command::new("git")
            .args(["init", "-q", "--bare", "--template="])
            .arg(&remote)
            .status()
            .unwrap();
        assert!(bare.success());
        let add_remote = Command::new("git")
            .args(["remote", "add", "origin"])
            .arg(&remote)
            .current_dir(&root)
            .status()
            .unwrap();
        assert!(add_remote.success());

        assert!(checkout_branch(&root, "-f").is_err());
        assert!(create_branch(&root, "--orphan").is_err());
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        stage(&root, "a.txt").unwrap();
        commit(&root, "initial").unwrap();
        let branch = query_status(&root).branch.unwrap();
        // Force the first `git push` to fail so the publish fallback runs even
        // when the developer's global config enables `push.autoSetupRemote`.
        let set_push_default = |value: &str| {
            let ok = Command::new("git")
                .args(["config", "push.default", value])
                .current_dir(&root)
                .status()
                .unwrap();
            assert!(ok.success());
        };
        set_push_default("nothing");
        let published = push(&root).unwrap();
        assert_eq!(published, format!("Published branch {branch}"));
        set_push_default("simple");
        // A second push now has an upstream and succeeds normally.
        assert!(push(&root).is_ok());

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&remote);
    }
}
