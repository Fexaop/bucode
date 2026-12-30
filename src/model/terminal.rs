//! Minimal VT100/xterm screen model for the integrated terminal.
//!
//! Handles printable text (including UTF-8 split across reads), CR/LF/BS/TAB,
//! scrollback, cursor movement and the common CSI sequences (CUP, ED, EL, SGR
//! colors incl. 256/truecolor, ICH/DCH/ECH, IL/DL, SU/SD, save/restore cursor)
//! plus OSC skipping. It is deliberately a screen grid, not a full VT emulator:
//! enough for shells, cargo/npm output, progress lines and colored prompts.

pub const MAX_SCROLLBACK: usize = 2000;

/// Maximum OSC payload forwarded to `vte`. With the `std` feature its raw OSC
/// buffer grows without bound, so oversized DCS/OSC-style output from a child
/// process could otherwise grow memory arbitrarily. Editing tools such as
/// title or color queries fit comfortably; excess payload is discarded while
/// terminators and following text are still processed.
const MAX_OSC_PAYLOAD: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FeedFilterState {
    /// Any parser state that cannot begin an OSC on `]` (Ground, CSI, DCS,
    /// SOS/PM/APC, Escape intermediates).
    Normal,
    /// Immediately after ESC; `]` enters an OSC string.
    Escape,
    /// Inside an OSC payload; only the first `MAX_OSC_PAYLOAD` bytes pass.
    Osc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TermColor {
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub fg: TermColor,
    pub bg: TermColor,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
}

impl Default for Cell {
    fn default() -> Self {
        Cell {
            ch: ' ',
            fg: TermColor::Default,
            bg: TermColor::Default,
            bold: false,
            italic: false,
            underline: false,
            inverse: false,
        }
    }
}

impl Cell {
    pub fn is_default_style(&self) -> bool {
        self.fg == TermColor::Default
            && self.bg == TermColor::Default
            && !self.bold
            && !self.italic
            && !self.underline
            && !self.inverse
    }
}

struct ReflowRow {
    cells: Vec<Cell>,
    wrapped: bool,
    cursor: Option<usize>,
    saved: Option<usize>,
}

pub struct TerminalModel {
    rows: usize,
    cols: usize,
    screen: Vec<Vec<Cell>>,
    scrollback: Vec<Vec<Cell>>,
    /// `screen_wrapped[i]`/`scrollback_wrapped[i]` is true when row `i` is a
    /// soft-wrapped continuation of the preceding row. Used to reflow lines
    /// when the PTY width changes without merging hard newlines.
    screen_wrapped: Vec<bool>,
    scrollback_wrapped: Vec<bool>,
    cursor_row: usize,
    cursor_col: usize,
    saved_cursor: (usize, usize),
    fg: TermColor,
    bg: TermColor,
    bold: bool,
    italic: bool,
    underline: bool,
    inverse: bool,
    responses: Vec<u8>,
    /// DECSET 2004 bracketed-paste mode.
    pub bracketed_paste: bool,
    parser: vte::Parser,
    filter_state: FeedFilterState,
    osc_payload_len: usize,
    /// Monotonic content revision used to invalidate cached search and
    /// render-side decorations without rescanning unchanged buffers.
    revision: u64,
}

/// One substring match in the combined scrollback+screen buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalSearchMatch {
    pub row: usize,
    pub start_col: usize,
    /// Exclusive end column.
    pub end_col: usize,
}

impl Clone for TerminalModel {
    fn clone(&self) -> Self {
        TerminalModel {
            rows: self.rows,
            cols: self.cols,
            screen: self.screen.clone(),
            scrollback: self.scrollback.clone(),
            screen_wrapped: self.screen_wrapped.clone(),
            scrollback_wrapped: self.scrollback_wrapped.clone(),
            cursor_row: self.cursor_row,
            cursor_col: self.cursor_col,
            saved_cursor: self.saved_cursor,
            fg: self.fg,
            bg: self.bg,
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
            inverse: self.inverse,
            responses: self.responses.clone(),
            bracketed_paste: self.bracketed_paste,
            parser: vte::Parser::new(),
            filter_state: FeedFilterState::Normal,
            osc_payload_len: 0,
            revision: self.revision,
        }
    }
}

impl std::fmt::Debug for TerminalModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalModel")
            .field("rows", &self.rows)
            .field("cols", &self.cols)
            .field("cursor_row", &self.cursor_row)
            .field("cursor_col", &self.cursor_col)
            .field("saved_cursor", &self.saved_cursor)
            .field("fg", &self.fg)
            .field("bg", &self.bg)
            .field("bold", &self.bold)
            .field("italic", &self.italic)
            .field("underline", &self.underline)
            .field("inverse", &self.inverse)
            .field("bracketed_paste", &self.bracketed_paste)
            .finish_non_exhaustive()
    }
}

impl TerminalModel {
    pub fn new(rows: usize, cols: usize) -> Self {
        let rows = rows.max(1);
        let cols = cols.max(1);
        TerminalModel {
            rows,
            cols,
            screen: vec![vec![Cell::default(); cols]; rows],
            scrollback: Vec::new(),
            screen_wrapped: vec![false; rows],
            scrollback_wrapped: Vec::new(),
            cursor_row: 0,
            cursor_col: 0,
            saved_cursor: (0, 0),
            fg: TermColor::Default,
            bg: TermColor::Default,
            bold: false,
            italic: false,
            underline: false,
            inverse: false,
            responses: Vec::new(),
            bracketed_paste: false,
            parser: vte::Parser::new(),
            filter_state: FeedFilterState::Normal,
            osc_payload_len: 0,
            revision: 0,
        }
    }

    /// Monotonic content revision; changes whenever the visible grid or
    /// scrollback changes.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Bytes that must be written back to the PTY (terminal query replies:
    /// device attributes, cursor position, window size, color queries).
    pub fn take_responses(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.responses)
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn cols(&self) -> usize {
        self.cols
    }

    pub fn cursor(&self) -> (usize, usize) {
        (self.cursor_row, self.cursor_col)
    }

    pub fn scrollback_len(&self) -> usize {
        self.scrollback.len()
    }

    pub fn screen(&self) -> &[Vec<Cell>] {
        &self.screen
    }

    pub fn scrollback(&self) -> &[Vec<Cell>] {
        &self.scrollback
    }

    /// Reset the screen (CSI 2J) and cursor (CSI H).
    pub fn clear(&mut self) {
        let blank = vec![Cell::default(); self.cols];
        for row in &mut self.screen {
            row.copy_from_slice(&blank);
        }
        self.screen_wrapped.fill(false);
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.revision = self.revision.wrapping_add(1);
    }

    /// Clear the screen and scrollback (`Clear Terminal`).
    pub fn clear_all(&mut self) {
        self.clear();
        self.scrollback.clear();
        self.scrollback_wrapped.clear();
        self.revision = self.revision.wrapping_add(1);
    }

