//! Chunked rope: the text storage for `TextDocument`.
//!
//! Text is kept in bounded chunks (~8K chars) instead of one `String` per
//! line, so editing a 100 MB file touches one chunk plus a small prefix table
//! rather than shifting millions of line allocations. Every chunk caches its
//! char and newline counts; cumulative tables give O(log chunks) char lookups
//! and line lookups (plus a scan inside one chunk). Line extraction is
//! borrowed (`Cow::Borrowed`) when the line lies inside one chunk.
//!
//! Invariants:
//! - `chunks` is never empty; the only empty chunk is a rope of length 0.
//! - No chunk exceeds `CHUNK_MAX` chars after a mutation.
//! - `char_prefix[c]` is the char offset of chunk `c`; `char_prefix.len() ==
//!   chunks.len() + 1`. `line_prefix[c]` is the number of `\n` before chunk `c`.
//! - Lines are split on `\n`; `line_count() == newline_count + 1`, so text
//!   ending in `\n` has a final empty line.

use std::borrow::Cow;
use std::fmt;

/// Target chunk size in characters. Rebalancing merges below this and splits
/// above `CHUNK_MAX`.
pub const CHUNK_TARGET: usize = 8 * 1024;
pub const CHUNK_MAX: usize = 16 * 1024;

#[derive(Clone)]
struct Chunk {
    text: String,
    chars: usize,
    newlines: usize,
}

impl Chunk {
    fn new(text: String) -> Self {
        let chars = text.chars().count();
        let newlines = text.as_bytes().iter().filter(|&&b| b == b'\n').count();
        Chunk {
            text,
            chars,
            newlines,
        }
    }

    fn refresh(&mut self) {
        self.chars = self.text.chars().count();
        self.newlines = self.text.as_bytes().iter().filter(|&&b| b == b'\n').count();
    }

    fn byte_of(&self, char_off: usize) -> usize {
        if char_off == 0 {
            return 0;
        }
        if char_off >= self.chars {
            return self.text.len();
        }
        self.text
            .char_indices()
            .nth(char_off)
            .map(|(b, _)| b)
            .unwrap_or(self.text.len())
    }
}

#[derive(Clone)]
pub struct Rope {
    chunks: Vec<Chunk>,
    char_prefix: Vec<usize>,
    line_prefix: Vec<usize>,
}

impl fmt::Debug for Rope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rope")
            .field("chars", &self.char_len())
            .field("lines", &self.line_count())
            .field("chunks", &self.chunks.len())
            .finish()
    }
}

impl Default for Rope {
    fn default() -> Self {
        Self::new()
    }
}

impl Rope {
    pub fn new() -> Self {
        Self::from_str("")
    }

    pub fn from_str(text: &str) -> Self {
        let mut chunks = Vec::new();
        if text.is_empty() {
            chunks.push(Chunk::new(String::new()));
        } else {
            for part in split_chunks(text) {
                chunks.push(Chunk::new(part));
            }
        }
        let mut rope = Rope {
            chunks,
            char_prefix: Vec::new(),
            line_prefix: Vec::new(),
        };
        rope.recompute_from(0);
        rope
    }

    /// Total characters (not bytes).
    pub fn char_len(&self) -> usize {
        *self.char_prefix.last().unwrap_or(&0)
    }

    pub fn is_empty(&self) -> bool {
        self.char_len() == 0
    }

    /// Number of lines: newline count + 1.
    pub fn line_count(&self) -> usize {
        self.line_prefix.last().copied().unwrap_or(0) + 1
    }

    pub fn newline_count(&self) -> usize {
        self.line_prefix.last().copied().unwrap_or(0)
    }

    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    pub fn chunks(&self) -> impl Iterator<Item = &str> {
        self.chunks.iter().map(|c| c.text.as_str())
    }

    fn recompute_from(&mut self, from: usize) {
        let n = self.chunks.len();
        let from = from.min(n);
        // Prefixes before `from` are still valid; recompute `from..=n`.
        if self.char_prefix.len() != n + 1 {
            self.char_prefix.resize(n + 1, 0);
            self.line_prefix.resize(n + 1, 0);
        }
        if from > 0 {
            // Ensure the base at `from` is set from the previous chunk.
            self.char_prefix[from] = self.char_prefix[from - 1] + self.chunks[from - 1].chars;
            self.line_prefix[from] = self.line_prefix[from - 1] + self.chunks[from - 1].newlines;
        } else {
            self.char_prefix[0] = 0;
            self.line_prefix[0] = 0;
        }
        for i in from..n {
            self.char_prefix[i + 1] = self.char_prefix[i] + self.chunks[i].chars;
            self.line_prefix[i + 1] = self.line_prefix[i] + self.chunks[i].newlines;
        }
    }

