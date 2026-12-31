//! Sources Control panel: git status refresh (background), stage/unstage/
//! discard/commit actions, commit-message input and the sidebar list.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::thread;

use blenderui::prelude::*;

use crate::model::blame::BlameFile;
use crate::model::git::{self, GitChange, GitOperation};
use crate::model::keymap::KeyContext;
use crate::model::quick_diff::{self, MAX_QUICK_DIFF_LINES, QuickDiff};

use super::extensions::serialize_path_uri;
use super::icons;
use super::{
    ConfirmAction, ConfirmState, FocusArea, Overlay, PaletteMode, SidebarView, Workbench,
};

pub(super) enum GitAction {
    Stage(PathBuf),
    Unstage {
        path: PathBuf,
        orig_path: Option<PathBuf>,
    },
    Discard { rel_path: PathBuf, untracked: bool },
    Commit(String),
    AmendCommit(String),
    StageAll,
    UnstageAll,
    Fetch,
    Pull,
    Push,
    Stash(String),
    StashPop,
    StashApply(usize),
    StashDrop(usize),
    CreateBranch(String),
    Checkout(String),
    MergeBranch(String),
    MergeAbort,
    Rebase(String),
    RebaseContinue,
    RebaseSkip,
    RebaseAbort,
}

struct ActionResult {
    message: String,
    clear_message: bool,
}

impl GitAction {
    fn run(self, root: &Path) -> Result<ActionResult, String> {
        match self {
            GitAction::Stage(path) => git::stage(root, &path).map(|message| ActionResult {
                message,
                clear_message: false,
            }),
            GitAction::Unstage { path, orig_path } => {
                git::unstage_change(root, &path, orig_path.as_deref()).map(|message| {
                    ActionResult {
                        message,
                        clear_message: false,
                    }
                })
            }
            GitAction::Discard {
                rel_path,
                untracked,
            } => git::discard(root, &rel_path, untracked).map(|message| ActionResult {
                message,
                clear_message: false,
            }),
            GitAction::Commit(message) => {
                git::commit(root, &message).map(|message| ActionResult {
                    message,
                    clear_message: true,
                })
            }
            GitAction::AmendCommit(message) => {
                git::amend_commit(root, &message).map(|message| ActionResult {
                    message,
                    clear_message: true,
                })
            }
            GitAction::StageAll => git::stage_all(root).map(|message| ActionResult {
                message,
                clear_message: false,
            }),
            GitAction::UnstageAll => git::unstage_all(root).map(|message| ActionResult {
                message,
                clear_message: false,
            }),
            GitAction::Fetch => git::fetch(root).map(|message| ActionResult {
                message,
                clear_message: false,
            }),
            GitAction::Pull => git::pull(root).map(|message| ActionResult {
                message,
                clear_message: false,
            }),
            GitAction::Push => git::push(root).map(|message| ActionResult {
                message,
                clear_message: false,
            }),
            GitAction::Stash(message) => git::stash_push(root, &message).map(|message| {
                ActionResult {
                    message,
                    clear_message: true,
                }
            }),
            GitAction::StashPop => git::stash_pop(root).map(|message| ActionResult {
                message,
                clear_message: false,
            }),
            GitAction::StashApply(index) => {
                git::stash_apply(root, Some(index)).map(|message| ActionResult {
                    message,
                    clear_message: false,
                })
            }
            GitAction::StashDrop(index) => {
                git::stash_drop(root, index).map(|message| ActionResult {
                    message,
                    clear_message: false,
                })
            }
            GitAction::CreateBranch(name) => {
                git::create_branch(root, &name).map(|message| ActionResult {
                    message,
                    clear_message: false,
                })
            }
            GitAction::Checkout(name) => {
                git::checkout_branch(root, &name).map(|message| ActionResult {
                    message,
                    clear_message: false,
                })
            }
            GitAction::MergeBranch(name) => {
                git::merge_branch(root, &name).map(|message| ActionResult {
                    message,
                    clear_message: false,
                })
            }
            GitAction::MergeAbort => git::merge_abort(root).map(|message| ActionResult {
                message,
                clear_message: false,
            }),
            GitAction::Rebase(name) => {
                git::rebase_onto(root, &name).map(|message| ActionResult {
                    message,
                    clear_message: false,
                })
            }
            GitAction::RebaseContinue => {
                git::rebase_continue(root).map(|message| ActionResult {
                    message,
                    clear_message: false,
                })
            }
            GitAction::RebaseSkip => {
                git::rebase_skip(root).map(|message| ActionResult {
                    message,
                    clear_message: false,
                })
            }
            GitAction::RebaseAbort => {
                git::rebase_abort(root).map(|message| ActionResult {
                    message,
                    clear_message: false,
                })
            }
        }
    }
}

/// Split a status path into the row's file name and parent directory label.
/// Untracked directories arrive from git with a trailing slash (`dir/`).
/// Display is lossy; actions keep the original raw path bytes.
fn split_change_path(path: &Path) -> (String, String) {
    let path = path.to_string_lossy();
    let trimmed = path.trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some((dir, name)) => (name.to_string(), format!("{dir}/")),
        None => (trimmed.to_string(), String::new()),
    }
}

/// Directory node in the SCM resource tree. `rel_path` is the repository-relative
/// folder path without a trailing slash; compressed chains join their display
/// names with `/` while `rel_path` points at the deepest folder in the chain.
struct ScmFolder {
    name: String,
    rel_path: String,
    children: Vec<ScmTreeEntry>,
}

enum ScmTreeEntry {
    Folder(ScmFolder),
    File { index: usize, name: String },
}

fn insert_scm_change(
    entries: &mut Vec<ScmTreeEntry>,
    prefix: &str,
    components: &[&str],
    change_index: usize,
) {
    match components {
        [] => {}
        [name] => entries.push(ScmTreeEntry::File {
            index: change_index,
            name: (*name).to_string(),
        }),
        [dir, rest @ ..] => {
            let rel_path = if prefix.is_empty() {
                (*dir).to_string()
            } else {
                format!("{prefix}/{dir}")
            };
            let folder_index = match entries.iter().position(|entry| {
                matches!(entry, ScmTreeEntry::Folder(folder) if folder.rel_path == rel_path)
            }) {
                Some(index) => index,
                None => {
                    entries.push(ScmTreeEntry::Folder(ScmFolder {
                        name: (*dir).to_string(),
                        rel_path: rel_path.clone(),
                        children: Vec::new(),
                    }));
                    entries.len() - 1
                }
            };
            if let ScmTreeEntry::Folder(folder) = &mut entries[folder_index] {
                insert_scm_change(&mut folder.children, &rel_path, rest, change_index);
            }
        }
    }
}