    /// Row `idx` of the combined scrollback + screen buffer.
    pub fn row_at(&self, idx: usize) -> Option<&[Cell]> {
        if idx < self.scrollback.len() {
            self.scrollback.get(idx).map(Vec::as_slice)
        } else {
            self.screen
                .get(idx - self.scrollback.len())
                .map(Vec::as_slice)
        }
    }

    pub fn resize(&mut self, rows: usize, cols: usize) {
        let rows = rows.max(1);
        let cols = cols.max(1);
        if rows == self.rows && cols == self.cols {
            return;
        }
        self.revision = self.revision.wrapping_add(1);
        if cols != self.cols {
            self.reflow_resize(rows, cols);
            return;
        }
        let mut removed_rows = 0;
        if rows < self.screen.len() {
            removed_rows = self.screen.len() - rows;
            let removed: Vec<Vec<Cell>> = self.screen.drain(..removed_rows).collect();
            let removed_wrapped: Vec<bool> =
                self.screen_wrapped.drain(..removed_rows).collect();
            for (line, wrapped) in removed.into_iter().zip(removed_wrapped) {
                self.push_scrollback_row(line, wrapped);
            }
        } else if rows > self.screen.len() {
            let blank = vec![Cell::default(); self.cols];
            self.screen.resize_with(rows, || blank.clone());
            self.screen_wrapped.resize(rows, false);
        }
        self.rows = rows;
        // Dropping top rows moves remaining rows up; keep the cursor attached
        // to its row instead of only clamping the stale index.
        self.cursor_row = self
            .cursor_row
            .saturating_sub(removed_rows)
            .min(rows.saturating_sub(1));
        self.saved_cursor.0 = self
            .saved_cursor
            .0
            .saturating_sub(removed_rows)
            .min(rows.saturating_sub(1));
        self.saved_cursor.1 = self.saved_cursor.1.min(cols.saturating_sub(1));
    }

    /// Re-wrap soft-wrapped rows for a new column count. Hard newlines stay
    /// hard line breaks; scrollback+screen are processed newest-first and
    /// bounded to `MAX_SCROLLBACK + rows`, so shrinking a very wide terminal
    /// drops old history instead of allocating unbounded rows.
    fn reflow_resize(&mut self, rows: usize, cols: usize) {
        let old_screen = std::mem::take(&mut self.screen);
        let old_scrollback = std::mem::take(&mut self.scrollback);
        let old_screen_wrapped = std::mem::take(&mut self.screen_wrapped);
        let old_scrollback_wrapped = std::mem::take(&mut self.scrollback_wrapped);
        let sb_len = old_scrollback.len();
        let old_total = sb_len + old_screen.len();
        let old_cols = self.cols;
        let cursor_col = self.cursor_col.min(old_cols);
        let saved_col = self.saved_cursor.1.min(old_cols);
        let cursor_combined = sb_len + self.cursor_row.min(old_screen.len().saturating_sub(1));
        let saved_combined = sb_len + self.saved_cursor.0.min(old_screen.len().saturating_sub(1));
        let row_ref = |idx: usize| -> &[Cell] {
            if idx < sb_len {
                old_scrollback[idx].as_slice()
            } else {
                old_screen[idx - sb_len].as_slice()
            }
        };
        let row_wrapped = |idx: usize| -> bool {
            if idx < sb_len {
                old_scrollback_wrapped.get(idx).copied().unwrap_or(false)
            } else {
                old_screen_wrapped
                    .get(idx - sb_len)
                    .copied()
                    .unwrap_or(false)
            }
        };
        let max_out = MAX_SCROLLBACK + rows;
        // Trailing blank screen rows are filler, not content. Reflowing them
        // as hard lines would push a growing wrapped line into scrollback even
        // when the new grid still has room for it; padding restores them.
        let mut content_end = old_total;
        while content_end > sb_len {
            let idx = content_end - 1;
            if idx == cursor_combined
                || idx == saved_combined
                || row_wrapped(idx)
                || row_ref(idx)
                    .iter()
                    .any(|c| c.ch != ' ' || !c.is_default_style())
            {
                break;
            }
            content_end -= 1;
        }
        let mut out: std::collections::VecDeque<ReflowRow> = std::collections::VecDeque::new();
        let mut end = content_end;
        while end > 0 && out.len() < max_out {
            let mut start = end - 1;
            while start > 0 && row_wrapped(start) {
                start -= 1;
            }
            let line_row_count = end - start;
            let mut cells = Vec::with_capacity(line_row_count.saturating_mul(old_cols));
            for idx in start..end {
                cells.extend_from_slice(row_ref(idx));
            }
            let cursor_offset = (cursor_combined >= start && cursor_combined < end)
                .then(|| (cursor_combined - start) * old_cols + cursor_col);
            let saved_offset = (saved_combined >= start && saved_combined < end)
                .then(|| (saved_combined - start) * old_cols + saved_col);
            // Trim padding blanks from the logical line, keeping columns that
            // hold the cursor (or saved cursor) even when those cells are blank.
            let mut keep = cells.len();
            while keep > 0 && cells[keep - 1].ch == ' ' && cells[keep - 1].is_default_style() {
                keep -= 1;
            }
            let min_keep = cursor_offset.unwrap_or(0).max(saved_offset.unwrap_or(0));
            let content_len = keep.max(min_keep);
            cells.truncate(content_len);
            if cells.len() < content_len {
                cells.resize(content_len, Cell::default());
            }
            let chunks = if content_len == 0 {
                1
            } else {
                content_len.div_ceil(cols)
            };
            let locate = |offset: usize| -> (usize, usize) {
                if content_len == 0 {
                    return (0, 0);
                }
                if offset >= content_len {
                    let last = (content_len - 1) / cols;
                    // Keep the pending-wrap column (`cols`) so a subsequent
                    // reflow widens back to the original logical line instead
                    // of shifting the cursor one cell left.
                    let col = (content_len - 1) % cols + 1;
                    (last, col)
                } else {
                    (offset / cols, offset % cols)
                }
            };
            let cursor_pos = cursor_offset.map(locate);
            let saved_pos = saved_offset.map(locate);
            for k in (0..chunks).rev() {
                let from = k * cols;
                let to = (from + cols).min(content_len);
                let mut line = Vec::with_capacity(cols);
                if from < to {
                    line.extend_from_slice(&cells[from..to]);
                }
                if line.len() < cols {
                    line.resize(cols, Cell::default());
                }
                let mut out_row = ReflowRow {
                    cells: line,
                    wrapped: k > 0,
                    cursor: None,
                    saved: None,
                };
                if let Some((row, col)) = cursor_pos {
                    if row == k {
                        out_row.cursor = Some(col);
                    }
                }
                if let Some((row, col)) = saved_pos {
                    if row == k {
                        out_row.saved = Some(col);
                    }
                }
                out.push_front(out_row);
            }
            end = start;
        }
        while out.len() > max_out {
            out.pop_front();
        }
        while out.len() < rows {
            out.push_back(ReflowRow {
                cells: vec![Cell::default(); cols],
                wrapped: false,
                cursor: None,
                saved: None,
            });
        }
        let sb_count = out.len().saturating_sub(rows);
        let mut new_scrollback = Vec::with_capacity(sb_count);
        let mut new_scrollback_wrapped = Vec::with_capacity(sb_count);
        let mut new_screen = Vec::with_capacity(rows);
        let mut new_screen_wrapped = Vec::with_capacity(rows);
        let mut new_cursor = (self.cursor_row.min(rows - 1), self.cursor_col.min(cols - 1));
        let mut new_saved = (
            self.saved_cursor.0.min(rows - 1),
            self.saved_cursor.1.min(cols - 1),
        );
        for (idx, row) in out.into_iter().enumerate() {
            if let Some(col) = row.cursor {
                new_cursor = (idx.saturating_sub(sb_count).min(rows - 1), col.min(cols));
            }
            if let Some(col) = row.saved {
                new_saved = (idx.saturating_sub(sb_count).min(rows - 1), col.min(cols));
            }
            if idx < sb_count {
                new_scrollback.push(row.cells);
                new_scrollback_wrapped.push(row.wrapped);
            } else {
                new_screen.push(row.cells);
                new_screen_wrapped.push(row.wrapped);
            }
        }
        self.scrollback = new_scrollback;
        self.scrollback_wrapped = new_scrollback_wrapped;
        self.screen = new_screen;
        self.screen_wrapped = new_screen_wrapped;
        self.rows = rows;
        self.cols = cols;
        self.cursor_row = new_cursor.0;
        self.cursor_col = new_cursor.1;
        self.saved_cursor = new_saved;
    }

