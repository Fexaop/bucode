//! Output panel channels.
//!
//! Each channel keeps a bounded `VecDeque` of timestamped lines so appends and
//! evictions are O(1) even while an extension host is flooding the panel.
//! Partial writes (`append` without a newline) are buffered in `pending` and
//! only promoted to an entry once a newline arrives. The legacy flat
//! `lsp_output` buffer stays as a bounded mirror for diagnostics/tests.

use std::collections::VecDeque;
use std::time::{SystemTime, UNIX_EPOCH};

use super::Workbench;

pub const DEFAULT_OUTPUT_CHANNEL: &str = "Extension Host";

const MAX_OUTPUT_CHANNELS: usize = 64;
const MAX_OUTPUT_LINES_PER_CHANNEL: usize = 2000;
const MAX_OUTPUT_LINE_BYTES: usize = 4096;
const MAX_OUTPUT_RENDER_LINES: usize = 400;

/// Severity threshold for the Output panel's level filter. Unknown lines are
/// treated as `Info`, matching VS Code's log-level behavior.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OutputLevelFilter {
    #[default]
    All,
    Error,
    Warning,
    Info,
    Debug,
    Trace,
}

impl OutputLevelFilter {
    pub fn label(self) -> &'static str {
        match self {
            OutputLevelFilter::All => "All",
            OutputLevelFilter::Error => "Errors",
            OutputLevelFilter::Warning => "Warnings",
            OutputLevelFilter::Info => "Info",
            OutputLevelFilter::Debug => "Debug",
            OutputLevelFilter::Trace => "Trace",
        }
    }

    pub fn next(self) -> Self {
        match self {
            OutputLevelFilter::All => OutputLevelFilter::Error,
            OutputLevelFilter::Error => OutputLevelFilter::Warning,
            OutputLevelFilter::Warning => OutputLevelFilter::Info,
            OutputLevelFilter::Info => OutputLevelFilter::Debug,
            OutputLevelFilter::Debug => OutputLevelFilter::Trace,
            OutputLevelFilter::Trace => OutputLevelFilter::All,
        }
    }

    fn rank(self) -> Option<u8> {
        match self {
            OutputLevelFilter::All => None,
            OutputLevelFilter::Error => Some(0),
            OutputLevelFilter::Warning => Some(1),
            OutputLevelFilter::Info => Some(2),
            OutputLevelFilter::Debug => Some(3),
            OutputLevelFilter::Trace => Some(4),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutputLevel {
    Error,
    Warning,
    Info,
    Debug,
    Trace,
}

impl OutputLevel {
    fn rank(self) -> u8 {
        match self {
            OutputLevel::Error => 0,
            OutputLevel::Warning => 1,
            OutputLevel::Info => 2,
            OutputLevel::Debug => 3,
            OutputLevel::Trace => 4,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputEntry {
    pub text: String,
    /// Unix seconds when the line was completed.
    pub timestamp_secs: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputChannel {
    pub name: String,
    pub entries: VecDeque<OutputEntry>,
    /// Per-channel Output panel view state, preserved while switching channels.
    pub filter: String,
    pub level_filter: OutputLevelFilter,
    pub timestamps: bool,
    pub word_wrap: bool,
    pub scroll_locked: bool,
    pending: String,
    pending_timestamp: u64,
}

impl OutputChannel {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            entries: VecDeque::new(),
            filter: String::new(),
            level_filter: OutputLevelFilter::All,
            timestamps: false,
            word_wrap: false,
            scroll_locked: false,
            pending: String::new(),
            pending_timestamp: 0,
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.pending.clear();
        self.pending_timestamp = 0;
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.pending.is_empty()
    }

    fn push_entry(&mut self, text: String, timestamp_secs: u64) {
        self.entries.push_back(OutputEntry {
            text,
            timestamp_secs,
        });
        while self.entries.len() > MAX_OUTPUT_LINES_PER_CHANNEL {
            self.entries.pop_front();
        }
    }

    /// Store one complete line (internal workbench log helper).
    fn push_line(&mut self, line: String, timestamp_secs: u64) {
        if !self.pending.is_empty() {
            let pending = std::mem::take(&mut self.pending);
            let ts = self.pending_timestamp;
            self.push_entry(pending, ts);
        }
        self.push_entry(bound_output_line(line), timestamp_secs);
    }

    /// Append raw extension text. Returns the completed lines so callers can
    /// keep the legacy flat mirror in sync.
    fn append_text(&mut self, text: &str, timestamp_secs: u64) -> Vec<String> {
        let mut completed = Vec::new();
        for segment in text.split_inclusive('\n') {
            let has_newline = segment.ends_with('\n');
            let piece = segment.strip_suffix('\n').unwrap_or(segment);
            let piece = piece.strip_suffix('\r').unwrap_or(piece);
            if self.pending.is_empty() {
                self.pending_timestamp = timestamp_secs;
            }
            append_bounded(&mut self.pending, piece);
            if has_newline {
                let mut line = std::mem::take(&mut self.pending);
                line = line.trim_end_matches('\r').to_string();
                let ts = self.pending_timestamp;
                self.push_entry(line.clone(), ts);
                completed.push(line);
            }
        }
        completed
    }

    fn display_entries(&self) -> impl Iterator<Item = (&str, u64)> {
        self.entries
            .iter()
            .map(|entry| (entry.text.as_str(), entry.timestamp_secs))
            .chain(
                (!self.pending.is_empty())
                    .then_some((self.pending.as_str(), self.pending_timestamp)),
            )
    }
}

fn append_bounded(target: &mut String, chunk: &str) {
    if target.len() >= MAX_OUTPUT_LINE_BYTES || chunk.is_empty() {
        return;
    }
    let room = MAX_OUTPUT_LINE_BYTES - target.len();
    if chunk.len() <= room {
        target.push_str(chunk);
        return;
    }
    let mut end = room;
    while end > 0 && !chunk.is_char_boundary(end) {
        end -= 1;
    }
    target.push_str(&chunk[..end]);
}

fn bound_output_line(line: String) -> String {
    if line.len() <= MAX_OUTPUT_LINE_BYTES {
        return line;
    }
    let mut end = MAX_OUTPUT_LINE_BYTES.saturating_sub('…'.len_utf8());
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = line[..end].to_string();
    out.push('…');
    out
}

fn line_level(text: &str) -> OutputLevel {
    let trimmed = text.trim_start();
    let lower_prefix = |prefix: &str| {
        trimmed
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    };
    if lower_prefix("[error]")
        || lower_prefix("[err]")
        || lower_prefix("error:")
        || lower_prefix("error ")
    {
        OutputLevel::Error
    } else if lower_prefix("[warn]")
        || lower_prefix("[warning]")
        || lower_prefix("warn:")
        || lower_prefix("warning:")
        || lower_prefix("warn ")
    {
        OutputLevel::Warning
    } else if lower_prefix("[debug]") || lower_prefix("debug:") || lower_prefix("debug ") {
        OutputLevel::Debug
    } else if lower_prefix("[trace]") || lower_prefix("trace:") || lower_prefix("trace ") {
        OutputLevel::Trace
    } else if lower_prefix("[info]") || lower_prefix("info:") || lower_prefix("info ") {
        OutputLevel::Info
    } else {
        OutputLevel::Info
    }
}

fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    if needle.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

fn line_matches(text: &str, needle: &str, level_filter: OutputLevelFilter) -> bool {
    if !contains_ignore_ascii_case(text, needle) {
        return false;
    }
    match level_filter.rank() {
        None => true,
        Some(max_rank) => line_level(text).rank() <= max_rank,
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Format a Unix timestamp as UTC `HH:MM:SS` for the Output timestamp toggle.
/// Core uses UTC to avoid pulling a local-time crate into the release binary.
pub fn format_output_timestamp(timestamp_secs: u64) -> String {
    let day = timestamp_secs % 86_400;
    let hours = day / 3600;
    let minutes = (day % 3600) / 60;
    let seconds = day % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}

impl Workbench {
    fn ensure_output_channel(&mut self, name: &str) -> usize {
        let name = if name.trim().is_empty() {
            DEFAULT_OUTPUT_CHANNEL
        } else {
            name.trim()
        };
        if let Some(idx) = self
            .output_channels
            .iter()
            .position(|channel| channel.name == name)
        {
            return idx;
        }
        if self.output_channels.len() >= MAX_OUTPUT_CHANNELS {
            // Evict the oldest channel that is neither the default nor active.
            let active = self.active_output_channel.clone();
            if let Some(pos) = self.output_channels.iter().position(|channel| {
                channel.name != DEFAULT_OUTPUT_CHANNEL && channel.name != active
            }) {
                self.output_channels.remove(pos);
            }
        }
        self.output_channels.push(OutputChannel::new(name));
        self.output_channels.len() - 1
    }

    fn push_flat_output(&mut self, line: String) {
        self.lsp_output.push(line);
        if self.lsp_output.len() > MAX_OUTPUT_LINES_PER_CHANNEL {
            let drop = self.lsp_output.len() - MAX_OUTPUT_LINES_PER_CHANNEL;
            self.lsp_output.drain(..drop);
        }
    }

    /// Append an internal workbench log line to the default channel.
    pub(super) fn push_output(&mut self, line: String) {
        let timestamp_secs = now_secs();
        let idx = self.ensure_output_channel(DEFAULT_OUTPUT_CHANNEL);
        let bounded = bound_output_line(line);
        self.output_channels[idx].push_line(bounded.clone(), timestamp_secs);
        self.push_flat_output(bounded);
    }

    /// Append raw text (possibly multiple lines or a partial line) to a named
    /// output channel. An empty payload is the extension protocol's `clear()`.
    pub fn write_output_channel(&mut self, channel: &str, text: &str) {
        let name = if channel.trim().is_empty() {
            DEFAULT_OUTPUT_CHANNEL.to_string()
        } else {
            channel.trim().to_string()
        };
        if text.is_empty() {
            self.clear_output_channel(&name);
            return;
        }
        let timestamp_secs = now_secs();
        let idx = self.ensure_output_channel(&name);
        let completed = self.output_channels[idx].append_text(text, timestamp_secs);
        for line in completed {
            self.push_flat_output(format!("[{name}] {line}"));
        }
    }

    /// Persist the live Output panel controls into the active channel before
    /// switching or mutating another channel.
    pub(super) fn sync_active_output_state(&mut self) {
        let active = self.active_output_channel_name().to_string();
        if let Some(channel) = self
            .output_channels
            .iter_mut()
            .find(|channel| channel.name == active)
        {
            channel.filter = self.output_filter.clone();
            channel.level_filter = self.output_level_filter;
            channel.timestamps = self.output_timestamps;
            channel.word_wrap = self.output_word_wrap;
            channel.scroll_locked = self.output_scroll_locked;
        }
    }

    fn load_output_channel_state(&mut self, name: &str) {
        if let Some(channel) = self.output_channels.iter().find(|channel| channel.name == name) {
            self.output_filter = channel.filter.clone();
            self.output_level_filter = channel.level_filter;
            self.output_timestamps = channel.timestamps;
            self.output_word_wrap = channel.word_wrap;
            self.output_scroll_locked = channel.scroll_locked;
        }
    }

    pub fn select_output_channel(&mut self, name: &str) {
        let name = if name.trim().is_empty() {
            DEFAULT_OUTPUT_CHANNEL.to_string()
        } else {
            name.trim().to_string()
        };
        self.sync_active_output_state();
        self.ensure_output_channel(&name);
        self.active_output_channel = name;
        self.load_output_channel_state(&self.active_output_channel.clone());
        self.output_channel_menu_open = false;
    }

    pub fn set_output_filter(&mut self, value: impl Into<String>) {
        self.output_filter = value.into().trim().to_string();
        self.sync_active_output_state();
    }

    pub fn toggle_output_timestamps(&mut self) {
        self.output_timestamps = !self.output_timestamps;
        self.sync_active_output_state();
    }

    pub fn cycle_output_level_filter(&mut self) {
        self.output_level_filter = self.output_level_filter.next();
        self.sync_active_output_state();
    }

    pub fn toggle_output_word_wrap(&mut self) {
        self.output_word_wrap = !self.output_word_wrap;
        self.sync_active_output_state();
    }

    pub fn toggle_output_scroll_lock(&mut self) {
        self.output_scroll_locked = !self.output_scroll_locked;
        self.sync_active_output_state();
    }

    /// Remove a non-default channel (channel list management). The default
    /// Extension Host channel stays available for internal logs.
    pub fn remove_output_channel(&mut self, name: &str) -> bool {
        let name = name.trim();
        if name.is_empty() || name == DEFAULT_OUTPUT_CHANNEL {
            return false;
        }
        let Some(pos) = self
            .output_channels
            .iter()
            .position(|channel| channel.name == name)
        else {
            return false;
        };
        let was_active = self.active_output_channel_name() == name;
        self.output_channels.remove(pos);
        let prefix = format!("[{name}] ");
        self.lsp_output.retain(|line| !line.starts_with(&prefix));
        if was_active {
            self.active_output_channel = DEFAULT_OUTPUT_CHANNEL.to_string();
            self.load_output_channel_state(DEFAULT_OUTPUT_CHANNEL);
            self.output_channel_menu_open = false;
        }
        true
    }

    pub fn clear_output_channel(&mut self, name: &str) {
        let name = if name.trim().is_empty() {
            DEFAULT_OUTPUT_CHANNEL
        } else {
            name.trim()
        };
        if let Some(channel) = self
            .output_channels
            .iter_mut()
            .find(|channel| channel.name == name)
        {
            channel.clear();
        }
        if name == DEFAULT_OUTPUT_CHANNEL {
            self.lsp_output.clear();
        }
    }

    pub fn clear_active_output_channel(&mut self) {
        let name = self.active_output_channel_name().to_string();
        self.clear_output_channel(&name);
    }

    pub fn active_output_channel_name(&self) -> &str {
        if self
            .output_channels
            .iter()
            .any(|channel| channel.name == self.active_output_channel)
        {
            &self.active_output_channel
        } else {
            DEFAULT_OUTPUT_CHANNEL
        }
    }

    pub fn active_output_channel_is_empty(&self) -> bool {
        let name = self.active_output_channel_name();
        self.output_channels
            .iter()
            .find(|channel| channel.name == name)
            .is_none_or(OutputChannel::is_empty)
    }

    /// Lines currently visible in the Output panel after applying the active
    /// channel's text filter and severity threshold. Bounded to the newest 400
    /// matching lines so rendering stays cheap regardless of buffer size.
    pub fn output_display_lines(&self) -> Vec<String> {
        let name = self.active_output_channel_name();
        let Some(channel) = self
            .output_channels
            .iter()
            .find(|channel| channel.name == name)
        else {
            return Vec::new();
        };
        let needle = self.output_filter.trim();
        let mut visible: VecDeque<(&str, u64)> =
            VecDeque::with_capacity(MAX_OUTPUT_RENDER_LINES);
        for (text, timestamp) in channel.display_entries() {
            if !line_matches(text, needle, self.output_level_filter) {
                continue;
            }
            if visible.len() == MAX_OUTPUT_RENDER_LINES {
                visible.pop_front();
            }
            visible.push_back((text, timestamp));
        }
        visible
            .into_iter()
            .map(|(text, timestamp)| {
                if self.output_timestamps {
                    format!("{} {text}", format_output_timestamp(timestamp))
                } else {
                    text.to_string()
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_text_buffers_partial_lines_and_splits_newlines() {
        let mut channel = OutputChannel::new("Test");
        assert!(channel.append_text("par", 10).is_empty());
        assert_eq!(channel.pending, "par");
        assert_eq!(
            channel.append_text("tial\nline two\r\nthree", 11),
            vec!["partial".to_string(), "line two".to_string()]
        );
        assert_eq!(channel.entries.len(), 2);
        assert_eq!(channel.pending, "three");
        let all: Vec<&str> = channel.display_entries().map(|(text, _)| text).collect();
        assert_eq!(all, vec!["partial", "line two", "three"]);
    }

    #[test]
    fn channel_entries_are_bounded_and_lines_truncated() {
        let mut channel = OutputChannel::new("Test");
        for i in 0..(MAX_OUTPUT_LINES_PER_CHANNEL + 50) {
            channel.push_line(format!("line {i}"), i as u64);
        }
        assert_eq!(channel.entries.len(), MAX_OUTPUT_LINES_PER_CHANNEL);
        assert_eq!(channel.entries.front().unwrap().text, "line 50");
        let huge = "x".repeat(MAX_OUTPUT_LINE_BYTES * 2);
        channel.push_line(huge, 1);
        assert!(channel.entries.back().unwrap().text.len() <= MAX_OUTPUT_LINE_BYTES);
        assert!(channel.entries.back().unwrap().text.ends_with('…'));
    }

    #[test]
    fn level_and_text_filters_match_expected_lines() {
        let error = "[error] boom";
        let warn = "[warn] careful";
        let info = "ready";
        let debug = "[debug] detail";
        assert!(line_matches(error, "boom", OutputLevelFilter::All));
        assert!(line_matches(error, "BOOM", OutputLevelFilter::Error));
        assert!(!line_matches(warn, "careful", OutputLevelFilter::Error));
        assert!(line_matches(warn, "careful", OutputLevelFilter::Warning));
        assert!(!line_matches(debug, "detail", OutputLevelFilter::Info));
        assert!(line_matches(debug, "", OutputLevelFilter::Debug));
        assert!(line_matches(info, "", OutputLevelFilter::Info));
        assert_eq!(format_output_timestamp(3661), "01:01:01");
        assert_eq!(
            OutputLevelFilter::All.next().label(),
            OutputLevelFilter::Error.label()
        );
    }
}
