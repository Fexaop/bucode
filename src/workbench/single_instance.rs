//! Workbench side of CLI single-instance handoff: apply incoming requests on
//! the UI thread and signal `--wait` once the opened documents/views close.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::Arc;

use blenderui::prelude::*;

use crate::model::uri::UriTarget;
use crate::services::single_instance::{
    HandoffDispatch, HandoffRequest, HandoffUpdate, SingleInstanceListener,
};

use super::Workbench;

/// A `--wait` handoff whose opened documents/diff/merge views are still open.
pub(super) struct PendingHandoff {
    paths: Vec<PathBuf>,
    wait_diff: bool,
    wait_merge: bool,
    reply: Sender<HandoffUpdate>,
}

fn canonical_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

impl Workbench {
    /// Start accepting handoff connections for this window. Called once at
    /// startup with the already-bound listener.
    pub fn attach_single_instance_listener(
        &mut self,
        listener: SingleInstanceListener,
        cx: &mut Context<Self>,
    ) {
        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let dispatch: HandoffDispatch = Arc::new(move |request, reply| {
            let sender = sender.clone();
            let reply_for_send = reply.clone();
            let dispatched = sender.send(move |app| {
                let fallback = reply.clone();
                let updated = weak.update(app, |wb, cx| {
                    wb.accept_handoff(request, reply, cx);
                    cx.notify();
                });
                if updated.is_none() {
                    let _ = fallback.send(HandoffUpdate::Rejected(
                        "target window is closing".into(),
                    ));
                }
            });
            if !dispatched {
                let _ = reply_for_send
                    .send(HandoffUpdate::Rejected("target window is closed".into()));
            }
        });
        self.single_instance = Some(listener.start(dispatch));
    }

    /// Apply a request from another CLI invocation on the UI thread.
    fn accept_handoff(
        &mut self,
        request: HandoffRequest,
        reply: Sender<HandoffUpdate>,
        cx: &mut Context<Self>,
    ) {
        let mut tracked_paths: Vec<PathBuf> = Vec::new();
        let track = |wb: &mut Self, path: &Path, paths: &mut Vec<PathBuf>| {
            let canonical = canonical_path(path);
            if wb
                .docs
                .iter()
                .any(|open| open.doc.path.as_deref() == Some(canonical.as_path()))
            {
                paths.push(canonical);
            }
        };

        for path in &request.paths {
            if path.is_dir() {
                if self.workspace.root.as_deref() != Some(path.as_path()) {
                    if let Err(err) = self.workspace.open(path.clone()) {
                        self.status_message =
                            Some(format!("Cannot open {}: {err}", path.display()));
                    } else {
                        self.schedule_session_save();
                    }
                }
            } else {
                self.load_file(path);
                track(self, path, &mut tracked_paths);
            }
        }
        if let Some(goto) = &request.goto {
            self.open_file_at(&goto.path, goto.line, goto.column);
            track(self, &goto.path, &mut tracked_paths);
        }
        for target in &request.uris {
            match target {
                UriTarget::File { path, line, column } => {
                    if line.is_some() || column.is_some() {
                        self.open_file_at(path, line.unwrap_or(1), *column);
                    } else {
                        self.load_file(path);
                    }
                    track(self, path, &mut tracked_paths);
                }
                _ => self.queue_uri_target(target.clone()),
            }
        }
        let mut wait_diff = false;
        if let Some(diff) = &request.diff
            && self.open_diff_editor(&diff.left, &diff.right, cx)
        {
            wait_diff = true;
        }
        let mut wait_merge = false;
        if let Some(merge) = &request.merge
            && self.open_merge_editor(
                &merge.path1,
                &merge.path2,
                &merge.base,
                &merge.result,
                cx,
            )
        {
            wait_merge = true;
        }
        tracked_paths.sort();
        tracked_paths.dedup();

        let _ = reply.send(HandoffUpdate::Accepted);
        if request.wait {
            if !tracked_paths.is_empty() || wait_diff || wait_merge {
                self.handoff_waits.push(PendingHandoff {
                    paths: tracked_paths,
                    wait_diff,
                    wait_merge,
                    reply,
                });
            } else {
                let _ = reply.send(HandoffUpdate::Closed);
            }
        }
        self.status_message = Some(match request.paths.len() {
            0 => "Opened in existing window".into(),
            1 => format!("Opened {} in existing window", request.paths[0].display()),
            n => format!("Opened {n} items in existing window"),
        });
        cx.notify();
    }

    /// Complete pending `--wait` handoffs whose documents/views all closed.
    pub(super) fn poll_handoff_waits(&mut self) {
        if self.handoff_waits.is_empty() {
            return;
        }
        let open_paths: HashSet<PathBuf> = self
            .docs
            .iter()
            .filter_map(|open| open.doc.path.as_deref().map(canonical_path))
            .collect();
        let diff_open = self.diff_editor.is_some();
        let merge_open = self.merge_editor.is_some();
        let mut completed = Vec::new();
        self.handoff_waits.retain(|pending| {
            let done = pending.paths.iter().all(|path| !open_paths.contains(path))
                && (!pending.wait_diff || !diff_open)
                && (!pending.wait_merge || !merge_open);
            if done {
                completed.push(pending.reply.clone());
                false
            } else {
                true
            }
        });
        for reply in completed {
            let _ = reply.send(HandoffUpdate::Closed);
        }
    }
}