    fn push_scrollback_row(&mut self, line: Vec<Cell>, wrapped: bool) {
        self.scrollback.push(line);
        self.scrollback_wrapped.push(wrapped);
        if self.scrollback.len() > MAX_SCROLLBACK {
            let drop = self.scrollback.len() - MAX_SCROLLBACK;
            self.scrollback.drain(..drop);
            self.scrollback_wrapped.drain(..drop);
        }
    }

    /// Feed raw bytes from the PTY.
    pub fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.revision = self.revision.wrapping_add(1);
        // Move the parser out so `self` can be borrowed as the `Perform`
        // implementation while the parser advances. This is a cheap struct
        // move with no allocation.
        let mut parser = std::mem::take(&mut self.parser);
        let mut i = 0;
        while i < bytes.len() {
            match self.filter_state {
                FeedFilterState::Normal => {
                    let rest = &bytes[i..];
                    let run = memchr::memchr(0x1b, rest).unwrap_or(rest.len());
                    if run > 0 {
                        parser.advance(self, &rest[..run]);
                        i += run;
                    }
                    if i < bytes.len() {
                        self.filter_state = FeedFilterState::Escape;
                        parser.advance(self, &bytes[i..i + 1]);
                        i += 1;
                    }
                }
                FeedFilterState::Escape => {
                    let b = bytes[i];
                    // Mirror `vte`'s Escape-state transitions for the bytes
                    // that can matter for entering an OSC.
                    self.filter_state = match b {
                        0x5d => {
                            self.osc_payload_len = 0;
                            FeedFilterState::Osc
                        }
                        0x18 | 0x1a => FeedFilterState::Normal,
                        0x1b | 0x7f..=0xff => FeedFilterState::Escape,
                        0x00..=0x17 | 0x19 | 0x1c..=0x1f => FeedFilterState::Escape,
                        _ => FeedFilterState::Normal,
                    };
                    parser.advance(self, &bytes[i..i + 1]);
                    i += 1;
                }
                FeedFilterState::Osc => {
                    let b = bytes[i];
                    match b {
                        0x07 | 0x18 | 0x1a => {
                            self.filter_state = FeedFilterState::Normal;
                            parser.advance(self, &bytes[i..i + 1]);
                            i += 1;
                        }
                        0x1b => {
                            self.filter_state = FeedFilterState::Escape;
                            parser.advance(self, &bytes[i..i + 1]);
                            i += 1;
                        }
                        _ => {
                            let budget = MAX_OSC_PAYLOAD.saturating_sub(self.osc_payload_len);
                            if budget == 0 {
                                // Swallow payload bytes beyond the cap.
                                i += 1;
                            } else {
                                let rest = &bytes[i..];
                                let max_run = budget.min(rest.len());
                                let mut run = 0;
                                while run < max_run {
                                    if matches!(rest[run], 0x07 | 0x18 | 0x1a | 0x1b) {
                                        break;
                                    }
                                    run += 1;
                                }
                                if run > 0 {
                                    parser.advance(self, &rest[..run]);
                                    self.osc_payload_len += run;
                                    i += run;
                                }
                            }
                        }
                    }
                }
            }
        }
        self.parser = parser;
    }

    /// Answer terminal queries (OSC 10/11/12 color queries) so interactive
    /// shells such as fish do not stall waiting for a reply.
    fn finish_osc(&mut self, params: &[&[u8]]) {
        if params.len() < 2 || params[1] != b"?" {
            return;
        }
        let (code, color) = match params[0] {
            b"10" => ("10", "rgb:cccc/cccc/cccc"),
            b"11" => ("11", "rgb:1f1f/1f1f/1f1f"),
            b"12" => ("12", "rgb:aeae/afaf/adad"),
            _ => return,
        };
        self.responses
            .extend_from_slice(format!("\x1b]{code};{color}\x1b\\").as_bytes());
    }

    fn control(&mut self, b: u8) {
        match b {
            b'\r' => self.cursor_col = 0,
            b'\n' | 0x0b | 0x0c => self.linefeed(),
            b'\x08' => {
                if self.cursor_col > 0 {
                    self.cursor_col -= 1;
                }
            }
            b'\t' => {
                let next = (self.cursor_col / 8 + 1) * 8;
                self.cursor_col = next.min(self.cols.saturating_sub(1));
            }
            _ => {}
        }
    }

    fn current_cell(&self, ch: char) -> Cell {
        Cell {
            ch,
            fg: self.fg,
            bg: self.bg,
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
            inverse: self.inverse,
        }
    }

    fn put_char(&mut self, ch: char) {
        if self.cursor_col >= self.cols {
            self.cursor_col = 0;
            self.linefeed();
            if let Some(wrapped) = self.screen_wrapped.get_mut(self.cursor_row) {
                *wrapped = true;
            }
        }
        let cell = self.current_cell(ch);
        self.screen[self.cursor_row][self.cursor_col] = cell;
        self.cursor_col += 1;
    }

    fn linefeed(&mut self) {
        if self.cursor_row + 1 >= self.rows {
            self.scroll_up(1);
        } else {
            self.cursor_row += 1;
        }
    }

    fn blank_row(&self) -> Vec<Cell> {
        vec![Cell::default(); self.cols]
    }

    fn scroll_up(&mut self, n: usize) {
        let n = n.min(self.rows);
        for _ in 0..n {
            let line = self.screen.remove(0);
            let wrapped = if self.screen_wrapped.is_empty() {
                false
            } else {
                self.screen_wrapped.remove(0)
            };
            self.push_scrollback_row(line, wrapped);
            let blank = self.blank_row();
            self.screen.push(blank);
            if self.screen_wrapped.len() < self.screen.len() {
                self.screen_wrapped.push(false);
            }
        }
    }

    fn scroll_down(&mut self, n: usize) {
        let n = n.min(self.rows);
        for _ in 0..n {
            self.screen.pop();
            if !self.screen_wrapped.is_empty() {
                self.screen_wrapped.pop();
            }
            let blank = self.blank_row();
            self.screen.insert(0, blank);
            if self.screen_wrapped.len() < self.screen.len() {
                self.screen_wrapped.insert(0, false);
            }
        }
    }

    fn erase_line(&mut self, mode: usize) {
        let blank = Cell::default();
        let row = &mut self.screen[self.cursor_row];
        match mode {
            0 => {
                let start = self.cursor_col.min(self.cols);
                for cell in &mut row[start..] {
                    *cell = blank;
                }
                if start == 0 {
                    self.screen_wrapped[self.cursor_row] = false;
                }
            }
            1 => {
                let end = (self.cursor_col + 1).min(self.cols);
                for cell in &mut row[..end] {
                    *cell = blank;
                }
                if end == self.cols {
                    self.screen_wrapped[self.cursor_row] = false;
                }
            }
            _ => {
                for cell in row.iter_mut() {
                    *cell = blank;
                }
                self.screen_wrapped[self.cursor_row] = false;
            }
        }
    }

    fn erase_display(&mut self, mode: usize) {
        match mode {
            0 => {
                self.erase_line(0);
                for r in self.cursor_row + 1..self.rows {
                    self.screen[r].fill(Cell::default());
                    self.screen_wrapped[r] = false;
                }
            }
            1 => {
                self.erase_line(1);
                for r in 0..self.cursor_row {
                    self.screen[r].fill(Cell::default());
                    self.screen_wrapped[r] = false;
                }
            }
            _ => {
                for r in 0..self.rows {
                    self.screen[r].fill(Cell::default());
                    self.screen_wrapped[r] = false;
                }
            }
        }
    }

    fn execute_csi(&mut self, params: &vte::Params, intermediates: &[u8], final_byte: char) {
        let prefix = intermediates
            .first()
            .copied()
            .filter(|b| matches!(b, b'?' | b'>' | b'!' | b'<'))
            .map(char::from);
        let private = prefix.is_some();
        // Primary parameters (ignoring colon subparameters) by index.
        let main = |idx: usize| -> u16 {
            params
                .iter()
                .nth(idx)
                .and_then(|param| param.first())
                .copied()
                .unwrap_or(0)
        };
        let n = |idx: usize, default: i64| -> usize {
            let v = main(idx) as i64;
            if v <= 0 { default.max(1) as usize } else { v as usize }
        };
        match final_byte {
            'm' if !private => self.sgr(params),
            'A' => self.cursor_row = self.cursor_row.saturating_sub(n(0, 1)),
            'B' => self.cursor_row = (self.cursor_row + n(0, 1)).min(self.rows - 1),
            'C' => self.cursor_col = (self.cursor_col + n(0, 1)).min(self.cols - 1),
            'D' => self.cursor_col = self.cursor_col.saturating_sub(n(0, 1)),
            'E' => {
                self.cursor_row = (self.cursor_row + n(0, 1)).min(self.rows - 1);
                self.cursor_col = 0;
            }
            'F' => {
                self.cursor_row = self.cursor_row.saturating_sub(n(0, 1));
                self.cursor_col = 0;
            }
            'G' | '`' => self.cursor_col = n(0, 1).saturating_sub(1).min(self.cols - 1),
            'd' => self.cursor_row = n(0, 1).saturating_sub(1).min(self.rows - 1),
            'H' | 'f' if !private => {
                let row = n(0, 1).saturating_sub(1).min(self.rows - 1);
                let col = n(1, 1).saturating_sub(1).min(self.cols - 1);
                self.cursor_row = row;
                self.cursor_col = col;
            }
            'J' if !private => self.erase_display(main(0) as usize),
            'K' if !private => self.erase_line(main(0) as usize),
            'X' => {
                let count = n(0, 1);
                let end = (self.cursor_col + count).min(self.cols);
                for cell in &mut self.screen[self.cursor_row][self.cursor_col..end] {
                    *cell = Cell::default();
                }
            }
            'P' => {
                let count = n(0, 1).min(self.cols);
                let row = &mut self.screen[self.cursor_row];
                let start = self.cursor_col.min(self.cols - 1);
                let end = (start + count).min(self.cols);
                for i in start..self.cols {
                    row[i] = if i + (end - start) < self.cols {
                        row[i + (end - start)]
                    } else {
                        Cell::default()
                    };
                }
            }
            '@' => {
                let count = n(0, 1).min(self.cols);
                let row = &mut self.screen[self.cursor_row];
                let start = self.cursor_col.min(self.cols - 1);
                let end = (start + count).min(self.cols);
                for i in (end..self.cols).rev() {
                    row[i] = row[i - (end - start)];
                }
                for cell in &mut row[start..end] {
                    *cell = Cell::default();
                }
            }
            'L' => {
                let count = n(0, 1).min(self.rows - self.cursor_row);
                for _ in 0..count {
                    self.screen.pop();
                    self.screen.insert(self.cursor_row, self.blank_row());
                    if self.screen_wrapped.len() == self.rows {
                        self.screen_wrapped.pop();
                        self.screen_wrapped.insert(self.cursor_row, false);
                    }
                }
            }
            'M' => {
                let count = n(0, 1).min(self.rows - self.cursor_row);
                for _ in 0..count {
                    self.screen.remove(self.cursor_row);
                    if self.screen_wrapped.len() == self.rows {
                        self.screen_wrapped.remove(self.cursor_row);
                    }
                    let blank = self.blank_row();
                    self.screen.push(blank);
                    if self.screen_wrapped.len() < self.screen.len() {
                        self.screen_wrapped.push(false);
                    }
                }
            }
            'S' if !private => self.scroll_up(n(0, 1)),
            'T' if !private => self.scroll_down(n(0, 1)),
            's' if !private => self.saved_cursor = (self.cursor_row, self.cursor_col),
            'u' if !private => {
                self.cursor_row = self.saved_cursor.0.min(self.rows - 1);
                self.cursor_col = self.saved_cursor.1.min(self.cols - 1);
            }
            'c' => match prefix {
                // Primary device attributes (DA1) — fish and other shells query
                // this during startup and block for up to 10 s without a reply.
                None => self
                    .responses
                    .extend_from_slice(b"\x1b[?62;1;2;6;9;15;18;21;22c"),
                Some('>') => self.responses.extend_from_slice(b"\x1b[>0;0;0c"),
                _ => {}
            },
            'n' => match (prefix, main(0)) {
                (None, 5) => self.responses.extend_from_slice(b"\x1b[0n"),
                (None, 6) => {
                    let reply = format!("\x1b[{};{}R", self.cursor_row + 1, self.cursor_col + 1);
                    self.responses.extend_from_slice(reply.as_bytes());
                }
                (Some('?'), 6) => {
                    let reply = format!("\x1b[?{};{}R", self.cursor_row + 1, self.cursor_col + 1);
                    self.responses.extend_from_slice(reply.as_bytes());
                }
                _ => {}
            },
            't' => match main(0) {
                18 => {
                    let reply = format!("\x1b[8;{};{}t", self.rows, self.cols);
                    self.responses.extend_from_slice(reply.as_bytes());
                }
                14 => {
                    let reply = format!("\x1b[4;{};{}t", self.rows * 16, self.cols * 8);
                    self.responses.extend_from_slice(reply.as_bytes());
                }
                _ => {}
            },
            'h' | 'l' if prefix == Some('?') => {
                if params
                    .iter()
                    .any(|param| param.first().copied().unwrap_or(0) == 2004)
                {
                    self.bracketed_paste = final_byte == 'h';
                }
            }
            'h' | 'l' | 'r' => {}
            _ => {}
        }
    }

    fn sgr(&mut self, params: &vte::Params) {
        if params.is_empty() {
            self.reset_sgr();
            return;
        }
        let mut iter = params.iter().peekable();
        while let Some(param) = iter.next() {
            let code = param.first().copied().unwrap_or(0);
            match code {
                0 => self.reset_sgr(),
                1 => self.bold = true,
                3 => self.italic = true,
                4 => {
                    // `4:0` disables underline; colon styles (4:1..5) are
                    // all represented by our single underline flag.
                    let style = param.get(1).copied().unwrap_or(1);
                    self.underline = style != 0;
                }
                7 => self.inverse = true,
                22 => self.bold = false,
                23 => self.italic = false,
                24 => self.underline = false,
                27 => self.inverse = false,
                30..=37 => self.fg = TermColor::Indexed((code - 30) as u8),
                39 => self.fg = TermColor::Default,
                40..=47 => self.bg = TermColor::Indexed((code - 40) as u8),
                49 => self.bg = TermColor::Default,
                90..=97 => self.fg = TermColor::Indexed((code - 90 + 8) as u8),
                100..=107 => self.bg = TermColor::Indexed((code - 100 + 8) as u8),
                38 | 48 => {
                    let is_fg = code == 38;
                    if param.len() > 1 {
                        // Colon-separated forms: `38:5:N` and
                        // `38:2:colorspace:R:G:B` (colorspace may be empty).
                        let mode = param.get(1).copied().unwrap_or(0);
                        if mode == 5 {
                            let idx = param.get(2).copied().unwrap_or(0).min(255) as u8;
                            if is_fg {
                                self.fg = TermColor::Indexed(idx);
                            } else {
                                self.bg = TermColor::Indexed(idx);
                            }
                        } else if mode == 2 {
                            let rgb = if param.len() >= 6 {
                                (
                                    param[param.len() - 3],
                                    param[param.len() - 2],
                                    param[param.len() - 1],
                                )
                            } else {
                                (
                                    param.get(2).copied().unwrap_or(0),
                                    param.get(3).copied().unwrap_or(0),
                                    param.get(4).copied().unwrap_or(0),
                                )
                            };
                            let (r, g, b) = (
                                rgb.0.min(255) as u8,
                                rgb.1.min(255) as u8,
                                rgb.2.min(255) as u8,
                            );
                            if is_fg {
                                self.fg = TermColor::Rgb(r, g, b);
                            } else {
                                self.bg = TermColor::Rgb(r, g, b);
                            }
                        }
                    } else {
                        let mode = iter
                            .peek()
                            .and_then(|next| next.first().copied())
                            .unwrap_or(0);
                        if mode == 5 {
                            iter.next();
                            let idx = iter
                                .next()
                                .and_then(|next| next.first().copied())
                                .unwrap_or(0)
                                .min(255) as u8;
                            if is_fg {
                                self.fg = TermColor::Indexed(idx);
                            } else {
                                self.bg = TermColor::Indexed(idx);
                            }
                        } else if mode == 2 {
                            iter.next();
                            let r = iter
                                .next()
                                .and_then(|next| next.first().copied())
                                .unwrap_or(0)
                                .min(255) as u8;
                            let g = iter
                                .next()
                                .and_then(|next| next.first().copied())
                                .unwrap_or(0)
                                .min(255) as u8;
                            let b = iter
                                .next()
                                .and_then(|next| next.first().copied())
                                .unwrap_or(0)
                                .min(255) as u8;
                            if is_fg {
                                self.fg = TermColor::Rgb(r, g, b);
                            } else {
                                self.bg = TermColor::Rgb(r, g, b);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn reset_sgr(&mut self) {
        self.fg = TermColor::Default;
        self.bg = TermColor::Default;
        self.bold = false;
        self.italic = false;
        self.underline = false;
        self.inverse = false;
    }

    /// Rows visible in a viewport of `max_rows`, scrolled back by `scroll_back`
    /// from the live bottom. Rows are clones of screen/scrollback lines.
    pub fn visible_rows(&self, max_rows: usize, scroll_back: usize) -> Vec<Vec<Cell>> {
        self.visible_row_refs(max_rows, scroll_back)
            .into_iter()
            .map(<[Cell]>::to_vec)
            .collect()
    }

    /// Borrowed visible rows for rendering (no per-frame row clones).
    pub fn visible_row_refs(&self, max_rows: usize, scroll_back: usize) -> Vec<&[Cell]> {
        let total = self.scrollback.len() + self.rows;
        let max_rows = max_rows.max(1);
        let max_back = total.saturating_sub(max_rows);
        let back = scroll_back.min(max_back);
        let bottom = total - back;
        let start = bottom.saturating_sub(max_rows);
        let mut out = Vec::with_capacity(bottom.saturating_sub(start));
        for idx in start..bottom {
            if idx < self.scrollback.len() {
                out.push(self.scrollback[idx].as_slice());
            } else {
                out.push(self.screen[idx - self.scrollback.len()].as_slice());
            }
        }
        out
    }

    /// Plain text of the live screen, one line per row with trailing blanks
    /// trimmed.
    pub fn screen_text(&self) -> String {
        let mut out = String::new();
        for (i, row) in self.screen.iter().enumerate() {
            let line: String = row.iter().map(|c| c.ch).collect();
            out.push_str(line.trim_end());
            if i + 1 < self.screen.len() {
                out.push('\n');
            }
        }
        out
    }

    /// Plain text of scrollback followed by screen.
    pub fn all_text(&self) -> String {
        let rows: Vec<&Vec<Cell>> = self.scrollback.iter().chain(self.screen.iter()).collect();
        rows.iter()
            .map(|row| {
                let s: String = row.iter().map(|c| c.ch).collect();
                s.trim_end().to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Non-overlapping substring matches in the combined scrollback+screen
    /// buffer. `end_col` is exclusive.
    pub fn search_matches(
        &self,
        query: &str,
        case_sensitive: bool,
        limit: usize,
    ) -> Vec<TerminalSearchMatch> {
        if query.is_empty() || limit == 0 {
            return Vec::new();
        }
        let needle: Vec<char> = query.chars().collect();
        let needle_len = needle.len();
        let mut out = Vec::new();
        let mut scan_row = |row_index: usize, row: &[Cell]| -> bool {
            if row.len() < needle_len {
                return false;
            }
            let mut start = 0;
            while start + needle_len <= row.len() {
                let matched = needle.iter().enumerate().all(|(offset, expected)| {
                    let actual = row[start + offset].ch;
                    if actual == *expected {
                        true
                    } else if case_sensitive {
                        false
                    } else if actual.is_ascii() && expected.is_ascii() {
                        actual.eq_ignore_ascii_case(expected)
                    } else {
                        actual.to_lowercase().eq(expected.to_lowercase())
                    }
                });
                if matched {
                    out.push(TerminalSearchMatch {
                        row: row_index,
                        start_col: start,
                        end_col: start + needle_len,
                    });
                    if out.len() >= limit {
                        return true;
                    }
                    start += needle_len;
                } else {
                    start += 1;
                }
            }
            false
        };
        for (idx, row) in self
            .scrollback
            .iter()
            .chain(self.screen.iter())
            .enumerate()
        {
            if scan_row(idx, row) {
                return out;
            }
        }
        out
    }
}

impl vte::Perform for TerminalModel {
    fn print(&mut self, c: char) {
        // DEL is ignored, matching both the old parser and standard terminals.
        if c != '\x7f' {
            self.put_char(c);
        }
    }

    fn execute(&mut self, byte: u8) {
        self.control(byte);
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        self.finish_osc(params);
    }

    fn csi_dispatch(
        &mut self,
        params: &vte::Params,
        intermediates: &[u8],
        _ignore: bool,
        action: char,
    ) {
        self.execute_csi(params, intermediates, action);
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, byte: u8) {
        // Charset designations (`ESC ( B` etc.) and other intermediate
        // escapes are ignored, matching the previous parser.
        if !intermediates.is_empty() {
            return;
        }
        match byte {
            b'7' => self.saved_cursor = (self.cursor_row, self.cursor_col),
            b'8' => {
                self.cursor_row = self.saved_cursor.0.min(self.rows - 1);
                self.cursor_col = self.saved_cursor.1.min(self.cols - 1);
            }
            b'D' => self.linefeed(),
            b'E' => {
                self.linefeed();
                self.cursor_col = 0;
            }
            b'M' => {
                if self.cursor_row == 0 {
                    self.scroll_down(1);
                } else {
                    self.cursor_row -= 1;
                }
            }
            b'c' => {
                let (rows, cols) = (self.rows, self.cols);
                *self = TerminalModel::new(rows, cols);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(model: &TerminalModel, rows: usize) -> Vec<String> {
        model
            .visible_rows(rows, 0)
            .into_iter()
            .map(|row| {
                row.iter()
                    .map(|c| c.ch)
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn answers_terminal_queries_and_consecutive_utf8() {
        let mut t = TerminalModel::new(10, 80);
        t.feed(b"\x1b]11;?\x1b\\\x1b[6n\x1b[0c");
        let replies = String::from_utf8(t.take_responses()).unwrap();
        assert!(replies.starts_with("\x1b]11;rgb:"), "{replies:?}");
        assert!(replies.contains(";1R"), "{replies:?}");
        assert!(replies.contains("\x1b[?62;"), "{replies:?}");
        t.feed(b"\x1b[5n\x1b[>c\x1b[18t\x1b[?2004h");
        let replies = String::from_utf8(t.take_responses()).unwrap();
        assert!(replies.contains("\x1b[0n"), "{replies:?}");
        assert!(replies.contains("\x1b[>0;0;0c"), "{replies:?}");
        assert!(replies.contains("\x1b[8;10;80t"), "{replies:?}");
        assert!(t.bracketed_paste);
        t.feed(b"\x1b[?2004l");
        assert!(!t.bracketed_paste);
        // Consecutive multi-byte UTF-8 chars in one chunk (powerline/fish prompt).
        t.feed("┌──(user)─[]─[$ ]\r\n└──$ ".as_bytes());
        let text = t.all_text();
        assert!(text.contains("┌──(user)"), "{text:?}");
        assert!(text.contains("└──$"), "{text:?}");
    }

    #[test]
    fn prints_text_and_handles_crlf() {
        let mut t = TerminalModel::new(4, 20);
        t.feed(b"hello\r\nworld");
        assert_eq!(t.screen_text(), "hello\nworld\n\n");
        assert_eq!(t.cursor(), (1, 5));
        assert_eq!(text_of(&t, 4)[0], "hello");
        assert_eq!(text_of(&t, 4)[1], "world");
    }

    #[test]
    fn sgr_colors_and_reset() {
        let mut t = TerminalModel::new(2, 30);
        t.feed(b"\x1b[1;31mRED\x1b[0m plain");
        let row = &t.screen()[0];
        assert_eq!(row[0].ch, 'R');
        assert!(row[0].bold);
        assert_eq!(row[0].fg, TermColor::Indexed(1));
        assert_eq!(row[3].ch, ' ');
        assert_eq!(row[4].ch, 'p');
        assert!(!row[4].bold);
        assert_eq!(row[4].fg, TermColor::Default);
        // Truecolor and bright colors.
        t.feed(b"\r\n\x1b[92mG\x1b[38;2;1;2;3mT\x1b[48;5;200mB");
        let row = &t.screen()[1];
        assert_eq!(row[0].fg, TermColor::Indexed(10));
        assert_eq!(row[1].fg, TermColor::Rgb(1, 2, 3));
        assert_eq!(row[2].bg, TermColor::Indexed(200));
    }

    #[test]
    fn cursor_position_erase_and_clear() {
        let mut t = TerminalModel::new(4, 10);
        t.feed(b"\x1b[2J\x1b[H\x1b[2;3H*");
        assert_eq!(t.cursor(), (1, 3));
        assert_eq!(t.screen()[1][2].ch, '*');
        t.feed(b"\x1b[3;1Habcdef\x1b[3;3H\x1b[K");
        assert_eq!(t.screen()[2][1].ch, 'b');
        // Erased from cursor (col 2) to end of line.
        assert_eq!(t.screen()[2][2].ch, ' ');
        assert_eq!(t.screen()[2][6].ch, ' ');
        t.feed(b"\x1b[1;1Hxyz\x1b[2D\x1b[1P");
        let row: String = t.screen()[0][..4].iter().map(|c| c.ch).collect();
        assert_eq!(row, "xz  ");
        t.feed(b"\x1b[2J\x1b[H");
        assert_eq!(t.screen_text().trim(), "");
        assert_eq!(t.cursor(), (0, 0));
    }

    #[test]
    fn wraps_at_column_and_scrolls_into_scrollback() {
        let mut t = TerminalModel::new(3, 5);
        t.feed(b"abcdefghij\r\n1\r\n2\r\n3\r\n4");
        // 5-char wrap puts "abcde" then "fghij", then newlines scroll.
        assert!(t.scrollback_len() >= 3, "scrollback {}", t.scrollback_len());
        let all = t.all_text();
        assert!(all.contains("abcde"));
        assert!(all.contains("fghij"));
        assert!(all.contains("4"));
        assert_eq!(t.cursor().0, 2);
        let vis = t.visible_rows(3, 0);
        assert_eq!(vis.len(), 3);
        let last: String = vis[2].iter().map(|c| c.ch).collect();
        assert!(last.starts_with('4'));
    }

    #[test]
    fn colon_subparams_do_not_glue_sgr_codes_together() {
        let mut t = TerminalModel::new(2, 20);
        // `4:3` is a curly underline style, not SGR 43 (yellow background).
        t.feed(b"\x1b[4:3mA");
        let cell = &t.screen()[0][0];
        assert!(cell.underline);
        assert_eq!(cell.bg, TermColor::Default);
        assert_eq!(cell.fg, TermColor::Default);
        t.feed(b"\x1b[4:0mB");
        let cell = &t.screen()[0][1];
        assert!(!cell.underline);
        assert_eq!(cell.bg, TermColor::Default);
        // Colon truecolor and indexed forms.
        t.feed(b"\x1b[38:2::1:2:3;48:5:200mC");
        let cell = &t.screen()[0][2];
        assert_eq!(cell.fg, TermColor::Rgb(1, 2, 3));
        assert_eq!(cell.bg, TermColor::Indexed(200));
        t.feed(b"\x1b[m");
        t.feed(b"D");
        let cell = &t.screen()[0][3];
        assert_eq!(cell.fg, TermColor::Default);
        assert_eq!(cell.bg, TermColor::Default);
    }

    #[test]
    fn utf8_split_across_feeds() {
        let mut t = TerminalModel::new(2, 10);
        let bytes = "héllo 😀".as_bytes();
        // Feed one byte at a time; multi-byte characters reassemble.
        for b in bytes {
            t.feed(&[*b]);
        }
        assert_eq!(t.screen_text().lines().next().unwrap(), "héllo 😀");
        assert_eq!(t.cursor(), (0, 7));
    }

    #[test]
    fn osc_title_is_skipped() {
        let mut t = TerminalModel::new(2, 20);
        t.feed(b"\x1b]0;my title\x07ok\x1b]2;two\x1b\\!");
        assert_eq!(t.screen_text().lines().next().unwrap(), "ok!");
    }

    #[test]
    fn oversized_osc_is_bounded_and_preserves_following_text() {
        let mut t = TerminalModel::new(2, 40);
        let mut input = Vec::new();
        input.extend_from_slice(b"\x1b]0;");
        input.extend(std::iter::repeat(b'A').take(MAX_OSC_PAYLOAD * 64));
        input.extend_from_slice(b"\x07visible\x1b]2;");
        input.extend(std::iter::repeat(b'B').take(MAX_OSC_PAYLOAD + 10));
        input.extend_from_slice(b"\x1b\\tail");
        t.feed(&input);
        let text = t.screen_text();
        assert!(text.starts_with("visibletail"), "{text:?}");
        assert!(!text.contains('A') && !text.contains('B'), "{text:?}");
    }

    #[test]
    fn split_osc_across_feeds_and_clone_reset_filter_state() {
        let mut t = TerminalModel::new(2, 20);
        t.feed(b"\x1b");
        t.feed(b"]0;part one");
        t.feed(b" part two\x1b");
        t.feed(b"\\after");
        assert_eq!(t.screen_text().lines().next().unwrap(), "after");
        // A control byte inside Escape stays in Escape, so a following `]`
        // still starts an OSC that is consumed as one unit.
        let mut control = TerminalModel::new(2, 20);
        control.feed(b"\x1b\x07]0;hidden\x07shown");
        assert_eq!(control.screen_text().lines().next().unwrap(), "shown");
        // The payload cap is preserved across feeds.
        let mut chunked = TerminalModel::new(2, 20);
        chunked.feed(b"\x1b]0;");
        for _ in 0..8 {
            chunked.feed(&[b'Z'; MAX_OSC_PAYLOAD]);
        }
        chunked.feed(b"\x07ok");
        let text = chunked.screen_text();
        assert!(text.starts_with("ok"), "{text:?}");
        assert!(!text.contains('Z'), "{text:?}");
        // Clone starts with a fresh parser and must not inherit OSC filtering.
        let mut copy = t.clone();
        copy.feed(b"\x1b]0;reset\x07copy");
        assert!(copy.screen_text().contains("copy"));
        let mut cleared = TerminalModel::new(2, 20);
        cleared.feed(b"\x1b]8;;unterminated");
        cleared.feed(b"\x1bc");
        cleared.feed(b"\x1b]0;title\x07ris");
        assert!(cleared.screen_text().contains("ris"));
    }

    #[test]
    fn backspace_tab_and_carriage_return_overwrite() {
        let mut t = TerminalModel::new(2, 20);
        t.feed(b"abc\rdx");
        assert_eq!(t.screen_text().lines().next().unwrap(), "dxc");
        t.feed(b"\r\n\tX");
        assert_eq!(t.screen()[1][8].ch, 'X');
        t.feed(b"\x08Y");
        assert_eq!(t.screen()[1][8].ch, 'Y');
    }

    #[test]
    fn resize_keeps_content_and_clamps_cursor() {
        let mut t = TerminalModel::new(4, 10);
        t.feed(b"\x1b[4;9Habc");
        t.resize(3, 6);
        assert_eq!(t.rows(), 3);
        assert_eq!(t.cols(), 6);
        assert!(t.cursor().0 < 3 && t.cursor().1 < 6);
        // Removed top line went to scrollback.
        assert!(t.scrollback_len() >= 1);
        t.resize(6, 20);
        assert_eq!(t.screen().len(), 6);
        assert!(t.screen().iter().all(|r| r.len() == 20));
    }

    #[test]
    fn resize_shrink_keeps_cursor_on_its_shifted_row() {
        let mut t = TerminalModel::new(4, 10);
        t.feed(b"row0\r\nrow1\r\nrow2\r\nrow3");
        // Cursor on row2; save it, then move to row0 and save there too.
        t.feed(b"\x1b[3;4H\x1b[s");
        assert_eq!(t.cursor(), (2, 3));
        t.resize(3, 10);
        // Dropping row0 shifts row2 to row1.
        assert_eq!(t.cursor(), (1, 3));
        t.feed(b"\x1b[u");
        assert_eq!(t.cursor(), (1, 3));
        assert_eq!(t.screen_text().lines().next().unwrap(), "row1");
        t.resize(2, 10);
        assert_eq!(t.cursor(), (0, 3));
        assert_eq!(t.screen_text().lines().nth(1).unwrap(), "row3");
    }

    #[test]
    fn reflow_soft_wrap_narrow_and_widen_round_trip() {
        let mut t = TerminalModel::new(4, 5);
        t.feed(b"abcdefgh");
        assert_eq!(t.screen_text().lines().take(2).collect::<Vec<_>>(), ["abcde", "fgh"]);
        assert_eq!(t.cursor(), (1, 3));
        t.resize(4, 3);
        assert_eq!(
            t.screen_text().lines().take(3).collect::<Vec<_>>(),
            ["abc", "def", "gh"]
        );
        assert_eq!(t.cursor(), (2, 2));
        t.resize(4, 5);
        assert_eq!(t.screen_text().lines().take(2).collect::<Vec<_>>(), ["abcde", "fgh"]);
        assert_eq!(t.cursor(), (1, 3));
    }

    #[test]
    fn reflow_preserves_hard_newlines_when_widening() {
        let mut t = TerminalModel::new(4, 10);
        t.feed(b"abc\r\ndef");
        t.resize(4, 20);
        assert_eq!(t.screen_text().lines().take(2).collect::<Vec<_>>(), ["abc", "def"]);
        assert_eq!(t.cursor(), (1, 3));
    }

    #[test]
    fn reflow_keeps_pending_wrap_column_across_width_round_trip() {
        let mut t = TerminalModel::new(4, 3);
        t.feed(b"abcdef");
        // Writing exactly `cols` fills a row; the cursor sits at the pending
        // wrap column (`cols`) on the second row.
        assert_eq!(t.cursor(), (1, 3));
        t.resize(4, 5);
        assert_eq!(t.screen_text().lines().take(2).collect::<Vec<_>>(), ["abcde", "f"]);
        assert_eq!(t.cursor(), (1, 1));
        t.resize(4, 3);
        assert_eq!(t.screen_text().lines().take(2).collect::<Vec<_>>(), ["abc", "def"]);
        assert_eq!(t.cursor(), (1, 3));
    }

    #[test]
    fn reflow_merges_wrapped_scrollback_and_preserves_cursor() {
        let mut t = TerminalModel::new(2, 3);
        t.feed(b"abcdefgh");
        // Continuous output is one soft-wrapped logical line: scrollback holds
        // "abc", screen rows are "def" and "gh".
        assert_eq!(t.scrollback_len(), 1);
        assert_eq!(t.cursor(), (1, 2));
        t.resize(2, 10);
        assert_eq!(t.scrollback_len(), 0);
        assert_eq!(t.screen_text().lines().next().unwrap(), "abcdefgh");
        assert_eq!(t.cursor(), (0, 8));
        // And narrowing again restores the three-row layout with the cursor
        // offset back on "gh".
        t.resize(2, 3);
        assert_eq!(t.cursor(), (1, 2));
        let all = t.all_text();
        assert!(all.contains("abc") && all.contains("def") && all.contains("gh"), "{all:?}");
    }

    #[test]
    fn erase_line_breaks_soft_wrap_for_later_reflow() {
        let mut t = TerminalModel::new(4, 5);
        t.feed(b"abcdef");
        assert_eq!(t.screen_text().lines().take(2).collect::<Vec<_>>(), ["abcde", "f"]);
        // Erase the continuation row completely: it is no longer part of the
        // wrapped line, so widening must not merge it into the first row.
        t.feed(b"\x1b[2;1H\x1b[2K");
        t.resize(4, 10);
        assert_eq!(t.screen_text().lines().take(2).collect::<Vec<_>>(), ["abcde", ""]);
        assert_eq!(t.cursor(), (1, 0));
    }

    #[test]
    fn insert_delete_lines_and_scroll_region() {
        let mut t = TerminalModel::new(4, 8);
        t.feed(b"one\r\ntwo\r\nthree\r\nfour");
        t.feed(b"\x1b[1;1H\x1b[1L");
        assert_eq!(t.screen_text().lines().next().unwrap(), "");
        assert_eq!(t.screen_text().lines().nth(1).unwrap(), "one");
        t.feed(b"\x1b[2;1H\x1b[1M");
        assert_eq!(t.screen_text().lines().nth(1).unwrap(), "two");
        t.feed(b"\x1b[1S");
        assert!(t.scrollback_len() >= 1);
    }

    #[test]
    fn search_matches_scrollback_case_and_non_overlapping() {
        let mut t = TerminalModel::new(3, 12);
        t.feed(b"Alpha alpha\r\n");
        t.feed(b"aaaa\r\n");
        t.feed(b"ALPHA tail");
        let insensitive = t.search_matches("alpha", false, 10);
        assert_eq!(insensitive.len(), 3, "{insensitive:?}");
        assert_eq!(insensitive[0].row, 0);
        assert_eq!(insensitive[0].start_col, 0);
        assert_eq!(insensitive[0].end_col, 5);
        assert_eq!(insensitive[1].row, 0);
        assert_eq!(insensitive[1].start_col, 6);
        assert_eq!(insensitive[2].row, 2);
        assert_eq!(insensitive[2].start_col, 0);
        let sensitive = t.search_matches("Alpha", true, 10);
        assert_eq!(sensitive.len(), 1);
        assert_eq!(sensitive[0].row, 0);
        // Non-overlapping matches on repeated runs.
        let repeats = t.search_matches("aa", true, 10);
        assert_eq!(
            repeats
                .iter()
                .filter(|m| m.row == 1)
                .map(|m| (m.start_col, m.end_col))
                .collect::<Vec<_>>(),
            vec![(0, 2), (2, 4)]
        );
        // Limit is honored and empty queries return nothing.
        assert_eq!(t.search_matches("a", false, 2).len(), 2);
        assert!(t.search_matches("", false, 10).is_empty());
        // Revision changes when content changes so cached matches invalidate.
        let before = t.revision();
        t.feed(b"!");
        assert!(t.revision() > before);
        t.clear_all();
        assert!(t.search_matches("alpha", false, 10).is_empty());
    }

    #[test]
    fn visible_rows_scroll_back_through_history() {
        let mut t = TerminalModel::new(3, 10);
        for i in 0..10 {
            t.feed(format!("line{i}\r\n").as_bytes());
        }
        let bottom = t.visible_rows(3, 0);
        let back = t.visible_rows(3, 3);
        assert_ne!(bottom, back);
        let bottom_first: String = bottom[0].iter().map(|c| c.ch).collect();
        let back_first: String = back[0].iter().map(|c| c.ch).collect();
        assert!(back_first.contains("line"));
        assert_ne!(bottom_first, back_first);
    }
}