    /// Chunk index and char offset within it for a global char offset in
    /// `0..=char_len()`.
    fn locate(&self, at: usize) -> (usize, usize) {
        let at = at.min(self.char_len());
        // Largest c with char_prefix[c] <= at.
        let c = self
            .char_prefix
            .partition_point(|&p| p <= at)
            .saturating_sub(1)
            .min(self.chunks.len() - 1);
        (c, at - self.char_prefix[c])
    }

    /// Character offset of the start of `line` (clamped to the last line).
    pub fn line_start(&self, line: usize) -> usize {
        if line == 0 {
            return 0;
        }
        let total_lines = self.line_count();
        if line >= total_lines {
            return self.char_len();
        }
        // Line `line` starts after newline index `line - 1`.
        let newline_idx = line - 1;
        let c = self
            .line_prefix
            .partition_point(|&p| p <= newline_idx)
            .saturating_sub(1)
            .min(self.chunks.len() - 1);
        let k = newline_idx - self.line_prefix[c];
        let chunk = &self.chunks[c];
        let mut seen = 0usize;
        let mut chars = 0usize;
        for ch in chunk.text.chars() {
            chars += 1;
            if ch == '\n' {
                if seen == k {
                    return self.char_prefix[c] + chars;
                }
                seen += 1;
            }
        }
        // The newline is guaranteed to be in this chunk by line_prefix.
        self.char_prefix[c] + chunk.chars
    }

    /// Exclusive char offset of the end of `line`, excluding its newline.
    pub fn line_end(&self, line: usize) -> usize {
        if line + 1 < self.line_count() {
            self.line_start(line + 1).saturating_sub(1)
        } else {
            self.char_len()
        }
    }

    pub fn line_len(&self, line: usize) -> usize {
        if line >= self.line_count() {
            return 0;
        }
        self.line_end(line).saturating_sub(self.line_start(line))
    }

