//! `vscode://` deep links and `command:` URI dispatch.
//!
//! URI parsing lives in `crate::model::uri`; this module maps parsed targets
//! onto workbench operations. Command URIs need a `Window`, so URIs queued
//! during window construction run on the next render frame.

use blenderui::prelude::*;
use serde_json::Value;

use crate::model::uri::{parse_uri, UriTarget};

use super::Workbench;

impl Workbench {
    /// Parse and open a `vscode://` or `command:` URI immediately.
    pub fn open_uri(&mut self, raw: &str, window: &mut Window, cx: &mut Context<Self>) {
        match parse_uri(raw) {
            Ok(target) => self.apply_uri_target(target, window, cx),
            Err(err) => self.report_uri_error(&err, cx),
        }
    }

    /// Queue a URI to open on the next render frame, where `Window` is
    /// available. Invalid URIs are reported immediately on the status bar.
    pub fn queue_uri(&mut self, raw: &str) {
        match parse_uri(raw) {
            Ok(target) => self.pending_uris.push(target),
            Err(err) => {
                self.status_message = Some(format!("Cannot open URI: {err}"));
            }
        }
    }

    /// Queue an already parsed URI target (validated by the CLI parser).
    pub fn queue_uri_target(&mut self, target: UriTarget) {
        self.pending_uris.push(target);
    }

    pub(super) fn flush_pending_uris(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending_uris.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_uris);
        for target in pending {
            self.apply_uri_target(target, window, cx);
        }
    }

    fn apply_uri_target(
        &mut self,
        target: UriTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match target {
            UriTarget::File { path, line, column } => {
                if line.is_some() || column.is_some() {
                    self.open_file_at(&path, line.unwrap_or(1), column);
                } else {
                    self.open_startup_paths(&[path]);
                }
            }
            UriTarget::Settings { query } => {
                self.settings_query = super::settings::open_settings_query_arg(&[
                    Value::String(query),
                ])
                .unwrap_or_default();
                self.open_settings_view(cx);
            }
            UriTarget::Command { id, args } => {
                self.execute_command_with_args(&id, &args, window, cx);
            }
        }
        cx.notify();
    }

    fn report_uri_error(&mut self, err: &str, cx: &mut Context<Self>) {
        self.status_message = Some(format!("Cannot open URI: {err}"));
        cx.notify();
    }
}
