//! Git blame parsing and inline-blame label formatting.
//!
//! `git blame --porcelain` emits one header per line, with author/summary
//! metadata repeated only the first time a commit appears. This module parses
//! that stream into a line-indexed table and formats VS Code-style inline
//! labels; all git process I/O lives in the workbench worker layer.

use std::collections::HashMap;

/// One blamed line in a file (zero-based `line`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlameLine {
    pub commit: String,
    pub original_line: usize,
    pub line: usize,
    pub author: String,
    /// Unix timestamp from `author-time`.
    pub author_time: i64,
    pub summary: String,
    pub uncommitted: bool,
}

impl BlameLine {
    /// Short commit hash used in tooltips and labels.
    pub fn short_commit(&self) -> &str {
        let end = self.commit.len().min(8);
        &self.commit[..end]
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlameFile {
    /// Lines sorted by `line`.
    pub lines: Vec<BlameLine>,
    /// Current `git config user.name`, when known.
    pub user_name: Option<String>,
}

impl BlameFile {
    pub fn line(&self, line: usize) -> Option<&BlameLine> {
        self.lines
            .binary_search_by_key(&line, |entry| entry.line)
            .ok()
            .map(|index| &self.lines[index])
    }
}

#[derive(Default)]
struct CommitMeta {
    author: String,
    author_time: i64,
    summary: String,
}

fn is_uncommitted_sha(sha: &str) -> bool {
    !sha.is_empty() && sha.bytes().all(|byte| byte == b'0')
}

/// Parse `git blame --porcelain` output.
pub fn parse_porcelain(input: &str) -> BlameFile {
    let mut meta: HashMap<String, CommitMeta> = HashMap::new();
    let mut lines: Vec<BlameLine> = Vec::new();
    let mut current: Option<(String, usize, usize)> = None;
    for raw in input.lines() {
        if let Some(content_line) = raw.strip_prefix('\t') {
            let _ = content_line;
            if let Some((sha, original_line, line)) = current.take() {
                let info = meta.get(&sha);
                lines.push(BlameLine {
                    uncommitted: is_uncommitted_sha(&sha),
                    commit: sha.clone(),
                    original_line,
                    line,
                    author: info.map(|m| m.author.clone()).unwrap_or_default(),
                    author_time: info.map(|m| m.author_time).unwrap_or(0),
                    summary: info.map(|m| m.summary.clone()).unwrap_or_default(),
                });
            }
            continue;
        }
        // Metadata lines are `key value` pairs. Header lines start with a
        // hex SHA (or all-zero SHA for uncommitted lines).
        if let Some((key, value)) = raw.split_once(' ') {
            let is_header = matches!(
                key,
                "author"
                    | "author-mail"
                    | "author-time"
                    | "author-tz"
                    | "committer"
                    | "committer-mail"
                    | "committer-time"
                    | "committer-tz"
                    | "summary"
                    | "previous"
                    | "filename"
                    | "boundary"
            );
            if is_header {
                if let Some((sha, _, _)) = &current {
                    let entry = meta.entry(sha.clone()).or_default();
                    match key {
                        "author" => entry.author = value.to_string(),
                        "author-time" => {
                            entry.author_time = value.trim().parse().unwrap_or(0);
                        }
                        "summary" => entry.summary = value.to_string(),
                        _ => {}
                    }
                }
                continue;
            }
        }
        if raw == "boundary" {
            continue;
        }
        let mut parts = raw.split_whitespace();
        let (Some(sha), Some(orig), Some(final_line)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if sha.len() < 7 || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        let (Ok(original_line), Ok(line)) = (orig.parse::<usize>(), final_line.parse::<usize>())
        else {
            continue;
        };
        current = Some((
            sha.to_string(),
            original_line.saturating_sub(1),
            line.saturating_sub(1),
        ));
    }
    lines.sort_by_key(|entry| entry.line);
    lines.dedup_by_key(|entry| entry.line);
    BlameFile {
        lines,
        user_name: None,
    }
}

/// Human-readable relative age for an inline blame label.
pub fn relative_time(seconds_ago: i64) -> String {
    let seconds = seconds_ago.max(0);
    if seconds < 60 {
        return "just now".to_string();
    }
    let unit = |value: i64, name: &str| {
        if value == 1 {
            format!("1 {name} ago")
        } else {
            format!("{value} {name}s ago")
        }
    };
    let minutes = seconds / 60;
    if minutes < 60 {
        return unit(minutes, "minute");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return unit(hours, "hour");
    }
    let days = hours / 24;
    if days < 30 {
        return unit(days, "day");
    }
    let months = days / 30;
    if months < 12 {
        return unit(months, "month");
    }
    unit(days / 365, "year")
}

/// Format the inline blame label shown at the end of the cursor line.
pub fn inline_blame_text(line: &BlameLine, user_name: Option<&str>, now_unix: i64) -> String {
    if line.uncommitted {
        return "You, uncommitted changes".to_string();
    }
    let who = if user_name.is_some_and(|name| name.trim() == line.author.trim()) {
        "You"
    } else if line.author.trim().is_empty() {
        "Unknown"
    } else {
        line.author.trim()
    };
    let age = relative_time(now_unix.saturating_sub(line.author_time));
    if line.summary.trim().is_empty() {
        format!("{who}, {age}")
    } else {
        format!("{who}, {age} • {}", line.summary.trim())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PORCELAIN: &str = "d45190dadf9e7dab481a9196288733a9135e1980 1 1 1\n\
author Alice\n\
author-mail <a@b.c>\n\
author-time 1700000000\n\
author-tz +0000\n\
committer Alice\n\
committer-mail <a@b.c>\n\
committer-time 1700000000\n\
committer-tz +0000\n\
summary initial commit\n\
boundary\n\
filename f.txt\n\
\tone\n\
0000000000000000000000000000000000000000 2 2 2\n\
author Not Committed Yet\n\
author-mail <not.committed.yet>\n\
author-time 1700003600\n\
author-tz +0000\n\
committer Not Committed Yet\n\
committer-mail <not.committed.yet>\n\
committer-time 1700003600\n\
committer-tz +0000\n\
summary Version of f.txt from f.txt\n\
previous d45190dadf9e7dab481a9196288733a9135e1980 f.txt\n\
filename f.txt\n\
\tTWO\n\
0000000000000000000000000000000000000000 3 3\n\
\tthree\n";

    #[test]
    fn parses_porcelain_and_reuses_commit_metadata() {
        let file = parse_porcelain(PORCELAIN);
        assert_eq!(file.lines.len(), 3);
        let first = file.line(0).unwrap();
        assert_eq!(first.author, "Alice");
        assert_eq!(first.summary, "initial commit");
        assert_eq!(first.author_time, 1_700_000_000);
        assert_eq!(first.short_commit(), "d45190da");
        assert!(!first.uncommitted);
        let second = file.line(1).unwrap();
        assert!(second.uncommitted);
        assert_eq!(second.author, "Not Committed Yet");
        let third = file.line(2).unwrap();
        // Repeated all-zero header without metadata still resolves via cache.
        assert!(third.uncommitted);
        assert_eq!(third.author, "Not Committed Yet");
    }

    #[test]
    fn formats_inline_labels_and_relative_times() {
        let file = parse_porcelain(PORCELAIN);
        let first = file.line(0).unwrap();
        let label = inline_blame_text(first, Some("Alice"), 1_700_000_000 + 3 * 86400);
        assert_eq!(label, "You, 3 days ago • initial commit");
        let other = inline_blame_text(first, Some("Bob"), 1_700_000_000 + 120);
        assert_eq!(other, "Alice, 2 minutes ago • initial commit");
        assert_eq!(relative_time(10), "just now");
        assert_eq!(relative_time(3600), "1 hour ago");
        assert_eq!(relative_time(86400 * 45), "1 month ago");
        assert_eq!(relative_time(86400 * 800), "2 years ago");
        let uncommitted = file.line(1).unwrap();
        assert_eq!(
            inline_blame_text(uncommitted, Some("Alice"), 1_700_000_000),
            "You, uncommitted changes"
        );
    }
}