    /// The text of `line` without its newline. Borrowed when it fits in one
    /// chunk.
    pub fn line(&self, line: usize) -> Cow<'_, str> {
        if line >= self.line_count() {
            return Cow::Borrowed("");
        }
        let start = self.line_start(line);
        let end = self.line_end(line);
        if start == end {
            return Cow::Borrowed("");
        }
        let (ci, off) = self.locate(start);
        let first = &self.chunks[ci];
        let end_of_chunk = self.char_prefix[ci] + first.chars;
        if end <= end_of_chunk {
            let b0 = first.byte_of(off);
            let b1 = first.byte_of(end - self.char_prefix[ci]);
            return Cow::Borrowed(&first.text[b0..b1]);
        }
        // Crosses a chunk boundary: collect the pieces.
        let mut out = String::with_capacity(end - start);
        let b0 = first.byte_of(off);
        out.push_str(&first.text[b0..]);
        let mut consumed = end_of_chunk;
        let mut c = ci + 1;
        while c < self.chunks.len() && consumed < end {
            let take = (end - consumed).min(self.chunks[c].chars);
            let b1 = self.chunks[c].byte_of(take);
            out.push_str(&self.chunks[c].text[..b1]);
            consumed += take;
            c += 1;
        }
        Cow::Owned(out)
    }

    /// Slice `[start, end)` by char offsets, clamped.
    pub fn slice(&self, start: usize, end: usize) -> String {
        let total = self.char_len();
        let start = start.min(total);
        let end = end.min(total).max(start);
        if start == end {
            return String::new();
        }
        let (ci, oi) = self.locate(start);
        let (cj, oj) = self.locate(end);
        let mut out = String::with_capacity((end - start).min(1 << 20));
        if ci == cj {
            let chunk = &self.chunks[ci];
            out.push_str(&chunk.text[chunk.byte_of(oi)..chunk.byte_of(oj)]);
            return out;
        }
        let first = &self.chunks[ci];
        out.push_str(&first.text[first.byte_of(oi)..]);
        for chunk in &self.chunks[ci + 1..cj] {
            out.push_str(&chunk.text);
        }
        let last = &self.chunks[cj];
        out.push_str(&last.text[..last.byte_of(oj)]);
        out
    }

    pub fn text(&self) -> String {
        let mut out = String::with_capacity(self.char_len());
        for chunk in &self.chunks {
            out.push_str(&chunk.text);
        }
        out
    }

    pub fn write_to(&self, mut w: impl std::io::Write) -> std::io::Result<()> {
        for chunk in &self.chunks {
            w.write_all(chunk.text.as_bytes())?;
        }
        Ok(())
    }

    pub fn insert(&mut self, at: usize, text: &str) {
        if text.is_empty() {
            return;
        }
        let at = at.min(self.char_len());
        let (ci, off) = self.locate(at);
        let add_chars = text.chars().count();
        if self.chunks[ci].chars + add_chars <= CHUNK_MAX {
            let chunk = &mut self.chunks[ci];
            let byte = chunk.byte_of(off);
            chunk.text.insert_str(byte, text);
            chunk.chars += add_chars;
            chunk.newlines += text.as_bytes().iter().filter(|&&b| b == b'\n').count();
            self.recompute_from(ci);
            return;
        }
        // Split the target chunk around the insertion point.
        let (left, right) = {
            let chunk = &self.chunks[ci];
            let byte = chunk.byte_of(off);
            (
                chunk.text[..byte].to_string(),
                chunk.text[byte..].to_string(),
            )
        };
        let mut replacement: Vec<Chunk> = Vec::new();
        if !left.is_empty() {
            replacement.push(Chunk::new(left));
        }
        for part in split_chunks(text) {
            replacement.push(Chunk::new(part));
        }
        if !right.is_empty() {
            replacement.push(Chunk::new(right));
        }
        if replacement.is_empty() {
            replacement.push(Chunk::new(String::new()));
        }
        self.chunks.splice(ci..=ci, replacement);
        self.normalize_from(ci);
    }

    pub fn remove(&mut self, start: usize, end: usize) {
        let total = self.char_len();
        let start = start.min(total);
        let end = end.min(total);
        if start >= end {
            return;
        }
        let (ci, oi) = self.locate(start);
        let (cj, oj) = self.locate(end);
        if ci == cj {
            let chunk = &mut self.chunks[ci];
            let b0 = chunk.byte_of(oi);
            let b1 = chunk.byte_of(oj);
            chunk.text.replace_range(b0..b1, "");
            chunk.refresh();
            self.normalize_from(ci);
            return;
        }
        // Text after the removed range inside the last chunk.
        let tail = {
            let last = &self.chunks[cj];
            if oj >= last.chars {
                String::new()
            } else {
                last.text[last.byte_of(oj)..].to_string()
            }
        };
        // Truncate the first chunk to `oi`.
        {
            let first = &mut self.chunks[ci];
            let b = first.byte_of(oi);
            first.text.truncate(b);
            first.refresh();
        }
        // Drop chunks ci+1..=cj, then re-insert the tail after the first chunk.
        self.chunks.drain(ci + 1..=cj);
        if self.chunks[ci].chars == 0 && tail.is_empty() {
            self.chunks.remove(ci);
        } else if self.chunks[ci].chars == 0 {
            // First chunk fully removed: it becomes the tail's chunk.
            self.chunks[ci] = Chunk::new(tail);
        } else if !tail.is_empty() {
            let with_tail = self.chunks[ci].chars + tail.chars().count();
            if with_tail <= CHUNK_MAX {
                let chunk = &mut self.chunks[ci];
                chunk.text.push_str(&tail);
                chunk.refresh();
            } else {
                self.chunks.insert(ci + 1, Chunk::new(tail));
            }
        }
        if self.chunks.is_empty() {
            self.chunks.push(Chunk::new(String::new()));
        }
        self.normalize_from(ci.min(self.chunks.len() - 1));
    }

    pub fn replace(&mut self, start: usize, end: usize, text: &str) {
        let total = self.char_len();
        let start = start.min(total);
        let end = end.min(total).max(start);
        self.remove(start, end);
        self.insert(start, text);
    }

    /// Merge small neighbours and split oversized chunks around `idx`, then
    /// refresh the prefix tables.
    fn normalize_from(&mut self, idx: usize) {
        if self.chunks.is_empty() {
            self.chunks.push(Chunk::new(String::new()));
        }
        let mut i = idx.min(self.chunks.len().saturating_sub(1));
        while i > 0
            && self.chunks[i - 1].chars + self.chunks[i].chars <= CHUNK_TARGET
        {
            i -= 1;
        }
        // Merge forwards.
        let mut j = i;
        while j + 1 < self.chunks.len() {
            if self.chunks[j].chars + self.chunks[j + 1].chars <= CHUNK_TARGET {
                let next = self.chunks.remove(j + 1);
                let cur = &mut self.chunks[j];
                cur.text.push_str(&next.text);
                cur.chars += next.chars;
                cur.newlines += next.newlines;
            } else {
                j += 1;
            }
        }
        // Split anything oversized.
        let mut k = i;
        while k < self.chunks.len() {
            if self.chunks[k].chars > CHUNK_MAX {
                let text = std::mem::take(&mut self.chunks[k].text);
                self.chunks[k].refresh();
                // Replace the (now empty) chunk with bounded pieces.
                let pieces: Vec<Chunk> = split_chunks(&text).into_iter().map(Chunk::new).collect();
                let count = pieces.len();
                self.chunks.splice(k..=k, pieces);
                k += count.max(1);
            } else {
                k += 1;
            }
        }
        if self.chunks.is_empty() {
            self.chunks.push(Chunk::new(String::new()));
        }
        self.recompute_from(i);
    }

    /// Visit each line without its newline, in order. Stops early when `f`
    /// returns false. `f` receives the 0-based line number.
    pub fn for_each_line_while(&self, mut f: impl FnMut(usize, &str) -> bool) {
        let mut pending = String::new();
        let mut line_no = 0usize;
        for chunk in &self.chunks {
            let mut rest = chunk.text.as_str();
            if !pending.is_empty() {
                if let Some(pos) = rest.find('\n') {
                    pending.push_str(&rest[..pos]);
                    if !f(line_no, &pending) {
                        return;
                    }
                    line_no += 1;
                    pending.clear();
                    rest = &rest[pos + 1..];
                } else {
                    pending.push_str(rest);
                    continue;
                }
            }
            while let Some(pos) = rest.find('\n') {
                if !f(line_no, &rest[..pos]) {
                    return;
                }
                line_no += 1;
                rest = &rest[pos + 1..];
            }
            if !rest.is_empty() {
                pending.push_str(rest);
            }
        }
        // Final line; an empty rope or text ending in '\n' yields "".
        let _ = f(line_no, &pending);
    }

    pub fn for_each_line(&self, mut f: impl FnMut(usize, &str)) {
        self.for_each_line_while(|i, line| {
            f(i, line);
            true
        });
    }

    /// Visit all chunks.
    pub fn for_each_chunk(&self, mut f: impl FnMut(&str)) {
        for chunk in &self.chunks {
            f(&chunk.text);
        }
    }

    pub fn chunk_debug(&self) -> Vec<usize> {
        self.chunks.iter().map(|c| c.chars).collect()
    }
}

