//! Single-line text editing helpers for the palette, input prompts, and
//! extension QuickPick/InputBox overlays.
//!
//! Every overlay keeps its text in a `String` plus a char-index cursor and an
//! optional selection anchor. These helpers centralize UTF-8-safe editing,
//! selection replacement, word deletion, and cursor movement so all quick
//! input surfaces behave the same way.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CursorMove {
    Left { word: bool },
    Right { word: bool },
    Home,
    End,
}

fn byte_index(value: &str, char_idx: usize) -> usize {
    value
        .char_indices()
        .nth(char_idx)
        .map(|(byte, _)| byte)
        .unwrap_or(value.len())
}

/// Clamp cursor/anchor to the current value and collapse empty selections.
pub(crate) fn normalize(value: &str, cursor: &mut usize, anchor: &mut Option<usize>) {
    let len = value.chars().count();
    *cursor = (*cursor).min(len);
    *anchor = anchor.and_then(|anchor| {
        let anchor = anchor.min(len);
        (anchor != *cursor).then_some(anchor)
    });
}

fn selection_range(cursor: usize, anchor: Option<usize>) -> Option<(usize, usize)> {
    let anchor = anchor?;
    if anchor == cursor {
        None
    } else {
        Some((anchor.min(cursor), anchor.max(cursor)))
    }
}

/// Return the selected char range `(start, end)` with `start < end`, if any.
pub(crate) fn selection(value_len: usize, cursor: usize, anchor: Option<usize>) -> Option<(usize, usize)> {
    let cursor = cursor.min(value_len);
    selection_range(cursor, anchor.map(|anchor| anchor.min(value_len)))
}

pub(crate) fn select_all(value: &str, cursor: &mut usize, anchor: &mut Option<usize>) {
    let len = value.chars().count();
    *cursor = len;
    *anchor = (len > 0).then_some(0);
}

/// Replace the selection (or insert at the cursor) and move the cursor after
/// the inserted text. Returns true when the value changed.
pub(crate) fn insert_text(
    value: &mut String,
    cursor: &mut usize,
    anchor: &mut Option<usize>,
    text: &str,
) -> bool {
    if text.is_empty() {
        return false;
    }
    normalize(value, cursor, anchor);
    let inserted_chars = text.chars().count();
    if let Some((start, end)) = selection_range(*cursor, *anchor) {
        let start_byte = byte_index(value, start);
        let end_byte = byte_index(value, end);
        value.replace_range(start_byte..end_byte, text);
        *cursor = start + inserted_chars;
    } else {
        let at = byte_index(value, *cursor);
        value.insert_str(at, text);
        *cursor += inserted_chars;
    }
    *anchor = None;
    true
}

fn word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn prev_word_boundary(chars: &[char], cursor: usize) -> usize {
    let mut i = cursor.min(chars.len());
    while i > 0 && chars[i - 1].is_whitespace() {
        i -= 1;
    }
    if i > 0 {
        if word_char(chars[i - 1]) {
            while i > 0 && word_char(chars[i - 1]) {
                i -= 1;
            }
        } else {
            while i > 0 && !chars[i - 1].is_whitespace() && !word_char(chars[i - 1]) {
                i -= 1;
            }
            while i > 0 && word_char(chars[i - 1]) {
                i -= 1;
            }
        }
    }
    i
}

fn next_word_boundary(chars: &[char], cursor: usize) -> usize {
    let mut i = cursor.min(chars.len());
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    if i < chars.len() {
        if word_char(chars[i]) {
            while i < chars.len() && word_char(chars[i]) {
                i += 1;
            }
        } else {
            while i < chars.len() && !chars[i].is_whitespace() && !word_char(chars[i]) {
                i += 1;
            }
        }
    }
    i
}

/// Delete backward (selection, character, or word). Returns true if edited.
pub(crate) fn backspace(
    value: &mut String,
    cursor: &mut usize,
    anchor: &mut Option<usize>,
    word: bool,
) -> bool {
    normalize(value, cursor, anchor);
    if let Some((start, end)) = selection_range(*cursor, *anchor) {
        let start_byte = byte_index(value, start);
        let end_byte = byte_index(value, end);
        value.replace_range(start_byte..end_byte, "");
        *cursor = start;
        *anchor = None;
        return true;
    }
    if *cursor == 0 {
        return false;
    }
    let chars: Vec<char> = value.chars().collect();
    let target = if word {
        prev_word_boundary(&chars, *cursor)
    } else {
        *cursor - 1
    };
    let start_byte = byte_index(value, target);
    let end_byte = byte_index(value, *cursor);
    value.replace_range(start_byte..end_byte, "");
    *cursor = target;
    *anchor = None;
    true
}