/// Case-insensitive ordering for short path components; avoids pulling an ICU
/// collator into the binary just for SCM tree sorting.
fn compare_scm_names(a: &str, b: &str) -> std::cmp::Ordering {
    let mut a_chars = a.chars().map(|c| c.to_ascii_lowercase());
    let mut b_chars = b.chars().map(|c| c.to_ascii_lowercase());
    loop {
        match (a_chars.next(), b_chars.next()) {
            (Some(x), Some(y)) => {
                let ord = x.cmp(&y);
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
        }
    }
}

fn sort_scm_tree(entries: &mut Vec<ScmTreeEntry>) {
    for entry in entries.iter_mut() {
        if let ScmTreeEntry::Folder(folder) = entry {
            sort_scm_tree(&mut folder.children);
        }
    }
    entries.sort_by(|a, b| match (a, b) {
        (ScmTreeEntry::Folder(a), ScmTreeEntry::Folder(b)) => {
            compare_scm_names(&a.name, &b.name)
        }
        (
            ScmTreeEntry::File { name: a, .. },
            ScmTreeEntry::File { name: b, .. },
        ) => compare_scm_names(a, b),
        (ScmTreeEntry::Folder(_), ScmTreeEntry::File { .. }) => std::cmp::Ordering::Less,
        (ScmTreeEntry::File { .. }, ScmTreeEntry::Folder(_)) => std::cmp::Ordering::Greater,
    });
}

fn compress_scm_tree(entries: &mut Vec<ScmTreeEntry>) {
    for entry in entries.iter_mut() {
        if let ScmTreeEntry::Folder(folder) = entry {
            compress_scm_folder(folder, 0);
        }
    }
}

fn compress_scm_folder(folder: &mut ScmFolder, depth: usize) {
    for entry in folder.children.iter_mut() {
        if let ScmTreeEntry::Folder(child) = entry {
            compress_scm_folder(child, depth + 1);
        }
    }
    // VS Code keeps top-level folders incompressible; deeper single-child
    // folder chains merge into one `parent/child` row.
    if depth == 0 {
        return;
    }
    while folder.children.len() == 1
        && matches!(folder.children.first(), Some(ScmTreeEntry::Folder(_)))
    {
        let Some(ScmTreeEntry::Folder(child)) = folder.children.pop() else {
            break;
        };
        folder.name = format!("{}/{}", folder.name, child.name);
        folder.rel_path = child.rel_path;
        folder.children = child.children;
    }
}

fn build_scm_tree(changes: &[GitChange]) -> Vec<ScmTreeEntry> {
    let mut entries = Vec::new();
    for (index, change) in changes.iter().enumerate() {
        let path = change.path.to_string_lossy();
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        let components: Vec<&str> = trimmed.split('/').collect();
        insert_scm_change(&mut entries, "", &components, index);
    }
    sort_scm_tree(&mut entries);
    compress_scm_tree(&mut entries);
    entries
}

fn find_scm_folder<'a>(entries: &'a [ScmTreeEntry], rel_path: &str) -> Option<&'a ScmFolder> {
    for entry in entries {
        if let ScmTreeEntry::Folder(folder) = entry {
            if folder.rel_path == rel_path {
                return Some(folder);
            }
            if let Some(found) = find_scm_folder(&folder.children, rel_path) {
                return Some(found);
            }
        }
    }
    None
}

fn collect_scm_folder_indices(entries: &[ScmTreeEntry], out: &mut Vec<usize>) {
    for entry in entries {
        match entry {
            ScmTreeEntry::Folder(folder) => collect_scm_folder_indices(&folder.children, out),
            ScmTreeEntry::File { index, .. } => out.push(*index),
        }
    }
}

impl Workbench {
    pub(super) fn ensure_git_status(&mut self, cx: &mut Context<Self>) {
        let root = self.workspace.root.clone();
        if self.git_root != root {
            self.git_root = root.clone();
            self.git_status = Default::default();
            self.git_branches.clear();
            self.scm_collapsed_folders.clear();
            self.workspace.git_branch = None;
            // Invalidate any in-flight query or action for the previous
            // workspace even if the new state has no root (e.g. the folder was
            // closed).
            self.git_generation += 1;
            self.git_action_generation += 1;
            if root.is_some() {
                self.refresh_git(cx);
            }
        }
    }

    pub(super) fn refresh_git(&mut self, cx: &mut Context<Self>) {
        self.git_generation += 1;
        let generation = self.git_generation;
        let Some(root) = self.workspace.root.clone() else {
            self.git_root = None;
            self.git_status = Default::default();
            self.git_branches.clear();
            self.workspace.git_branch = None;
            cx.notify();
            return;
        };
        // Keep the render-time workspace check (`ensure_git_status`) aligned
        // with the root being refreshed, including manual refreshes of a
        // non-repository folder.
        self.git_root = Some(root.clone());
        // Startup only needs the branch/status header. Branch list, log and
        // stashes load once the Source Control panel is visible (its open,
        // refresh and actions all call back here) or while the branch palette
        // is open, keeping the initial worker to a single git process.
        let git_palette_open = matches!(
            &self.overlay,
            Overlay::Palette(state)
                if matches!(
                    state.mode,
                    PaletteMode::Branches
                        | PaletteMode::MergeBranch
                        | PaletteMode::RebaseBranch
                        | PaletteMode::Stashes
                        | PaletteMode::StashDrop
                )
        );
        let include_extras = (self.sidebar_visible && self.sidebar == SidebarView::SourceControl)
            || git_palette_open;
        let expected_root = root.clone();
        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let _ = thread::Builder::new()
            .name("bucode-git".into())
            .spawn(move || {
                let mut status = git::query_status_core(&root);
                let (branches, extras) = if include_extras && status.is_repo {
                    // Three independent read-only queries: bounded to two
                    // scoped helper threads so their latencies overlap.
                    thread::scope(|scope| {
                        let branches = scope.spawn(|| git::branches(&root));
                        let extras = git::query_extras(&root);
                        (branches.join().unwrap_or_default(), extras)
                    })
                } else {
                    (Vec::new(), git::GitExtras::default())
                };
                status.recent_commits = extras.recent_commits;
                status.stashes = extras.stashes;
                sender.send(move |app| {
                    weak.update(app, |wb, cx| {
                        if generation != wb.git_generation
                            || wb.workspace.root.as_deref() != Some(expected_root.as_path())
                        {
                            return;
                        }
                        wb.workspace.git_branch = status.branch.clone();
                        if status.is_repo && include_extras {
                            wb.git_branches = branches;
                            if let Some(branch) = status.branch.clone() {
                                if !wb.git_branches.contains(&branch) {
                                    wb.git_branches.insert(0, branch);
                                }
                            }
                        } else {
                            wb.git_branches.clear();
                        }
                        wb.git_status = status;
                        wb.refresh_git_palette_items();
                        cx.notify();
                    });
                });
            });
    }

