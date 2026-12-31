//! VS Code-style notification center, notification metadata and progress
//! notification toasts.
//!
//! Toasts (`notifications` / `ext_notifications`) stay ephemeral action
//! surfaces; every notification is also recorded in a bounded, severe-filtered
//! history so dismissing a toast does not lose it. Suppressed
//! ("Do Not Show Again") notifications are matched by source+level+message and
//! persisted under `<config>/User/notifications.json`.

use std::collections::{BTreeMap, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

use blenderui::prelude::*;

use super::icons;
use super::output::format_output_timestamp;
use super::{ExtProgressState, ExtToastNotification, PaletteMode, Workbench};

const MAX_NOTIFICATION_HISTORY: usize = 100;
const MAX_SUPPRESSED_NOTIFICATIONS: usize = 256;
const MAX_NOTIFICATION_TEXT_CHARS: usize = 2000;
const MAX_NOTIFICATION_DETAIL_CHARS: usize = 4000;
const MAX_NOTIFICATION_SOURCE_CHARS: usize = 80;
const MAX_NOTIFICATION_ACTIONS: usize = 16;
const MAX_TOAST_NOTIFICATIONS: usize = 4;
const MAX_SUPPRESS_KEY_BYTES: usize = 1024;
const MAX_NOTIFICATION_SOURCES: usize = 128;

/// Standard source label for notifications that originate in the extension
/// host (extension API calls do not carry an owning extension id).
pub const EXTENSION_NOTIFICATION_SOURCE: &str = "Extension Host";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum NotificationFilter {
    #[default]
    All,
    Errors,
    Warnings,
    Info,
}

impl NotificationFilter {
    pub fn label(self) -> &'static str {
        match self {
            NotificationFilter::All => "All",
            NotificationFilter::Errors => "Errors",
            NotificationFilter::Warnings => "Warnings",
            NotificationFilter::Info => "Info",
        }
    }

    pub fn next(self) -> Self {
        match self {
            NotificationFilter::All => NotificationFilter::Errors,
            NotificationFilter::Errors => NotificationFilter::Warnings,
            NotificationFilter::Warnings => NotificationFilter::Info,
            NotificationFilter::Info => NotificationFilter::All,
        }
    }

    pub fn matches(self, level: &str) -> bool {
        let level = normalized_level(level);
        match self {
            NotificationFilter::All => true,
            NotificationFilter::Errors => level == "error",
            NotificationFilter::Warnings => level == "warning",
            NotificationFilter::Info => level == "info",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotificationRecord {
    pub id: u64,
    pub request_id: Option<i64>,
    /// `info`, `warning`, or `error`.
    pub level: String,
    pub message: String,
    pub detail: String,
    pub source: String,
    pub actions: Vec<String>,
    pub timestamp_secs: u64,
    pub read: bool,
}

#[derive(Clone, Debug)]
pub struct NotificationCenter {
    pub records: VecDeque<NotificationRecord>,
    pub open: bool,
    pub filter: NotificationFilter,
    pub unread: usize,
    /// Global Do Not Disturb mode: only error toasts are shown.
    pub do_not_disturb: bool,
    /// Per-source Do Not Disturb mode; `true` means only error toasts from
    /// that source are shown. Sources are registered as notifications arrive,
    /// matching VS Code's notification source picker.
    source_filters: BTreeMap<String, bool>,
    suppressed: Vec<String>,
}

impl Default for NotificationCenter {
    fn default() -> Self {
        Self {
            records: VecDeque::new(),
            open: false,
            filter: NotificationFilter::All,
            unread: 0,
            do_not_disturb: false,
            source_filters: BTreeMap::new(),
            suppressed: Vec::new(),
        }
    }
}

fn normalized_level(level: &str) -> &'static str {
    if level.eq_ignore_ascii_case("error") {
        "error"
    } else if level.eq_ignore_ascii_case("warning") || level.eq_ignore_ascii_case("warn") {
        "warning"
    } else {
        "info"
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn bound_text(raw: &str, max_chars: usize, single_line: bool) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    for ch in raw.chars() {
        let ch = if single_line && (ch == '\n' || ch == '\r' || ch == '\t') {
            ' '
        } else if ch == '\0' {
            continue;
        } else {
            ch
        };
        if count >= max_chars {
            if max_chars > 0 {
                out.pop();
                out.push('…');
            }
            break;
        }
        out.push(ch);
        count += 1;
    }
    out
}

fn suppression_key(source: &str, level: &str, message: &str) -> String {
    let level = normalized_level(level);
    let mut key = format!("{source}\u{1f}{level}\u{1f}{message}");
    if key.len() > MAX_SUPPRESS_KEY_BYTES {
        let mut end = MAX_SUPPRESS_KEY_BYTES;
        while end > 0 && !key.is_char_boundary(end) {
            end -= 1;
        }
        key.truncate(end);
    }
    key
}

pub fn notifications_state_path(config: &std::path::Path) -> std::path::PathBuf {
    config.join("User").join("notifications.json")
}

impl NotificationCenter {
    pub fn load(config: &std::path::Path) -> Self {
        let mut center = Self::default();
        let path = notifications_state_path(config);
        let Some(text) = crate::model::read_text_file_limited(
            &path,
            crate::model::MAX_WORKSPACE_TEXT_BYTES,
        )
        .ok() else {
            return center;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            return center;
        };
        if let Some(items) = value.get("doNotShowAgain").and_then(|v| v.as_array()) {
            for item in items {
                let Some(key) = item.as_str() else { continue };
                let key = key.trim();
                if key.is_empty() || key.len() > MAX_SUPPRESS_KEY_BYTES {
                    continue;
                }
                if !center.suppressed.iter().any(|existing| existing == key) {
                    if center.suppressed.len() >= MAX_SUPPRESSED_NOTIFICATIONS {
                        center.suppressed.remove(0);
                    }
                    center.suppressed.push(key.to_string());
                }
            }
        }
        if let Some(enabled) = value.get("doNotDisturbMode").and_then(|v| v.as_bool()) {
            center.do_not_disturb = enabled;
        }
        if let Some(filters) = value
            .get("perSourceDoNotDisturbMode")
            .and_then(|v| v.as_object())
        {
            for (source, filter) in filters {
                let source = source.trim();
                if source.is_empty()
                    || source.chars().count() > MAX_NOTIFICATION_SOURCE_CHARS
                    || center.source_filters.len() >= MAX_NOTIFICATION_SOURCES
                {
                    continue;
                }
                if let Some(enabled) = filter.as_bool() {
                    center.source_filters.insert(source.to_string(), enabled);
                }
            }
        }
        center
    }

    fn save_state(&self, config: &std::path::Path) {
        let mut suppressed = self.suppressed.clone();
        suppressed.sort();
        let mut per_source = serde_json::Map::new();
        for (source, enabled) in &self.source_filters {
            per_source.insert(source.clone(), serde_json::Value::Bool(*enabled));
        }
        let value = serde_json::json!({
            "doNotShowAgain": suppressed,
            "doNotDisturbMode": self.do_not_disturb,
            "perSourceDoNotDisturbMode": per_source,
        });
        let Ok(pretty) = serde_json::to_string_pretty(&value) else {
            return;
        };
        let path = notifications_state_path(config);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = crate::services::persist::write_atomic(&path, &format!("{pretty}\n"));
    }

    /// Whether a toast should be shown for a notification source/level. Error
    /// notifications always bypass Do Not Disturb, matching VS Code.
    pub fn should_show_toast(&self, source: &str, level: &str) -> bool {
        if normalized_level(level) == "error" {
            return true;
        }
        if self.do_not_disturb || self.source_do_not_disturb(source) {
            return false;
        }
        true
    }

    pub fn source_do_not_disturb(&self, source: &str) -> bool {
        self.source_filters
            .get(source.trim())
            .copied()
            .unwrap_or(false)
    }

    /// Sources registered by notifications so far, sorted for the picker.
    pub fn sources(&self) -> Vec<String> {
        self.source_filters.keys().cloned().collect()
    }

    pub fn toggle_do_not_disturb(&mut self) -> bool {
        self.do_not_disturb = !self.do_not_disturb;
        self.do_not_disturb
    }

    pub fn toggle_source_do_not_disturb(&mut self, source: &str) -> bool {
        let source = bound_text(source.trim(), MAX_NOTIFICATION_SOURCE_CHARS, true);
        if source.is_empty() {
            return false;
        }
        if !self.source_filters.contains_key(&source)
            && self.source_filters.len() >= MAX_NOTIFICATION_SOURCES
        {
            return false;
        }
        let entry = self.source_filters.entry(source).or_insert(false);
        *entry = !*entry;
        *entry
    }

    pub fn is_suppressed(&self, source: &str, level: &str, message: &str) -> bool {
        let key = suppression_key(source, level, message);
        self.suppressed.iter().any(|existing| existing == &key)
    }

    fn suppress(&mut self, source: &str, level: &str, message: &str) -> bool {
        let key = suppression_key(source, level, message);
        if self.suppressed.iter().any(|existing| existing == &key) {
            return false;
        }
        if self.suppressed.len() >= MAX_SUPPRESSED_NOTIFICATIONS {
            self.suppressed.remove(0);
        }
        self.suppressed.push(key);
        true
    }

    fn push(&mut self, mut record: NotificationRecord) -> bool {
        if self.is_suppressed(&record.source, &record.level, &record.message) {
            return false;
        }
        record.level = normalized_level(&record.level).to_string();
        record.message = bound_text(&record.message, MAX_NOTIFICATION_TEXT_CHARS, true);
        record.detail = bound_text(&record.detail, MAX_NOTIFICATION_DETAIL_CHARS, false);
        record.source = bound_text(
            if record.source.trim().is_empty() {
                "Core"
            } else {
                record.source.trim()
            },
            MAX_NOTIFICATION_SOURCE_CHARS,
            true,
        );
        if record.actions.len() > MAX_NOTIFICATION_ACTIONS {
            record.actions.truncate(MAX_NOTIFICATION_ACTIONS);
        }
        if !self.source_filters.contains_key(&record.source)
            && self.source_filters.len() < MAX_NOTIFICATION_SOURCES
        {
            self.source_filters.insert(record.source.clone(), false);
        }
        if self.open {
            record.read = true;
        } else {
            record.read = false;
            self.unread = self.unread.saturating_add(1);
        }
        self.records.push_back(record);
        while self.records.len() > MAX_NOTIFICATION_HISTORY {
            let dropped = self.records.pop_front();
            if dropped.is_some_and(|record| !record.read) {
                self.unread = self.unread.saturating_sub(1);
            }
        }
        true
    }

    pub fn record(&self, id: u64) -> Option<&NotificationRecord> {
        self.records.iter().find(|record| record.id == id)
    }

    pub fn mark_all_read(&mut self) {
        for record in &mut self.records {
            record.read = true;
        }
        self.unread = 0;
    }

    pub fn remove_record(&mut self, id: u64) {
        if let Some(record) = self.records.iter().find(|record| record.id == id) {
            if !record.read {
                self.unread = self.unread.saturating_sub(1);
            }
        }
        self.records.retain(|record| record.id != id);
    }

    pub fn clear(&mut self) {
        self.records.clear();
        self.unread = 0;
    }

    pub fn visible_records(&self) -> Vec<NotificationRecord> {
        self.records
            .iter()
            .filter(|record| self.filter.matches(&record.level))
            .cloned()
            .collect()
    }
}

fn progress_text(progress: &ExtProgressState) -> (String, String) {
    let title = if progress.title.is_empty() {
        "Working…".to_string()
    } else {
        progress.title.clone()
    };
    let mut detail = progress.message.clone();
    if let Some(value) = progress.value {
        let percent = (value.clamp(0.0, 1.0) * 100.0).round() as i32;
        if detail.is_empty() {
            detail = format!("{percent}%");
        } else {
            detail.push_str(&format!(" {percent}%"));
        }
    }
    (title, detail)
}

impl Workbench {
    fn next_notification_id(&mut self) -> u64 {
        self.notification_counter = self.notification_counter.wrapping_add(1);
        self.notification_counter
    }

    /// Record a notification in the notification center history. Used by
    /// extension notification paths and core notification helpers.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_notification(
        &mut self,
        id: u64,
        request_id: Option<i64>,
        level: &str,
        message: &str,
        detail: &str,
        source: &str,
        actions: Vec<String>,
    ) -> bool {
        self.notification_center.push(NotificationRecord {
            id,
            request_id,
            level: level.to_string(),
            message: message.to_string(),
            detail: detail.to_string(),
            source: source.to_string(),
            actions,
            timestamp_secs: now_secs(),
            read: false,
        })
    }

    pub fn notification_is_suppressed(&self, source: &str, level: &str, message: &str) -> bool {
        self.notification_center.is_suppressed(source, level, message)
    }

    pub fn toggle_do_not_disturb_mode(&mut self) -> bool {
        let enabled = self.notification_center.toggle_do_not_disturb();
        self.notification_center.save_state(&self.config_dir.clone());
        enabled
    }

    pub fn toggle_source_do_not_disturb_mode(&mut self, source: &str) -> bool {
        let enabled = self.notification_center.toggle_source_do_not_disturb(source);
        self.notification_center.save_state(&self.config_dir.clone());
        enabled
    }

    pub(crate) fn open_notification_sources_picker(&mut self, cx: &mut Context<Self>) {
        if self.notification_center.sources().is_empty() {
            self.status_message = Some("No notification sources yet".to_string());
            cx.notify();
            return;
        }
        self.notification_center.open = false;
        self.open_palette(PaletteMode::NotificationSources);
        cx.notify();
    }

    /// Show a core workbench toast notification and add it to the notification
    /// center. Returns `None` when the notification is muted by a previous
    /// "Do Not Show Again" choice. Do Not Disturb still records the notification
    /// in the center but suppresses non-error toasts.
    pub fn show_notification(&mut self, level: &str, text: &str, source: &str) -> Option<u64> {
        if self.notification_center.is_suppressed(source, level, text) {
            return None;
        }
        let show_toast = self.notification_center.should_show_toast(source, level);
        let id = self.next_notification_id();
        self.record_notification(id, None, level, text, "", source, Vec::new());
        if show_toast {
            self.notifications.push(ExtToastNotification {
                id,
                request_id: None,
                level: normalized_level(level).to_string(),
                text: text.to_string(),
                actions: Vec::new(),
            });
            while self.notifications.len() > MAX_TOAST_NOTIFICATIONS {
                let dropped = self.notifications.remove(0);
                if let Some(request_id) = dropped.request_id {
                    self.respond_ext_ui(request_id, serde_json::Value::Null);
                }
            }
        }
        Some(id)
    }

    pub fn toggle_notification_center(&mut self) {
        if self.notification_center.open {
            self.notification_center.open = false;
        } else {
            self.notification_center.open = true;
            self.notification_center.mark_all_read();
        }
    }

    pub fn close_notification_center(&mut self) {
        self.notification_center.open = false;
    }

    pub fn remove_notification_record(&mut self, id: u64) {
        self.notification_center.remove_record(id);
    }

    /// Clear every active toast plus the notification center history.
    pub fn clear_all_notifications(&mut self) {
        self.notification_center.clear();
        let mut request_ids = Vec::new();
        for note in self.notifications.drain(..) {
            if let Some(request_id) = note.request_id {
                request_ids.push(request_id);
            }
        }
        for note in self.ext_notifications.drain(..) {
            request_ids.push(note.request_id);
        }
        let mut seen = std::collections::HashSet::new();
        for request_id in request_ids {
            if seen.insert(request_id) {
                self.respond_ext_ui(request_id, serde_json::Value::Null);
            }
        }
    }

    /// Mute a notification history entry's source/level/message and remove any
    /// active toasts that match it. The choice persists across sessions.
    pub fn suppress_notification(&mut self, id: u64) {
        let Some(record) = self.notification_center.record(id).cloned() else {
            return;
        };
        let changed = self
            .notification_center
            .suppress(&record.source, &record.level, &record.message);
        self.notification_center.remove_record(id);
        if changed {
            self.notification_center.save_state(&self.config_dir.clone());
        }
        let source = record.source.clone();
        let level = record.level.clone();
        let message = record.message.clone();
        // Extension toasts use the fixed extension-host source label.
        if source == EXTENSION_NOTIFICATION_SOURCE {
            let mut ids: Vec<i64> = Vec::new();
            self.notifications.retain(|note| {
                let matched = normalized_level(&note.level) == level && note.text == message;
                if matched {
                    if let Some(request_id) = note.request_id {
                        ids.push(request_id);
                    }
                }
                !matched
            });
            self.ext_notifications.retain(|note| {
                let matched = normalized_level(&note.level) == level && note.message == message;
                if matched {
                    ids.push(note.request_id);
                }
                !matched
            });
            let mut seen = std::collections::HashSet::new();
            for request_id in ids {
                if seen.insert(request_id) {
                    self.respond_ext_ui(request_id, serde_json::Value::Null);
                }
            }
        } else {
            self.notifications.retain(|note| {
                !(normalized_level(&note.level) == level && note.text == message)
            });
        }
    }

    pub(crate) fn render_notification_center(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        if !self.notification_center.open {
            return None;
        }
        let records = self.notification_center.visible_records();
        let filter_label = self.notification_center.filter.label();
        let mut panel = div()
            .id("notification-center")
            .class("notification-center")
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .class("notification-center-header")
                    .child(div().class("notification-center-title").child("Notifications"))
                    .child(
                        div()
                            .id("notification-center-dnd")
                            .class(if self.notification_center.do_not_disturb {
                                "notification-center-action notification-center-dnd active"
                            } else {
                                "notification-center-action notification-center-dnd"
                            })
                            .title("Toggle Do Not Disturb Mode")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_do_not_disturb_mode();
                                cx.notify();
                            }))
                            .child(if self.notification_center.do_not_disturb {
                                "DND: On"
                            } else {
                                "DND: Off"
                            }),
                    )
                    .child(
                        div()
                            .id("notification-center-sources")
                            .class("notification-center-action")
                            .title("Configure Do Not Disturb by Source")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_notification_sources_picker(cx);
                            }))
                            .child("Sources"),
                    )
                    .child(
                        div()
                            .id("notification-center-filter")
                            .class("notification-center-action")
                            .title("Filter Notifications")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.notification_center.filter =
                                    this.notification_center.filter.next();
                                cx.notify();
                            }))
                            .child(filter_label),
                    )
                    .child(
                        div()
                            .id("notification-center-clear-all")
                            .class("notification-center-action")
                            .title("Clear All Notifications")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.clear_all_notifications();
                                cx.notify();
                            }))
                            .child(icons::icon(icons::CLEAR_ALL)),
                    )
                    .child(
                        div()
                            .id("notification-center-close")
                            .class("notification-center-action")
                            .title("Close Notification Center")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.close_notification_center();
                                cx.notify();
                            }))
                            .child(icons::icon(icons::CLOSE)),
                    ),
            );
        if records.is_empty() {
            panel = panel.child(
                div()
                    .class("notification-center-empty")
                    .child("No notifications"),
            );
            return Some(panel);
        }
        for record in records {
            let id = record.id;
            let level_class = normalized_level(&record.level);
            let time = format_output_timestamp(record.timestamp_secs);
            let mut row = div()
                .id(format!("notification-center-{id}"))
                .class(format!("notification-center-row level-{level_class}"))
                .child(
                    div()
                        .class("notification-center-meta")
                        .child(
                            span()
                                .class("notification-center-source")
                                .child(record.source.clone()),
                        )
                        .child(span().class("notification-center-time").child(time)),
                )
                .child(
                    div()
                        .class("notification-center-message")
                        .child(record.message.clone()),
                );
            if !record.detail.is_empty() {
                row = row.child(
                    div()
                        .class("notification-center-detail")
                        .child(record.detail.clone()),
                );
            }
            if !record.actions.is_empty() {
                let mut actions = div().class("notification-center-actions");
                for action in &record.actions {
                    actions = actions.child(
                        span()
                            .class("notification-center-action-label")
                            .child(action.clone()),
                    );
                }
                row = row.child(actions);
            }
            row = row.child(
                div()
                    .class("notification-center-row-actions")
                    .child(
                        div()
                            .id(format!("notification-center-{id}-mute"))
                            .class("notification-center-action notification-center-mute")
                            .title("Do Not Show Again")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.suppress_notification(id);
                                cx.notify();
                            }))
                            .child("Don't Show Again"),
                    )
                    .child(
                        div()
                            .id(format!("notification-center-{id}-dismiss"))
                            .class("notification-center-action")
                            .title("Remove Notification")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_notification_record(id);
                                cx.notify();
                            }))
                            .child(icons::icon(icons::CLOSE)),
                    ),
            );
            panel = panel.child(row);
        }
        Some(panel)
    }

    pub(crate) fn render_progress_notifications(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        let progress_entries: Vec<(i64, ExtProgressState)> = self
            .ext_progress
            .iter()
            .filter(|(_, progress)| progress.location == "notification")
            .map(|(&id, progress)| (id, progress.clone()))
            .collect();
        if progress_entries.is_empty() {
            return None;
        }
        let mut stack = div()
            .id("progress-notifications")
            .class("progress-notifications")
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        for (id, progress) in progress_entries {
            let (title, detail) = progress_text(&progress);
            let percent = progress
                .value
                .map(|value| (value.clamp(0.0, 1.0) * 100.0).round() as i32);
            let mut card = div()
                .id(format!("progress-{id}"))
                .class("notification progress-notification")
                .child(
                    div()
                        .class("progress-notification-header")
                        .child(icons::icon(icons::HISTORY))
                        .child(span().class("progress-notification-title").child(title)),
                );
            if !detail.is_empty() {
                card = card.child(
                    div()
                        .class("progress-notification-message")
                        .child(detail),
                );
            }
            let mut bar = div().class("progress-notification-bar");
            if let Some(percent) = percent {
                let width = percent.clamp(0, 100);
                let mut fill = div().class("progress-notification-fill");
                if width > 0 {
                    fill = fill.attr("style", format!("width: {width}%;"));
                }
                bar = bar.child(fill);
            }
            card = card.child(bar);
            if progress.cancellable {
                card = card.child(
                    div()
                        .id(format!("progress-cancel-{id}"))
                        .class("notification-action progress-cancel")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(host) = &this.exthost {
                                host.cancel_progress(id);
                            }
                            cx.notify();
                        }))
                        .child("Cancel"),
                );
            }
            card = card.child(
                div()
                    .id(format!("progress-close-{id}"))
                    .class("notification-close progress-close")
                    .title("Hide Progress")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.ext_progress.remove(&id);
                        cx.notify();
                    }))
                    .child(icons::icon(icons::CLOSE)),
            );
            stack = stack.child(card);
        }
        Some(stack)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: u64, level: &str, message: &str) -> NotificationRecord {
        NotificationRecord {
            id,
            request_id: None,
            level: level.to_string(),
            message: message.to_string(),
            detail: String::new(),
            source: "Test".to_string(),
            actions: Vec::new(),
            timestamp_secs: 0,
            read: false,
        }
    }

    #[test]
    fn history_unread_filter_and_bounds() {
        let mut center = NotificationCenter::default();
        assert!(center.push(record(1, "info", "one")));
        assert!(center.push(record(2, "warning", "two")));
        assert!(center.push(record(3, "error", "three")));
        assert_eq!(center.unread, 3);
        center.filter = NotificationFilter::Errors;
        assert_eq!(center.visible_records().len(), 1);
        assert_eq!(center.visible_records()[0].message, "three");
        center.filter = NotificationFilter::All;
        center.mark_all_read();
        assert_eq!(center.unread, 0);
        center.open = true;
        assert!(center.push(record(4, "info", "four")));
        assert!(center.records.back().unwrap().read);
        for i in 0..(MAX_NOTIFICATION_HISTORY + 20) {
            assert!(center.push(record(100 + i as u64, "info", "spin")));
        }
        assert_eq!(center.records.len(), MAX_NOTIFICATION_HISTORY);
        assert!(center.records.iter().all(|record| record.read));
    }

    #[test]
    fn suppression_matches_source_level_and_message() {
        let mut center = NotificationCenter::default();
        assert!(center.suppress("Core", "warning", "keep going"));
        assert!(center.is_suppressed("Core", "warn", "keep going"));
        assert!(!center.is_suppressed("Core", "info", "keep going"));
        assert!(!center.is_suppressed("Other", "warning", "keep going"));
        assert!(!center.suppress("Core", "warning", "keep going"));
        let mut count = 0;
        for i in 0..(MAX_SUPPRESSED_NOTIFICATIONS + 10) {
            if center.suppress("Core", "info", &format!("m{i}")) {
                count += 1;
            }
        }
        assert_eq!(count, MAX_SUPPRESSED_NOTIFICATIONS + 10);
        assert_eq!(center.suppressed.len(), MAX_SUPPRESSED_NOTIFICATIONS);
        assert!(!center.is_suppressed("Core", "info", "m0"));
        assert!(center.is_suppressed("Core", "info", "m265"));
    }

    #[test]
    fn do_not_disturb_filters_non_errors_but_keeps_history() {
        let mut center = NotificationCenter::default();
        center.push(record(1, "info", "hello"));
        assert!(center.sources().contains(&"Test".to_string()));
        assert!(center.should_show_toast("Test", "info"));
        assert!(center.should_show_toast("Test", "error"));
        assert!(center.toggle_do_not_disturb());
        assert!(center.do_not_disturb);
        assert!(!center.should_show_toast("Test", "info"));
        assert!(!center.should_show_toast("Test", "warning"));
        assert!(center.should_show_toast("Test", "error"));
        assert!(!center.should_show_toast("Other", "warn"));

        // Per-source DND only affects non-error toasts from that source.
        center.do_not_disturb = false;
        assert!(center.toggle_source_do_not_disturb("Test"));
        assert!(center.source_do_not_disturb("Test"));
        assert!(!center.should_show_toast("Test", "info"));
        assert!(center.should_show_toast("Test", "error"));
        assert!(center.should_show_toast("Other", "info"));
        assert!(!center.toggle_source_do_not_disturb("Test"));
        assert!(!center.source_do_not_disturb("Test"));
        assert!(center.sources().contains(&"Test".to_string()));
    }

    #[test]
    fn filter_labels_and_normalization() {
        assert_eq!(NotificationFilter::All.next().label(), "Errors");
        assert_eq!(Normalized::check("ERROR"), "error");
    }

    struct Normalized;
    impl Normalized {
        fn check(level: &str) -> &'static str {
            normalized_level(level)
        }
    }
}