/// Delete forward (selection, character, or word). Returns true if edited.
pub(crate) fn delete_forward(
    value: &mut String,
    cursor: &mut usize,
    anchor: &mut Option<usize>,
    word: bool,
) -> bool {
    normalize(value, cursor, anchor);
    if let Some((start, end)) = selection_range(*cursor, *anchor) {
        let start_byte = byte_index(value, start);
        let end_byte = byte_index(value, end);
        value.replace_range(start_byte..end_byte, "");
        *cursor = start;
        *anchor = None;
        return true;
    }
    let len = value.chars().count();
    if *cursor >= len {
        return false;
    }
    let chars: Vec<char> = value.chars().collect();
    let target = if word {
        next_word_boundary(&chars, *cursor)
    } else {
        *cursor + 1
    };
    let start_byte = byte_index(value, *cursor);
    let end_byte = byte_index(value, target);
    value.replace_range(start_byte..end_byte, "");
    *anchor = None;
    true
}

/// Move the cursor and optionally extend the selection.
pub(crate) fn move_cursor(
    value: &str,
    cursor: &mut usize,
    anchor: &mut Option<usize>,
    motion: CursorMove,
    extend: bool,
) {
    normalize(value, cursor, anchor);
    let chars: Vec<char> = value.chars().collect();
    let len = chars.len();
    let old = *cursor;
    let (start, end) = selection_range(*cursor, *anchor).unwrap_or((old, old));
    let target = match motion {
        CursorMove::Left { word } => {
            if !extend && anchor.is_some() && old == end {
                start
            } else if word {
                prev_word_boundary(&chars, old)
            } else {
                old.saturating_sub(1)
            }
        }
        CursorMove::Right { word } => {
            if !extend && anchor.is_some() && old == start {
                end
            } else if word {
                next_word_boundary(&chars, old)
            } else {
                (old + 1).min(len)
            }
        }
        CursorMove::Home => 0,
        CursorMove::End => len,
    };
    if extend {
        let anchor_pos = anchor.unwrap_or(old);
        *cursor = target.min(len);
        *anchor = (*cursor != anchor_pos).then_some(anchor_pos.min(len));
    } else {
        *cursor = target.min(len);
        *anchor = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_and_unicode_editing() {
        let mut value = String::from("héllo");
        let mut cursor = 5;
        let mut anchor = None;
        assert!(backspace(&mut value, &mut cursor, &mut anchor, false));
        assert_eq!(value, "héll");
        assert_eq!(cursor, 4);

        assert!(insert_text(&mut value, &mut cursor, &mut anchor, "é"));
        assert_eq!(value, "héllé");
        assert_eq!(cursor, 5);

        // Replace a reversed selection spanning multi-byte chars.
        cursor = 2;
        anchor = Some(5);
        assert!(insert_text(&mut value, &mut cursor, &mut anchor, "x"));
        assert_eq!(value, "héx");
        assert_eq!(cursor, 3);
        assert_eq!(anchor, None);
    }

    #[test]
    fn word_and_cursor_motion() {
        let value = "foo bar-baz";
        let mut cursor = 11;
        let mut anchor = None;
        move_cursor(value, &mut cursor, &mut anchor, CursorMove::Left { word: true }, false);
        assert_eq!(cursor, 8);
        move_cursor(value, &mut cursor, &mut anchor, CursorMove::Left { word: true }, false);
        assert_eq!(cursor, 4);
        // Shift-selection and collapse.
        move_cursor(value, &mut cursor, &mut anchor, CursorMove::Right { word: true }, true);
        assert_eq!(anchor, Some(4));
        assert_eq!(cursor, 7);
        assert_eq!(selection(value.len(), cursor, anchor), Some((4, 7)));
        move_cursor(value, &mut cursor, &mut anchor, CursorMove::Left { word: false }, false);
        assert_eq!(cursor, 4);
        assert_eq!(anchor, None);

        let mut cursor = 11;
        let mut anchor = None;
        let mut mutable = value.to_string();
        assert!(backspace(&mut mutable, &mut cursor, &mut anchor, true));
        assert_eq!(mutable, "foo bar-");
        assert!(backspace(&mut mutable, &mut cursor, &mut anchor, true));
        assert_eq!(mutable, "foo ");
        move_cursor(&mutable, &mut cursor, &mut anchor, CursorMove::Home, false);
        assert_eq!(cursor, 0);
        move_cursor(&mutable, &mut cursor, &mut anchor, CursorMove::Right { word: true }, true);
        assert_eq!(cursor, 3);
        assert_eq!(anchor, Some(0));
    }

    #[test]
    fn forward_delete_and_select_all() {
        let mut value = String::from("alpha beta");
        let mut cursor = 0;
        let mut anchor = None;
        select_all(&value, &mut cursor, &mut anchor);
        assert_eq!(anchor, Some(0));
        assert!(delete_forward(&mut value, &mut cursor, &mut anchor, false));
        assert_eq!(value, "");
        assert_eq!(cursor, 0);
        assert_eq!(anchor, None);

        let mut value = String::from("alpha beta");
        let mut cursor = 6;
        let mut anchor = None;
        assert!(delete_forward(&mut value, &mut cursor, &mut anchor, true));
        assert_eq!(value, "alpha ");
        let mut cursor = 2;
        let mut anchor = Some(0);
        assert_eq!(selection(3, cursor, anchor), Some((0, 2)));
        select_all("abc", &mut cursor, &mut anchor);
        assert_eq!(selection(3, cursor, anchor), Some((0, 3)));
    }
}