    /// Kick off background quick-diff and inline-blame queries for the active
    /// editor when its cached decoration data is stale. Called during render,
    /// so it must stay O(1) on the UI thread: repository detection walks
    /// parent directories without spawning git, and all git I/O happens on
    /// short-lived workers whose results are validated by document version
    /// and git generation before being installed.
    pub(super) fn ensure_git_editor_decorations(
        &mut self,
        idx: usize,
        cx: &mut Context<Self>,
    ) {
        if idx >= self.docs.len() {
            return;
        }
        let Some(path) = self.docs[idx].doc.path.clone() else {
            return;
        };
        let version = self.docs[idx].doc.version;
        let generation = self.git_generation;
        let decorations = self.doc_bool_setting(
            idx,
            "git.decorations.enabled",
            self.settings.git_decorations_enabled,
        );
        let blame_enabled = self.doc_bool_setting(
            idx,
            "git.blame.editorDecoration.enabled",
            self.settings.git_blame_enabled,
        );
        if !decorations && !blame_enabled {
            return;
        }
        let repo_root = git::find_repo_root(&path).or_else(|| {
            self.workspace
                .root
                .as_deref()
                .and_then(git::find_repo_root)
        });
        let Some(repo_root) = repo_root else {
            return;
        };
        let expected_root = self.workspace.root.clone();
        if decorations {
            let valid = self.docs[idx]
                .quick_diff
                .as_ref()
                .is_some_and(|(v, g, _)| *v == version && *g == generation);
            if !valid && self.docs[idx].git_quick_diff_requested != Some((version, generation)) {
                if self.docs[idx].doc.line_count() <= MAX_QUICK_DIFF_LINES {
                    self.docs[idx].git_quick_diff_requested = Some((version, generation));
                    let current = self.docs[idx].doc.text();
                    let worker_root = repo_root.clone();
                    let worker_path = path.clone();
                    let expected_root = expected_root.clone();
                    let sender = cx.ui_sender();
                    let weak = cx.weak_entity();
                    let _ = thread::Builder::new()
                        .name("bucode-git-diff".into())
                        .spawn(move || {
                            let baseline = git::head_file_contents(&worker_root, &worker_path)
                                .ok()
                                .flatten()
                                .unwrap_or_default();
                            let diff = quick_diff::compute_quick_diff(&baseline, &current);
                            sender.send(move |app| {
                                weak.update(app, |wb, cx| {
                                    if generation != wb.git_generation
                                        || wb.workspace.root != expected_root
                                    {
                                        return;
                                    }
                                    let Some(open) = wb.docs.get_mut(idx) else {
                                        return;
                                    };
                                    if open.doc.path.as_deref() != Some(worker_path.as_path())
                                        || open.doc.version != version
                                    {
                                        return;
                                    }
                                    open.quick_diff =
                                        Some((version, generation, Rc::new(diff)));
                                    open.git_quick_diff_requested = None;
                                    cx.notify();
                                });
                            });
                        });
                } else {
                    self.docs[idx].quick_diff = Some((
                        version,
                        generation,
                        Rc::new(QuickDiff {
                            markers: Vec::new(),
                            truncated: true,
                        }),
                    ));
                }
            }
        }
        if blame_enabled && !self.docs[idx].doc.dirty {
            let valid = self.docs[idx]
                .blame
                .as_ref()
                .is_some_and(|(v, g, _)| *v == version && *g == generation);
            if !valid && self.docs[idx].git_blame_requested != Some((version, generation)) {
                self.docs[idx].git_blame_requested = Some((version, generation));
                let worker_root = repo_root;
                let worker_path = path;
                let sender = cx.ui_sender();
                let weak = cx.weak_entity();
                let _ = thread::Builder::new()
                    .name("bucode-git-blame".into())
                    .spawn(move || {
                        let blamed = git::query_blame(&worker_root, &worker_path)
                            .unwrap_or_else(|_| BlameFile::default());
                        sender.send(move |app| {
                            weak.update(app, |wb, cx| {
                                if generation != wb.git_generation
                                    || wb.workspace.root != expected_root
                                {
                                    return;
                                }
                                let Some(open) = wb.docs.get_mut(idx) else {
                                    return;
                                };
                                if open.doc.path.as_deref() != Some(worker_path.as_path())
                                    || open.doc.version != version
                                {
                                    return;
                                }
                                open.blame = Some((version, generation, Rc::new(blamed)));
                                open.blame_label = None;
                                open.git_blame_requested = None;
                                cx.notify();
                            });
                        });
                    });
            }
        }
    }

    /// Rebuild an open git palette when a background refresh delivers the
    /// branch list or stash list, so opening it before the worker finishes
    /// still populates.
    fn refresh_git_palette_items(&mut self) {
        let (mode, query) = match &self.overlay {
            Overlay::Palette(state)
                if matches!(
                    state.mode,
                    PaletteMode::Branches
                        | PaletteMode::MergeBranch
                        | PaletteMode::RebaseBranch
                        | PaletteMode::Stashes
                        | PaletteMode::StashDrop
                ) =>
            {
                (state.mode, state.query.clone())
            }
            _ => return,
        };
        let items = self.build_palette_items(mode, &query);
        if let Overlay::Palette(state) = &mut self.overlay {
            if state.mode == mode {
                state.items = items;
                if state.selected >= state.items.len() {
                    state.selected = state.items.len().saturating_sub(1);
                }
            }
        }
    }

    /// Open a git-related picker and refresh its backing data.
    pub(super) fn open_git_palette(&mut self, mode: PaletteMode, cx: &mut Context<Self>) {
        self.open_palette(mode);
        self.refresh_git(cx);
    }

    /// Show the branch-name prompt used by the SCM menu and command palette.
    pub(super) fn open_new_branch_input(&mut self) {
        self.overlay = Overlay::Input(super::InputState {
            title: "Create Branch".to_string(),
            value: String::new(),
            cursor: 0,
            anchor: None,
            placeholder: "Type a branch name and press Enter".to_string(),
            purpose: super::InputPurpose::NewBranch,
            password: false,
            validation_message: None,
        });
        self.focus = FocusArea::Input;
    }

    pub(super) fn run_git_action(&mut self, action: GitAction, cx: &mut Context<Self>) {
        let Some(root) = self.workspace.root.clone() else {
            return;
        };
        self.git_action_generation += 1;
        let action_generation = self.git_action_generation;
        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let _ = thread::Builder::new()
            .name("bucode-git-action".into())
            .spawn(move || {
                let result = action.run(&root);
                sender.send(move |app| {
                    weak.update(app, |wb, cx| {
                        // Ignore actions that finish after the folder changed,
                        // closed, or a newer action superseded them; their
                        // result belongs to stale state.
                        if wb.workspace.root.as_deref() != Some(root.as_path())
                            || action_generation != wb.git_action_generation
                        {
                            return;
                        }
                        match &result {
                            Ok(res) => {
                                wb.status_message = Some(res.message.clone());
                                wb.push_output(format!("git: {}", res.message));
                                if res.clear_message {
                                    wb.scm_message.clear();
                                    wb.scm_amend = false;
                                }
                            }
                            Err(e) => {
                                wb.status_message = Some(format!("git: {e}"));
                                wb.push_output(format!("git error: {e}"));
                            }
                        }
                        wb.refresh_git(cx);
                        cx.notify();
                    });
                });
            });
    }

