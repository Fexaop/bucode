//! Workspace problem navigation (VS Code's Go to Next/Previous Problem).
//!
//! LSP and task diagnostics are gathered into one path-sorted marker list.
//! F8 / Shift+F8 move strictly forward / backward from the active cursor,
//! wrapping across files like VS Code's `MarkerNavigationService`.

use std::path::{Path, PathBuf};

use crate::model::document::{Position, char_col_from_utf16, utf16_col};

use super::{FocusArea, LINE_H, Workbench};

#[derive(Clone, Debug)]
struct ProblemMarker {
    path: PathBuf,
    line: u32,
    character: u32,
    severity: u8,
    message: String,
}

/// Pick the next (or previous) marker relative to `current` in path/position
/// order. `None` means there are no markers. Markers at the exact current
/// position are skipped, and navigation wraps around the ends.
fn select_marker(
    markers: &[ProblemMarker],
    current: Option<(&Path, u32, u32)>,
    forward: bool,
) -> Option<usize> {
    if markers.is_empty() {
        return None;
    }
    let len = markers.len();
    let Some((path, line, character)) = current else {
        return Some(if forward { 0 } else { len - 1 });
    };
    let key = (path, line, character);
    if forward {
        let index = markers.partition_point(|m| {
            (m.path.as_path(), m.line, m.character) <= key
        });
        Some(if index == len { 0 } else { index })
    } else {
        let index = markers.partition_point(|m| {
            (m.path.as_path(), m.line, m.character) < key
        });
        Some(if index == 0 { len - 1 } else { index - 1 })
    }
}

fn normalized_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

impl Workbench {
    fn collect_problem_markers(&self) -> Vec<ProblemMarker> {
        let mut markers = Vec::new();
        for (path, list) in self
            .diagnostics
            .iter()
            .chain(self.task_diagnostics.iter())
        {
            let path = normalized_path(path);
            for diag in list {
                markers.push(ProblemMarker {
                    path: path.clone(),
                    line: diag.range.start.line,
                    character: diag.range.start.character,
                    severity: diag.severity_code(),
                    message: diag.message.clone(),
                });
            }
        }
        markers.sort_by(|a, b| {
            a.path
                .cmp(&b.path)
                .then(a.line.cmp(&b.line))
                .then(a.character.cmp(&b.character))
                .then(a.severity.cmp(&b.severity))
                .then(a.message.cmp(&b.message))
        });
        markers
    }

    /// Go to the next (`forward = true`) or previous problem across the
    /// workspace. F8 / Shift+F8 in VS Code.
    pub(crate) fn go_to_problem(&mut self, forward: bool) {
        let markers = self.collect_problem_markers();
        let current = self.active_doc().and_then(|open| {
            let path = open.doc.path.as_deref()?;
            let path = normalized_path(path);
            let cursor = open.doc.cursor();
            let line_text = if cursor.line < open.doc.line_count() {
                open.doc.line(cursor.line).into_owned()
            } else {
                String::new()
            };
            let col = utf16_col(&line_text, cursor.col);
            Some((
                path,
                cursor.line as u32,
                col,
            ))
        });
        let current_key = current
            .as_ref()
            .map(|(path, line, col)| (path.as_path(), *line, *col));
        let Some(index) = select_marker(&markers, current_key, forward) else {
            self.status_message = Some("No problems have been detected in the workspace.".into());
            return;
        };
        let marker = &markers[index];
        let target = marker.path.clone();
        let line = marker.line;
        let utf16 = marker.character;
        if !self.load_file_checked(&target) {
            return;
        }
        let Some(idx) = self.active else {
            return;
        };
        let active_key = self
            .docs
            .get(idx)
            .and_then(|open| open.doc.path.as_deref())
            .map(normalized_path);
        if active_key.as_deref() != Some(target.as_path()) {
            return;
        }
        let line_count = self.docs[idx].doc.line_count();
        let line = (line as usize).min(line_count.saturating_sub(1));
        let line_text = self.docs[idx].doc.line(line).into_owned();
        let col = char_col_from_utf16(&line_text, utf16);
        self.docs[idx]
            .doc
            .set_cursor(Position::new(line, col), false);
        self.docs[idx].extra_cursors.clear();
        self.docs[idx].scroll_y =
            (line as f32 * LINE_H - self.geom.vp_h * 0.35).max(0.0);
        self.clamp_scroll();
        self.ensure_cursor_visible();
        self.focus = FocusArea::Editor;
        self.sync_navigation_location(super::navigation::NavReason::Navigation);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marker(path: &str, line: u32, character: u32) -> ProblemMarker {
        ProblemMarker {
            path: PathBuf::from(path),
            line,
            character,
            severity: 1,
            message: String::new(),
        }
    }

    #[test]
    fn selects_next_and_previous_markers_with_wraparound() {
        let markers = vec![
            marker("/ws/a.rs", 1, 2),
            marker("/ws/a.rs", 4, 0),
            marker("/ws/b.rs", 0, 1),
        ];
        let a = Path::new("/ws/a.rs");
        let b = Path::new("/ws/b.rs");

        // Starts strictly after the cursor.
        assert_eq!(
            select_marker(&markers, Some((a, 0, 0)), true),
            Some(0)
        );
        // Exact marker position is skipped going forward.
        assert_eq!(
            select_marker(&markers, Some((a, 1, 2)), true),
            Some(1)
        );
        assert_eq!(
            select_marker(&markers, Some((a, 4, 0)), true),
            Some(2)
        );
        // Wraps from the end back to the first marker.
        assert_eq!(
            select_marker(&markers, Some((b, 9, 0)), true),
            Some(0)
        );

        // Previous skips the exact position and wraps from the first.
        assert_eq!(
            select_marker(&markers, Some((a, 1, 2)), false),
            Some(2)
        );
        assert_eq!(
            select_marker(&markers, Some((a, 4, 0)), false),
            Some(0)
        );
        assert_eq!(
            select_marker(&markers, Some((a, 0, 0)), false),
            Some(2)
        );

        // No active file starts at the first / last marker.
        assert_eq!(select_marker(&markers, None, true), Some(0));
        assert_eq!(select_marker(&markers, None, false), Some(2));
        assert_eq!(select_marker(&[], Some((a, 0, 0)), true), None);
    }
}