/// Split text into pieces of at most `CHUNK_TARGET` chars, preferring to cut
/// after a newline in the second half of a piece so lines often stay whole.
fn split_chunks(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while rest.chars().count() > CHUNK_TARGET {
        // Find the byte/char boundary at CHUNK_TARGET chars.
        let mut cut_chars = CHUNK_TARGET;
        let mut last_nl: Option<(usize, usize)> = None; // (char index after newline, byte)
        let mut chars_seen = 0usize;
        for (b, ch) in rest.char_indices() {
            chars_seen += 1;
            if ch == '\n' {
                let next_char = chars_seen;
                if next_char * 2 >= CHUNK_TARGET && next_char <= CHUNK_TARGET {
                    last_nl = Some((next_char, b + 1));
                }
            }
            if chars_seen == CHUNK_TARGET {
                break;
            }
        }
        let cut_byte = match last_nl {
            Some((_, b)) => {
                cut_chars = last_nl.unwrap().0;
                b
            }
            None => rest
                .char_indices()
                .nth(CHUNK_TARGET)
                .map(|(b, _)| b)
                .unwrap_or(rest.len()),
        };
        let (head, tail) = rest.split_at(cut_byte);
        out.push(head.to_string());
        rest = tail;
        let _ = cut_chars;
    }
    if !rest.is_empty() {
        out.push(rest.to_string());
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rope(text: &str) -> Rope {
        Rope::from_str(text)
    }

    fn check_invariants(r: &Rope) {
        assert_eq!(r.char_prefix.len(), r.chunks.len() + 1);
        assert_eq!(r.line_prefix.len(), r.chunks.len() + 1);
        let mut chars = 0usize;
        let mut lines = 0usize;
        for (i, c) in r.chunks.iter().enumerate() {
            assert_eq!(r.char_prefix[i], chars);
            assert_eq!(r.line_prefix[i], lines);
            assert_eq!(c.chars, c.text.chars().count());
            assert_eq!(c.newlines, c.text.as_bytes().iter().filter(|&&b| b == b'\n').count());
            assert!(c.chars <= CHUNK_MAX, "chunk {i} has {} chars", c.chars);
            if r.chunks.len() > 1 {
                assert!(c.chars > 0, "empty chunk {i} in multi-chunk rope");
            }
            chars += c.chars;
            lines += c.newlines;
        }
        assert_eq!(r.char_prefix[r.chunks.len()], chars);
        assert_eq!(r.line_prefix[r.chunks.len()], lines);
    }

    #[test]
    fn empty_and_single_line() {
        let r = rope("");
        check_invariants(&r);
        assert_eq!(r.line_count(), 1);
        assert_eq!(r.line(0), "");
        assert_eq!(r.line_len(0), 0);
        assert_eq!(r.text(), "");
        let r = rope("hello");
        check_invariants(&r);
        assert_eq!(r.line_count(), 1);
        assert_eq!(r.line(0), "hello");
        assert_eq!(r.line_len(0), 5);
    }

    #[test]
    fn trailing_newline_is_an_empty_last_line() {
        let r = rope("a\nb\n");
        check_invariants(&r);
        assert_eq!(r.line_count(), 3);
        assert_eq!(r.line(0), "a");
        assert_eq!(r.line(1), "b");
        assert_eq!(r.line(2), "");
        assert_eq!(r.line_start(0), 0);
        assert_eq!(r.line_start(1), 2);
        assert_eq!(r.line_start(2), 4);
        assert_eq!(r.line_start(3), 4);
        assert_eq!(r.line_len(2), 0);
    }

    #[test]
    fn multiline_blank_lines() {
        let text = "\n\na\n\n";
        let r = rope(text);
        check_invariants(&r);
        let lines: Vec<String> = (0..r.line_count()).map(|i| r.line(i).into_owned()).collect();
        assert_eq!(lines, vec!["", "", "a", "", ""]);
        assert_eq!(r.line_count(), text.split('\n').count());
    }

    #[test]
    fn unicode_char_offsets() {
        let r = rope("héllo\nwörld\n");
        check_invariants(&r);
        assert_eq!(r.line(0), "héllo");
        assert_eq!(r.line_len(0), 5);
        assert_eq!(r.line(1), "wörld");
        assert_eq!(r.slice(1, 4), "éll");
        assert_eq!(r.line_start(1), 6);
    }

    #[test]
    fn insert_and_remove_inside_chunk() {
        let mut r = rope("hello world");
        r.insert(5, ",");
        assert_eq!(r.text(), "hello, world");
        r.insert(0, ">> ");
        assert_eq!(r.text(), ">> hello, world");
        r.insert(r.char_len(), "!");
        assert_eq!(r.text(), ">> hello, world!");
        r.remove(0, 3);
        assert_eq!(r.text(), "hello, world!");
        check_invariants(&r);
        // Remove across lines.
        let mut r = rope("one\ntwo\nthree");
        r.remove(2, 8); // "e\ntwo\n"
        assert_eq!(r.text(), "onthree");
        check_invariants(&r);
    }

    #[test]
    fn edit_tracks_prefixes() {
        let mut r = rope("abc\ndef\nghi");
        r.replace(4, 7, "XY\nZ");
        assert_eq!(r.text(), "abc\nXY\nZ\nghi");
        assert_eq!(r.line_count(), 4);
        assert_eq!(r.line(1), "XY");
        assert_eq!(r.line(2), "Z");
        assert_eq!(r.line(3), "ghi");
        check_invariants(&r);
    }

    #[test]
    fn large_edits_split_and_merge_chunks() {
        let text = "x".repeat(CHUNK_TARGET * 3 + 17);
        let mut r = rope(&text);
        check_invariants(&r);
        assert!(r.chunk_count() >= 3);
        assert_eq!(r.line(0).len(), text.len());
        r.insert(10, &"y".repeat(CHUNK_MAX + 5));
        assert_eq!(r.char_len(), text.len() + CHUNK_MAX + 5);
        check_invariants(&r);
        // Delete most of it; small chunks must merge.
        r.remove(0, r.char_len() - 20);
        check_invariants(&r);
        assert_eq!(r.line(0).chars().count(), 20);
        assert_eq!(r.chunk_count(), 1);
    }

    #[test]
    fn long_lines_span_chunks() {
        let mut text = String::new();
        for i in 0..6000 {
            text.push_str(&format!("line {i} with some content\n"));
        }
        let mut r = rope(&text);
        r.insert(CHUNK_TARGET, "INSERTED");
        check_invariants(&r);
        let expected = {
            let mut t = text.clone();
            let byte = t.char_indices().nth(CHUNK_TARGET).unwrap().0;
            t.insert_str(byte, "INSERTED");
            t
        };
        assert_eq!(r.text(), expected);
        // Every line matches split('\n').
        let expected_lines: Vec<&str> = expected.split('\n').collect();
        assert_eq!(r.line_count(), expected_lines.len());
        r.for_each_line(|i, line| {
            assert_eq!(line, expected_lines[i], "line {i}");
        });
        let mut n = 0;
        for i in 0..r.line_count() {
            assert_eq!(r.line(i), expected_lines[i]);
            n += 1;
        }
        assert_eq!(n, expected_lines.len());
        assert_eq!(r.line(r.line_count() - 1), "");
        assert_eq!(r.line(r.line_count() + 5), "");
    }

    #[test]
    fn for_each_line_stops_early() {
        let r = rope("a\nb\nc\nd");
        let mut seen = Vec::new();
        r.for_each_line_while(|i, line| {
            seen.push((i, line.to_string()));
            i < 1
        });
        assert_eq!(seen, vec![(0, "a".to_string()), (1, "b".to_string())]);
    }

    #[test]
    fn huge_single_line_delete_middle() {
        let text = "a".repeat(CHUNK_MAX * 2 + 100);
        let mut r = rope(&text);
        r.remove(5, r.char_len() - 5);
        check_invariants(&r);
        assert_eq!(r.line_len(0), 10);
        assert_eq!(r.text(), "a".repeat(10));
    }

    #[test]
    fn random_edits_match_string() {
        // Deterministic LCG; compare against a plain String across many ops
        // including newlines and multi-byte chars.
        let alphabet: Vec<char> = "ab\ncd é\t".chars().collect();
        let mut seed: u64 = 0x9e3779b97f4a7c15;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        let mut model = String::new();
        let mut r = rope("");
        for _ in 0..400 {
            let total = model.chars().count();
            let a = if total == 0 { 0 } else { next() % (total + 1) };
            let span = (total - a).min(30);
            let b = if span == 0 { a } else { (a + 1 + next() % span).min(total) };
            if next() % 3 == 0 {
                // delete
                let bb = b.min(total);
                let ca = model.char_indices().nth(a).map(|(i, _)| i).unwrap_or(model.len());
                let cb = model.char_indices().nth(bb).map(|(i, _)| i).unwrap_or(model.len());
                model.replace_range(ca..cb, "");
                r.remove(a, bb);
            } else {
                let len = next() % 40;
                let ins: String = (0..len).map(|_| alphabet[next() % alphabet.len()]).collect();
                let ca = model.char_indices().nth(a).map(|(i, _)| i).unwrap_or(model.len());
                model.insert_str(ca, &ins);
                r.insert(a, &ins);
            }
            assert_eq!(r.text(), model);
            assert_eq!(r.line_count(), model.split('\n').count());
            check_invariants(&r);
        }
        let expected_lines: Vec<&str> = model.split('\n').collect();
        for (i, line) in expected_lines.iter().enumerate() {
            assert_eq!(r.line(i), *line, "line {i}");
        }
    }
}