    pub(super) fn scm_key(
        &mut self,
        e: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = e.keystroke.key.as_str();
        let mods = e.keystroke.modifiers.clone();
        match key {
            "Escape" => {
                self.focus = FocusArea::Explorer;
            }
            "Return" | "KP_Enter" => {
                let msg = self.scm_message.trim().to_string();
                let amend = self.scm_amend;
                if !msg.is_empty() || amend {
                    self.focus = FocusArea::Explorer;
                    if amend {
                        self.run_git_action(GitAction::AmendCommit(msg), cx);
                    } else {
                        self.run_git_action(GitAction::Commit(msg), cx);
                    }
                }
            }
            "BackSpace" => {
                if mods.control || mods.alt {
                    super::delete_word_backward(&mut self.scm_message);
                } else {
                    self.scm_message.pop();
                }
            }
            "space" if !mods.control && !mods.alt => {
                self.scm_message.push(' ');
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            self.scm_message.push_str(ch);
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    fn open_git_file(&mut self, rel_path: &Path) {
        let Some(root) = self.workspace.root.clone() else {
            return;
        };
        let full = git::resolve_workspace_path(&root, rel_path);
        if full.is_dir() {
            return;
        }
        if full.exists() {
            self.load_file(&full);
        } else {
            self.status_message =
                Some(format!("{} no longer exists", rel_path.display()));
        }
    }

    fn apply_scm_provider_keys(&self, ctx: &mut KeyContext) {
        ctx.extra.insert(
            "scmProvider".to_string(),
            serde_json::json!("git"),
        );
        let root_uri = self
            .workspace
            .root
            .as_deref()
            .map(|root| format!("file://{}", root.to_string_lossy()))
            .unwrap_or_default();
        ctx.extra.insert(
            "scmProviderRootUri".to_string(),
            serde_json::json!(root_uri),
        );
        ctx.extra.insert(
            "scmProviderHasRootUri".to_string(),
            serde_json::json!(self.workspace.root.is_some()),
        );
    }

    fn scm_provider_context(&self) -> KeyContext {
        let mut ctx = self.key_context();
        ctx.sidebar_focus = true;
        ctx.explorer_focus = false;
        self.apply_scm_provider_keys(&mut ctx);
        ctx
    }

    pub(super) fn scm_title_context(&self) -> KeyContext {
        self.scm_provider_context()
    }

    fn scm_group_context(&self, group_id: &str) -> KeyContext {
        let mut ctx = self.scm_provider_context();
        ctx.extra.insert(
            "scmResourceGroup".to_string(),
            serde_json::json!(group_id),
        );
        ctx.extra.insert(
            "git.activeResourceHasMergeConflicts".to_string(),
            serde_json::json!(group_id == "merge"),
        );
        ctx
    }

    fn scm_resource_context(&self, group_id: &str, change: &GitChange) -> KeyContext {
        let mut ctx = match self.workspace.root.as_deref() {
            Some(root) => self.key_context_for_path(&root.join(&change.path), false),
            None => self.key_context(),
        };
        ctx.explorer_focus = false;
        ctx.sidebar_focus = true;
        ctx.editor_focus = false;
        ctx.editor_text_focus = false;
        self.apply_scm_provider_keys(&mut ctx);
        ctx.extra.insert(
            "scmResourceGroup".to_string(),
            serde_json::json!(group_id),
        );
        ctx.extra.insert(
            "git.activeResourceHasMergeConflicts".to_string(),
            serde_json::json!(group_id == "merge" || change.status == 'U'),
        );
        ctx
    }

    fn scm_folder_context(&self, group_id: &str, rel_path: &str) -> KeyContext {
        let mut ctx = match self.workspace.root.as_deref() {
            Some(root) => self.key_context_for_path(&root.join(rel_path), true),
            None => self.key_context(),
        };
        ctx.explorer_focus = false;
        ctx.sidebar_focus = true;
        ctx.editor_focus = false;
        ctx.editor_text_focus = false;
        self.apply_scm_provider_keys(&mut ctx);
        ctx.extra.insert(
            "scmResourceGroup".to_string(),
            serde_json::json!(group_id),
        );
        ctx.extra.insert(
            "git.activeResourceHasMergeConflicts".to_string(),
            serde_json::json!(group_id == "merge"),
        );
        ctx
    }

    fn scm_group_label(group_id: &str) -> &'static str {
        match group_id {
            "index" => "Staged Changes",
            "merge" => "Merge Changes",
            _ => "Changes",
        }
    }

    pub(super) fn scm_title_args(&self) -> Vec<serde_json::Value> {
        let root = self.workspace.root.clone().unwrap_or_default();
        vec![serde_json::json!({
            "id": "git",
            "label": "Git",
            "rootUri": serialize_path_uri(&root),
            "inputBox": {
                "visible": true,
                "value": self.scm_message.clone(),
                "placeholder": "Message (Ctrl+Enter to commit)",
                "enabled": true,
                "readonly": false,
            },
            "statusBarCommands": [],
            "count": self.git_status.change_count(),
            "contextValue": "repository",
        })]
    }

    fn scm_resource_state(
        root: &Path,
        change: &GitChange,
        group_id: &str,
    ) -> serde_json::Value {
        let (resource_group_type, type_code) = match group_id {
            "index" => (
                1,
                match change.status {
                    'A' => 1, // INDEX_ADDED
                    'D' => 2, // INDEX_DELETED
                    'R' => 3, // INDEX_RENAMED
                    'C' => 4, // INDEX_COPIED
                    _ => 0,   // INDEX_MODIFIED
                },
            ),
            "merge" => (0, 18), // Merge / BOTH_MODIFIED
            _ => (
                2,
                match change.status {
                    'M' => 5,  // MODIFIED
                    'D' => 6,  // DELETED
                    '?' => 7,  // UNTRACKED
                    '!' => 8,  // IGNORED
                    'T' => 11, // TYPE_CHANGED
                    _ => 5,
                },
            ),
        };
        let context_value = if group_id == "merge" {
            "conflict"
        } else {
            match change.status {
                '?' => "untracked",
                'A' => "added",
                'D' => "deleted",
                'R' => "renamed",
                'C' => "copied",
                _ => "modified",
            }
        };
        let abs = root.join(&change.path);
        let mut state = serde_json::json!({
            "resourceUri": serialize_path_uri(&abs),
            "resourceGroupType": resource_group_type,
            "type": type_code,
            "contextValue": context_value,
        });
        if matches!(change.status, 'R' | 'C') {
            if let Some(orig) = change.orig_path.as_deref() {
                state["original"] = serialize_path_uri(&root.join(orig));
            }
        }
        state
    }

    fn scm_group_args(&self, group_id: &str) -> Vec<serde_json::Value> {
        let root = self.workspace.root.clone().unwrap_or_default();
        let unstaged_sorted;
        let changes = match group_id {
            "index" => &self.git_status.staged,
            "merge" => &self.git_status.conflicts,
            _ => {
                unstaged_sorted = {
                    let mut changes = self.git_status.unstaged.clone();
                    changes.sort_by(|a, b| a.path.cmp(&b.path));
                    changes
                };
                &unstaged_sorted
            }
        };
        let states: Vec<serde_json::Value> = changes
            .iter()
            .map(|change| Self::scm_resource_state(&root, change, group_id))
            .collect();
        vec![serde_json::json!({
            "id": group_id,
            "label": Self::scm_group_label(group_id),
            "resourceStates": states,
        })]
    }

    fn scm_resource_args(
        &self,
        group_id: &str,
        change: &GitChange,
    ) -> Vec<serde_json::Value> {
        let root = self.workspace.root.clone().unwrap_or_default();
        vec![Self::scm_resource_state(&root, change, group_id)]
    }

    /// Group changes in the same rendered order used by `render_git_section`.
    fn scm_group_rendered_changes(&self, group_id: &str) -> Vec<GitChange> {
        match group_id {
            "index" => self.git_status.staged.clone(),
            "merge" => self.git_status.conflicts.clone(),
            _ => {
                let mut changes = self.git_status.unstaged.clone();
                changes.sort_by(|a, b| a.path.cmp(&b.path));
                changes
            }
        }
    }

    /// VS Code spreads `ResourceTree.collect(folder)` as individual command
    /// arguments, so every descendant resource state is a separate arg.
    fn scm_folder_args(&self, group_id: &str, rel_path: &str) -> Vec<serde_json::Value> {
        let changes = self.scm_group_rendered_changes(group_id);
        let entries = build_scm_tree(&changes);
        let Some(folder) = find_scm_folder(&entries, rel_path) else {
            return Vec::new();
        };
        let mut indices = Vec::new();
        collect_scm_folder_indices(&folder.children, &mut indices);
        // ResourceTree.children iterates in resource registration order, which
        // for git matches the provider's path-sorted change list.
        indices.sort_unstable();
        indices.dedup();
        let root = self.workspace.root.clone().unwrap_or_default();
        indices
            .into_iter()
            .filter_map(|index| changes.get(index))
            .map(|change| Self::scm_resource_state(&root, change, group_id))
            .collect()
    }

    pub(super) fn render_scm_body(&mut self, cx: &mut Context<Self>) -> Div {
        let mut body = div().id("scm-scroll").class("sidebar-body");
        if self.workspace.root.is_none() {
            let ext_views = self.render_ext_container_views("scm", cx);
            return body
                .child(
                    div()
                        .class("sidebar-empty")
                        .child("Open a folder to see its Git changes."),
                )
                .child(ext_views);
        }
        if !self.git_status.is_repo {
            body = body.child(
                div()
                    .class("sidebar-empty")
                    .child("The folder is not a Git repository."),
            );
            let ext_views = self.render_ext_container_views("scm", cx);
            return body
                .child(
                    div().class("scm-refresh-row").child(
                        div()
                            .id("scm-refresh")
                            .class("btn secondary")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_git(cx);
                                cx.notify();
                            }))
                            .child("Refresh"),
                    ),
                )
                .child(ext_views);
        }

        // Branch / ahead-behind header with refresh.
        let branch = self
            .git_status
            .branch
            .clone()
            .unwrap_or_else(|| "HEAD".to_string());
        let mut branch_text = branch;
        if self.git_status.ahead > 0 {
            branch_text.push_str(&format!(" ↑{}", self.git_status.ahead));
        }
        if self.git_status.behind > 0 {
            branch_text.push_str(&format!(" ↓{}", self.git_status.behind));
        }
        match self.git_status.operation {
            Some(GitOperation::Merge) => branch_text.push_str(" (Merging)"),
            Some(GitOperation::Rebase) => branch_text.push_str(" (Rebasing)"),
            Some(GitOperation::CherryPick) => branch_text.push_str(" (Cherry-Picking)"),
            Some(GitOperation::Revert) => branch_text.push_str(" (Reverting)"),
            Some(GitOperation::Bisect) => branch_text.push_str(" (Bisecting)"),
            None => {}
        }
        let title_ctx = self.scm_title_context();
        let title_args = self.scm_title_args();
        let title_inline = self.render_menu_inline_actions(
            "scm/title",
            &title_ctx,
            &title_args,
            "scm-title-action",
            "scm-refresh scm-title-action",
            cx,
        );
        let mut scm_header = div()
            .class("scm-header")
            .child(icons::icon(icons::SOURCE_CONTROL))
            .child(
                div()
                    .id("scm-branch")
                    .class("scm-branch")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.scm_more_open = false;
                        this.scm_more_submenus.clear();
                        this.open_git_palette(PaletteMode::Branches, cx);
                        cx.notify();
                    }))
                    .child(branch_text),
            );
        for action in title_inline {
            scm_header = scm_header.child(action);
        }
        scm_header = scm_header
            .child(
                div()
                    .id("scm-refresh")
                    .class("scm-refresh")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.refresh_git(cx);
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(icons::REFRESH)),
            )
            .child(
                div()
                    .id("scm-more")
                    .class(if self.scm_more_open {
                        "scm-refresh active"
                    } else {
                        "scm-refresh"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.scm_more_open = !this.scm_more_open;
                        this.scm_more_submenus.clear();
                        cx.notify();
                    }))
                    .child(icons::icon(icons::ELLIPSIS)),
            );
        body = body.child(scm_header);
        if self.scm_more_open {
            let item = |id: &'static str, label: &'static str| {
                div()
                    .id(id)
                    .class("scm-more-item")
                    .child(label.to_string())
            };
            let mut menu = div().class("scm-more-menu");
            menu = menu
                .child(item("scm-fetch", "Fetch").on_click(cx.listener(|this, _, _, cx| {
                    this.scm_more_open = false;
                    this.scm_more_submenus.clear();
                    this.run_git_action(GitAction::Fetch, cx);
                    cx.notify();
                })))
                .child(item("scm-pull", "Pull").on_click(cx.listener(|this, _, _, cx| {
                    this.scm_more_open = false;
                    this.scm_more_submenus.clear();
                    this.run_git_action(GitAction::Pull, cx);
                    cx.notify();
                })))
                .child(item("scm-push", "Push").on_click(cx.listener(|this, _, _, cx| {
                    this.scm_more_open = false;
                    this.scm_more_submenus.clear();
                    this.run_git_action(GitAction::Push, cx);
                    cx.notify();
                })))
                .child(item("scm-stash", "Stash Changes").on_click(cx.listener(|this, _, _, cx| {
                    this.scm_more_open = false;
                    let msg = this.scm_message.trim().to_string();
                    this.run_git_action(GitAction::Stash(msg), cx);
                    cx.notify();
                })))
                .child(item("scm-stash-pop", "Pop Stash").on_click(cx.listener(|this, _, _, cx| {
                    this.scm_more_open = false;
                    this.scm_more_submenus.clear();
                    this.run_git_action(GitAction::StashPop, cx);
                    cx.notify();
                })))
                .child(item("scm-stash-apply", "Apply Stash...").on_click(cx.listener(|this, _, _, cx| {
                    this.scm_more_open = false;
                    this.scm_more_submenus.clear();
                    this.open_git_palette(PaletteMode::Stashes, cx);
                    cx.notify();
                })))
                .child(item("scm-stash-drop", "Drop Stash...").on_click(cx.listener(|this, _, _, cx| {
                    this.scm_more_open = false;
                    this.scm_more_submenus.clear();
                    this.open_git_palette(PaletteMode::StashDrop, cx);
                    cx.notify();
                })))
                .child(item("scm-new-branch", "Create Branch...").on_click(cx.listener(|this, _, _, cx| {
                    this.scm_more_open = false;
                    this.scm_more_submenus.clear();
                    this.open_new_branch_input();
                    cx.notify();
                })))
                .child(item("scm-checkout", "Checkout to Branch...").on_click(cx.listener(|this, _, _, cx| {
                    this.scm_more_open = false;
                    this.scm_more_submenus.clear();
                    this.open_git_palette(PaletteMode::Branches, cx);
                    cx.notify();
                })))
                .child(item("scm-merge", "Merge Branch...").on_click(cx.listener(|this, _, _, cx| {
                    this.scm_more_open = false;
                    this.scm_more_submenus.clear();
                    this.open_git_palette(PaletteMode::MergeBranch, cx);
                    cx.notify();
                })))
                .child(item("scm-rebase", "Rebase Branch...").on_click(cx.listener(|this, _, _, cx| {
                    this.scm_more_open = false;
                    this.scm_more_submenus.clear();
                    this.open_git_palette(PaletteMode::RebaseBranch, cx);
                    cx.notify();
                })));
            match self.git_status.operation {
                Some(GitOperation::Rebase) => {
                    menu = menu
                        .child(item("scm-rebase-continue", "Continue Rebase").on_click(cx.listener(|this, _, _, cx| {
                            this.scm_more_open = false;
                            this.run_git_action(GitAction::RebaseContinue, cx);
                            cx.notify();
                        })))
                        .child(item("scm-rebase-skip", "Skip Rebase Commit").on_click(cx.listener(|this, _, _, cx| {
                            this.scm_more_open = false;
                            this.run_git_action(GitAction::RebaseSkip, cx);
                            cx.notify();
                        })))
                        .child(item("scm-rebase-abort", "Abort Rebase").on_click(cx.listener(|this, _, _, cx| {
                            this.scm_more_open = false;
                            this.run_git_action(GitAction::RebaseAbort, cx);
                            cx.notify();
                        })));
                }
                Some(GitOperation::Merge) => {
                    menu = menu.child(item("scm-merge-abort", "Abort Merge").on_click(cx.listener(|this, _, _, cx| {
                        this.scm_more_open = false;
                        this.run_git_action(GitAction::MergeAbort, cx);
                        cx.notify();
                    })));
                }
                _ => {}
            }
            let ext_rows = self.render_scm_title_overflow_extensions(cx);
            if !ext_rows.is_empty() {
                menu = menu.child(div().class("menu-sep"));
                for row in ext_rows {
                    menu = menu.child(row);
                }
            }
            body = body.child(menu);
        }

        // Commit message input.
        let focused = self.focus == FocusArea::ScmInput;
        let box_class = if focused {
            "scm-input-box focus"
        } else {
            "scm-input-box"
        };
        let mut input = span().class(if self.scm_message.is_empty() {
            "scm-input placeholder"
        } else {
            "scm-input"
        });
        let placeholder = format!(
            "Message (Ctrl+Enter to commit on '{}')",
            self.git_status
                .branch
                .clone()
                .unwrap_or_else(|| "HEAD".to_string())
        );
        if self.scm_message.is_empty() {
            input = input.child(placeholder);
        } else {
            input = input.child(self.scm_message.clone());
        }
        if focused {
            input = input.child(span().class("caret").child(""));
        }
        body = body.child(
            div()
                .id("scm-input-box")
                .class(box_class)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.focus = FocusArea::ScmInput;
                        this.focused_view = None;
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )
                .child(input),
        );
        let can_commit = !self.scm_message.trim().is_empty() || self.scm_amend;
        let commit_class = if can_commit {
            "btn scm-commit"
        } else {
            "btn scm-commit disabled"
        };
        let amend = self.scm_amend;
        body = body.child(
            div()
                .class("scm-commit-row")
                .child(
                    div()
                        .id("scm-commit")
                        .class(commit_class)
                        .on_click(cx.listener(|this, _, _, cx| {
                            let msg = this.scm_message.trim().to_string();
                            let amend = this.scm_amend;
                            if !msg.is_empty() || amend {
                                this.focus = FocusArea::Explorer;
                                if amend {
                                    this.run_git_action(GitAction::AmendCommit(msg), cx);
                                } else {
                                    this.run_git_action(GitAction::Commit(msg), cx);
                                }
                            }
                            cx.notify();
                        }))
                        .child(if amend {
                            div()
                                .class("codicon-label")
                                .child(icons::icon(icons::CHECK))
                                .child("Amend")
                        } else {
                            div().child("Commit")
                        }),
                )
                .child(
                    div()
                        .id("scm-amend")
                        .class(if amend {
                            "btn secondary scm-amend active"
                        } else {
                            "btn secondary scm-amend"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.scm_amend = !this.scm_amend;
                            cx.notify();
                        }))
                        .child(icons::icon(icons::CHEVRON_DOWN)),
                ),
        );

        let staged = self.git_status.staged.clone();
        let conflicts = self.git_status.conflicts.clone();
        let mut changes = self.git_status.unstaged.clone();
        if staged.is_empty() && changes.is_empty() && conflicts.is_empty() {
            body = body.child(
                div()
                    .class("sidebar-empty")
                    .child("No changes in the working tree."),
            );
        } else {
            if !conflicts.is_empty() {
                body = body.child(self.render_git_section("Merge Changes", "merge", &conflicts, cx));
            }
            if !staged.is_empty() {
                body = body.child(self.render_git_section("Staged Changes", "index", &staged, cx));
            }
            if !changes.is_empty() {
                changes.sort_by(|a, b| a.path.cmp(&b.path));
                body = body.child(self.render_git_section("Changes", "workingTree", &changes, cx));
            }
        }
        let ext_views = self.render_ext_container_views("scm", cx);
        body.child(ext_views)
    }

    fn render_git_section(
        &mut self,
        title: &str,
        group_id: &str,
        changes: &[GitChange],
        cx: &mut Context<Self>,
    ) -> Div {
        let staged = group_id == "index";
        let is_changes = group_id == "workingTree";
        let mut section = div().class("scm-section");
        let action = if staged {
            div()
                .id("scm-unstage-all")
                .class("scm-section-action")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.run_git_action(GitAction::UnstageAll, cx);
                    cx.notify();
                }))
                .child("Unstage All")
        } else {
            div()
                .id(if is_changes { "scm-stage-all" } else { "scm-stage-merge" })
                .class("scm-section-action")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.run_git_action(GitAction::StageAll, cx);
                    cx.notify();
                }))
                .child("Stage All")
        };
        let group_ctx = self.scm_group_context(group_id);
        let group_args = self.scm_group_args(group_id);
        let group_inline = self.render_menu_inline_actions(
            "scm/resourceGroup/context",
            &group_ctx,
            &group_args,
            &format!("scm-group-action-{group_id}"),
            "scm-refresh scm-group-action",
            cx,
        );
        let mut header = div()
            .class("section-header scm-section-header")
            .child(format!("{} ({})", title.to_uppercase(), changes.len()));
        for el in group_inline {
            header = header.child(el);
        }
        header = header.child(action);
        let menu_ctx = group_ctx.clone();
        let menu_args = group_args.clone();
        header = header.on_context_menu(cx.listener(
            move |this, e: &ContextMenuEvent, _, cx| {
                cx.stop_propagation();
                this.open_ext_menu_at(
                    "scm/resourceGroup/context",
                    &menu_ctx,
                    menu_args.clone(),
                    e.position.x.0,
                    e.position.y.0,
                    cx,
                );
            },
        ));
        section = section.child(header);
        let entries = build_scm_tree(changes);
        let has_folder_inline = self.has_inline_menu_location("scm/resourceFolder/context");
        let rows = self.render_scm_tree_entries(
            group_id,
            changes,
            &entries,
            0,
            has_folder_inline,
            cx,
        );
        for row in rows {
            section = section.child(row);
        }
        section
    }

    fn render_scm_tree_entries(
        &mut self,
        group_id: &str,
        changes: &[GitChange],
        entries: &[ScmTreeEntry],
        depth: usize,
        folder_inline: bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let staged = group_id == "index";
        let is_changes = group_id == "workingTree";
        let mut rows = Vec::new();
        for entry in entries {
            match entry {
                ScmTreeEntry::Folder(folder) => {
                    let rel_path = folder.rel_path.clone();
                    let display_name = folder.name.clone();
                    let collapse_key = format!("{group_id}:{rel_path}");
                    let expanded = !self.scm_collapsed_folders.contains(&collapse_key);
                    let icon_name = display_name
                        .rsplit('/')
                        .next()
                        .unwrap_or(display_name.as_str());
                    let folder_icon = self.folder_icon_for(icon_name, expanded);
                    let mut row = div()
                        .id(format!("scm-folder-{group_id}-{rel_path}"))
                        .class("scm-row scm-folder-row");
                    if depth > 0 {
                        row = row.pl(px(12.0 + depth as f32 * 12.0));
                    }
                    let toggle_key = collapse_key.clone();
                    row = row.on_click(cx.listener(move |this, _, _, cx| {
                        if !this.scm_collapsed_folders.remove(&toggle_key) {
                            this.scm_collapsed_folders.insert(toggle_key.clone());
                        }
                        cx.notify();
                    }));
                    let menu_group = group_id.to_string();
                    let menu_path = rel_path.clone();
                    row = row.on_context_menu(cx.listener(
                        move |this, e: &ContextMenuEvent, _, cx| {
                            cx.stop_propagation();
                            let ctx = this.scm_folder_context(&menu_group, &menu_path);
                            let args = this.scm_folder_args(&menu_group, &menu_path);
                            this.open_ext_menu_at(
                                "scm/resourceFolder/context",
                                &ctx,
                                args,
                                e.position.x.0,
                                e.position.y.0,
                                cx,
                            );
                        },
                    ));
                    let chev = if expanded {
                        icons::CHEVRON_DOWN
                    } else {
                        icons::CHEVRON_RIGHT
                    };
                    row = row
                        .child(div().class("scm-chevron").child(icons::icon(chev)))
                        .child(folder_icon)
                        .child(span().class("scm-name").child(display_name))
                        .child(div().class("scm-row-spacer"));
                    if folder_inline {
                        let ctx = self.scm_folder_context(group_id, &rel_path);
                        let args = self.scm_folder_args(group_id, &rel_path);
                        let inline = self.render_menu_inline_actions(
                            "scm/resourceFolder/context",
                            &ctx,
                            &args,
                            &format!("scm-folder-action-{group_id}-{rel_path}"),
                            "scm-btn scm-row-action",
                            cx,
                        );
                        for el in inline {
                            row = row.child(el);
                        }
                    }
                    rows.push(row.into_any_element());
                    if expanded {
                        rows.extend(self.render_scm_tree_entries(
                            group_id,
                            changes,
                            &folder.children,
                            depth + 1,
                            folder_inline,
                            cx,
                        ));
                    }
                }
                ScmTreeEntry::File { index, .. } => {
                    let i = *index;
                    let Some(change) = changes.get(i) else {
                        continue;
                    };
                    let path = change.path.clone();
                    let (name, _) = split_change_path(&path);
                    let status = change.status;
                    let is_untracked = status == '?';
                    let row_id = if staged {
                        format!("scm-staged-{i}")
                    } else if is_changes {
                        format!("scm-change-{i}")
                    } else {
                        format!("scm-merge-{i}")
                    };
                    let status_label = if status == '?' { 'U' } else { status };
                    let lang = crate::model::syntax::Language::from_path(&path);
                    let icon = self.file_icon_for(lang, Some(&path), &name);
                    let row_ctx = self.scm_resource_context(group_id, change);
                    let row_args = self.scm_resource_args(group_id, change);
                    let row_inline = self.render_menu_inline_actions(
                        "scm/resourceState/context",
                        &row_ctx,
                        &row_args,
                        &format!("scm-row-action-{group_id}-{i}"),
                        "scm-btn scm-row-action",
                        cx,
                    );
                    let mut row = div().id(row_id).class("scm-row");
                    if depth > 0 {
                        row = row.pl(px(12.0 + depth as f32 * 12.0));
                    }
                    row = row.on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.open_git_file(&path);
                            cx.notify();
                        }),
                    );
                    let menu_ctx = row_ctx.clone();
                    let menu_args = row_args.clone();
                    row = row.on_context_menu(cx.listener(
                        move |this, e: &ContextMenuEvent, _, cx| {
                            cx.stop_propagation();
                            this.open_ext_menu_at(
                                "scm/resourceState/context",
                                &menu_ctx,
                                menu_args.clone(),
                                e.position.x.0,
                                e.position.y.0,
                                cx,
                            );
                        },
                    ));
                    row = row
                        .child(icon)
                        .child(span().class("scm-name").child(name))
                        .child(div().class("scm-row-spacer"));
                    for el in row_inline {
                        row = row.child(el);
                    }
                    if staged {
                        let p = change.path.clone();
                        let p_orig = change.orig_path.clone();
                        row = row.child(
                            div()
                                .id(format!("scm-unstage-{i}"))
                                .class("scm-btn")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.run_git_action(
                                            GitAction::Unstage {
                                                path: p.clone(),
                                                orig_path: p_orig.clone(),
                                            },
                                            cx,
                                        );
                                        cx.notify();
                                    }),
                                )
                                .child(icons::icon(icons::REMOVE)),
                        );
                    } else {
                        let p = change.path.clone();
                        let p_discard = change.path.clone();
                        let stage_id = if is_changes {
                            format!("scm-stage-{i}")
                        } else {
                            format!("scm-merge-stage-{i}")
                        };
                        let discard_id = if is_changes {
                            format!("scm-discard-{i}")
                        } else {
                            format!("scm-merge-discard-{i}")
                        };
                        row = row.child(
                            div()
                                .id(stage_id)
                                .class("scm-btn")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.run_git_action(GitAction::Stage(p.clone()), cx);
                                        cx.notify();
                                    }),
                                )
                                .child(icons::icon(icons::ADD)),
                        );
                        row = row.child(
                            div()
                                .id(discard_id)
                                .class("scm-btn")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.overlay = Overlay::Confirm(ConfirmState {
                                            message: format!(
                                                "Discard changes in {}? This cannot be undone.",
                                                p_discard.display()
                                            ),
                                            action: ConfirmAction::DiscardFile {
                                                rel_path: p_discard.clone(),
                                                untracked: is_untracked,
                                            },
                                        });
                                        cx.notify();
                                    }),
                                )
                                .child(icons::icon(icons::DISCARD)),
                        );
                        // Status letter moves to the far right in VS Code's SCM rows.
                        row = row.child(
                            span()
                                .class(format!(
                                    "scm-status right st-{}",
                                    status_label.to_ascii_lowercase()
                                ))
                                .child(status_label.to_string()),
                        );
                    }
                    if staged {
                        row = row.child(
                            span()
                                .class(format!(
                                    "scm-status right st-{}",
                                    status_label.to_ascii_lowercase()
                                ))
                                .child(status_label.to_string()),
                        );
                    }
                    rows.push(row.into_any_element());
                }
            }
        }
        rows
    }

    /// Open Source Control from the status bar click.
    pub(super) fn open_scm_panel(&mut self, cx: &mut Context<Self>) {
        self.sidebar = SidebarView::SourceControl;
        self.sidebar_visible = true;
        self.focused_view = None;
        self.refresh_git(cx);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_scm_tree, collect_scm_folder_indices, find_scm_folder, split_change_path,
        ScmTreeEntry,
    };
    use crate::model::git::GitChange;
    use std::path::{Path, PathBuf};

    fn change(path: &str, status: char) -> GitChange {
        GitChange {
            path: PathBuf::from(path),
            orig_path: None,
            status,
        }
    }

    #[test]
    fn builds_scm_folder_tree_with_folder_first_sorting_and_compression() {
        let changes = vec![
            change("work.txt", 'M'),
            change("zdir/a.txt", 'M'),
            change("zdir/sub/deep/c.txt", 'M'),
        ];
        let entries = build_scm_tree(&changes);
        assert_eq!(entries.len(), 2);
        let ScmTreeEntry::Folder(zdir) = &entries[0] else {
            panic!("folders must sort before files");
        };
        assert_eq!(zdir.name, "zdir");
        assert_eq!(zdir.rel_path, "zdir");
        let ScmTreeEntry::File { index, .. } = &entries[1] else {
            panic!("expected root file after folder");
        };
        assert_eq!(*index, 0);

        // A single-child folder chain below the top level compresses into one
        // `sub/deep` row while keeping the deepest relative path for lookups.
        assert_eq!(zdir.children.len(), 2);
        let ScmTreeEntry::Folder(compressed) = &zdir.children[0] else {
            panic!("expected compressed folder before file");
        };
        assert_eq!(compressed.name, "sub/deep");
        assert_eq!(compressed.rel_path, "zdir/sub/deep");
        let ScmTreeEntry::File { index, .. } = &compressed.children[0] else {
            panic!("expected compressed leaf file");
        };
        assert_eq!(*index, 2);
        let ScmTreeEntry::File { index, .. } = &zdir.children[1] else {
            panic!("expected zdir/a.txt after folder");
        };
        assert_eq!(*index, 1);

        let folder = find_scm_folder(&entries, "zdir/sub/deep").expect("compressed lookup");
        let mut indices = Vec::new();
        collect_scm_folder_indices(&folder.children, &mut indices);
        assert_eq!(indices, vec![2]);

        let folder = find_scm_folder(&entries, "zdir").expect("top folder lookup");
        let mut indices = Vec::new();
        collect_scm_folder_indices(&folder.children, &mut indices);
        indices.sort_unstable();
        assert_eq!(indices, vec![1, 2]);
    }

    #[test]
    fn top_level_scm_folders_stay_incompressible() {
        let changes = vec![change("top/only/file.txt", 'M')];
        let entries = build_scm_tree(&changes);
        let ScmTreeEntry::Folder(top) = &entries[0] else {
            panic!("expected top-level folder");
        };
        assert_eq!(top.name, "top");
        assert_eq!(top.rel_path, "top");
        let ScmTreeEntry::Folder(only) = &top.children[0] else {
            panic!("expected child folder");
        };
        assert_eq!(only.name, "only");
        assert_eq!(only.rel_path, "top/only");
    }

    #[test]
    fn splits_status_paths_including_untracked_directories() {
        assert_eq!(
            split_change_path(Path::new("src/model/git.rs")),
            ("git.rs".to_string(), "src/model/".to_string())
        );
        assert_eq!(
            split_change_path(Path::new("README.md")),
            ("README.md".to_string(), String::new())
        );
        assert_eq!(
            split_change_path(Path::new("untracked-dir/")),
            ("untracked-dir".to_string(), String::new())
        );
        assert_eq!(
            split_change_path(Path::new("src/new-dir/")),
            ("new-dir".to_string(), "src/".to_string())
        );
    }
}
