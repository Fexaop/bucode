//! Minimal VT100/xterm screen model for the integrated terminal.
//!
//! Handles printable text (including UTF-8 split across reads), CR/LF/BS/TAB,
//! scrollback, cursor movement and the common CSI sequences (CUP, ED, EL, SGR
//! colors incl. 256/truecolor, ICH/DCH/ECH, IL/DL, SU/SD, save/restore cursor)
//! plus OSC skipping. It is deliberately a screen grid, not a full VT emulator:
//! enough for shells, cargo/npm output, progress lines and colored prompts.

pub const MAX_SCROLLBACK: usize = 2000;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Normal,
    Escape,
    Csi,
    Osc { esc: bool },
    Charset,
}

#[derive(Clone, Debug)]
pub struct TerminalModel {
    rows: usize,
    cols: usize,
    screen: Vec<Vec<Cell>>,
    scrollback: Vec<Vec<Cell>>,
    cursor_row: usize,
    cursor_col: usize,
    saved_cursor: (usize, usize),
    fg: TermColor,
    bg: TermColor,
    bold: bool,
    italic: bool,
    underline: bool,
    inverse: bool,
    csi: String,
    csi_prefix: Option<char>,
    osc: String,
    responses: Vec<u8>,
    /// DECSET 2004 bracketed-paste mode.
    pub bracketed_paste: bool,
    state: State,
    pending_utf8: Vec<u8>,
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
            cursor_row: 0,
            cursor_col: 0,
            saved_cursor: (0, 0),
            fg: TermColor::Default,
            bg: TermColor::Default,
            bold: false,
            italic: false,
            underline: false,
            inverse: false,
            csi: String::new(),
            csi_prefix: None,
            osc: String::new(),
            responses: Vec::new(),
            bracketed_paste: false,
            state: State::Normal,
            pending_utf8: Vec::new(),
        }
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
        self.cursor_row = 0;
        self.cursor_col = 0;
    }

    /// Clear the screen and scrollback (`Clear Terminal`).
    pub fn clear_all(&mut self) {
        self.clear();
        self.scrollback.clear();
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
        if cols != self.cols {
            for row in self.screen.iter_mut().chain(self.scrollback.iter_mut()) {
                row.resize(cols, Cell::default());
            }
            self.cols = cols;
            self.cursor_col = self.cursor_col.min(cols.saturating_sub(1));
        }
        if rows < self.screen.len() {
            let remove = self.screen.len() - rows;
            let removed: Vec<Vec<Cell>> = self.screen.drain(..remove).collect();
            for line in removed {
                self.push_scrollback(line);
            }
        } else if rows > self.screen.len() {
            let blank = vec![Cell::default(); self.cols];
            self.screen.resize_with(rows, || blank.clone());
        }
        self.rows = rows;
        self.cursor_row = self.cursor_row.min(rows.saturating_sub(1));
        self.saved_cursor.0 = self.saved_cursor.0.min(rows.saturating_sub(1));
        self.saved_cursor.1 = self.saved_cursor.1.min(cols.saturating_sub(1));
    }

    fn push_scrollback(&mut self, line: Vec<Cell>) {
        self.scrollback.push(line);
        if self.scrollback.len() > MAX_SCROLLBACK {
            let drop = self.scrollback.len() - MAX_SCROLLBACK;
            self.scrollback.drain(..drop);
        }
    }

    /// Feed raw bytes from the PTY.
    pub fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if self.pending_utf8.is_empty() {
            self.feed_bytes(bytes);
        } else {
            let mut combined = std::mem::take(&mut self.pending_utf8);
            combined.extend_from_slice(bytes);
            self.feed_bytes(&combined);
        }
    }

    fn feed_bytes(&mut self, data: &[u8]) {
        let mut i = 0usize;
        while i < data.len() {
            let b = data[i];
            match self.state {
                State::Normal => {
                    if b == 0x1b {
                        self.state = State::Escape;
                        i += 1;
                        continue;
                    }
                    if b < 0x20 || b == 0x7f {
                        self.control(b);
                        i += 1;
                        continue;
                    }
                    if b < 0x80 {
                        self.put_char(b as char);
                        i += 1;
                        continue;
                    }
                    // Multi-byte UTF-8. Decode from the full remaining slice so
                    // consecutive multi-byte chars (fish/powerline prompts) are
                    // not mistaken for an incomplete sequence.
                    let remaining = &data[i..];
                    match std::str::from_utf8(remaining) {
                        Ok(s) => {
                            if let Some(ch) = s.chars().next() {
                                self.put_char(ch);
                                i += ch.len_utf8();
                            } else {
                                i += 1;
                            }
                        }
                        Err(err) => {
                            let valid = err.valid_up_to();
                            if valid > 0 {
                                if let Ok(s) = std::str::from_utf8(&remaining[..valid]) {
                                    if let Some(ch) = s.chars().next() {
                                        self.put_char(ch);
                                        i += ch.len_utf8();
                                        continue;
                                    }
                                }
                                i += 1;
                            } else if err.error_len().is_none() {
                                // Incomplete sequence at the end of this chunk.
                                self.pending_utf8 = remaining.to_vec();
                                break;
                            } else {
                                i += 1;
                            }
                        }
                    }
                }
                State::Escape => {
                    self.state = State::Normal;
                    match b {
                        b'[' => {
                            self.state = State::Csi;
                            self.csi.clear();
                            self.csi_prefix = None;
                        }
                        b']' => {
                            self.osc.clear();
                            self.state = State::Osc { esc: false };
                        }
                        b'(' | b')' | b'*' | b'+' => {
                            self.state = State::Charset;
                        }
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
                            *self = TerminalModel::new(self.rows, self.cols);
                        }
                        _ => {}
                    }
                    i += 1;
                }
                State::Charset => {
                    self.state = State::Normal;
                    i += 1;
                }
                State::Osc { mut esc } => {
                    if b == 0x07 || (esc && b == b'\\') {
                        self.finish_osc();
                        self.state = State::Normal;
                    } else {
                        if !esc && b != 0x1b && self.osc.len() < 256 {
                            self.osc.push(b as char);
                        }
                        esc = b == 0x1b;
                        self.state = State::Osc { esc };
                    }
                    i += 1;
                }
                State::Csi => {
                    if (0x40..=0x7e).contains(&b) {
                        self.execute_csi(b as char);
                        self.state = State::Normal;
                    } else if b == b'?' || b == b'>' || b == b'!' || b == b'<' {
                        if self.csi.is_empty() {
                            self.csi_prefix = Some(b as char);
                        }
                    } else if b.is_ascii_digit() || b == b';' || b == b':' || b == b' ' {
                        if self.csi.len() < 64 {
                            self.csi.push(b as char);
                        }
                    } else if b == 0x1b {
                        self.state = State::Escape;
                    }
                    i += 1;
                }
            }
        }
    }

    /// Answer terminal queries (OSC 10/11/12 color queries) so interactive
    /// shells such as fish do not stall waiting for a reply.
    fn finish_osc(&mut self) {
        let query = self.osc.as_str();
        for code in ["10", "11", "12"] {
            if query == format!("{code};?") || query.starts_with(&format!("{code};?;")) {
                let color = match code {
                    "10" => "rgb:cccc/cccc/cccc",
                    "12" => "rgb:aeae/afaf/adad",
                    _ => "rgb:1f1f/1f1f/1f1f",
                };
                self.responses
                    .extend_from_slice(format!("\x1b]{code};{color}\x1b\\").as_bytes());
                break;
            }
        }
        self.osc.clear();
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
            self.push_scrollback(line);
            let blank = self.blank_row();
            self.screen.push(blank);
        }
    }

    fn scroll_down(&mut self, n: usize) {
        let n = n.min(self.rows);
        for _ in 0..n {
            self.screen.pop();
            let blank = self.blank_row();
            self.screen.insert(0, blank);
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
            }
            1 => {
                let end = (self.cursor_col + 1).min(self.cols);
                for cell in &mut row[..end] {
                    *cell = blank;
                }
            }
            _ => {
                for cell in row.iter_mut() {
                    *cell = blank;
                }
            }
        }
    }

    fn erase_display(&mut self, mode: usize) {
        match mode {
            0 => {
                self.erase_line(0);
                for r in self.cursor_row + 1..self.rows {
                    self.screen[r].fill(Cell::default());
                }
            }
            1 => {
                self.erase_line(1);
                for r in 0..self.cursor_row {
                    self.screen[r].fill(Cell::default());
                }
            }
            _ => {
                for r in 0..self.rows {
                    self.screen[r].fill(Cell::default());
                }
            }
        }
    }

    fn execute_csi(&mut self, final_byte: char) {
        let prefix = self.csi_prefix;
        let private = prefix.is_some();
        let raw = self.csi.clone();
        let nums: Vec<i64> = raw
            .split(';')
            .map(|part| {
                let clean: String = part.chars().filter(|c| c.is_ascii_digit()).collect();
                clean.parse::<i64>().unwrap_or(0)
            })
            .collect();
        let n = |idx: usize, default: i64| -> usize {
            let v = nums.get(idx).copied().unwrap_or(default);
            if v <= 0 { default.max(1) as usize } else { v as usize }
        };
        match final_byte {
            'm' if !private => self.sgr(&nums),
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
            'J' if !private => self.erase_display(nums.first().copied().unwrap_or(0) as usize),
            'K' if !private => self.erase_line(nums.first().copied().unwrap_or(0) as usize),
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
                }
            }
            'M' => {
                let count = n(0, 1).min(self.rows - self.cursor_row);
                for _ in 0..count {
                    self.screen.remove(self.cursor_row);
                    let blank = self.blank_row();
                    self.screen.push(blank);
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
            'n' => match (prefix, nums.first().copied().unwrap_or(0)) {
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
            't' => match nums.first().copied().unwrap_or(0) {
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
                if raw.split(';').any(|part| part.trim() == "2004") {
                    self.bracketed_paste = final_byte == 'h';
                }
            }
            'h' | 'l' | 'r' => {}
            _ => {}
        }
    }

    fn sgr(&mut self, nums: &[i64]) {
        if nums.is_empty() {
            self.reset_sgr();
            return;
        }
        let mut i = 0usize;
        while i < nums.len() {
            let code = nums[i];
            match code {
                0 => self.reset_sgr(),
                1 => self.bold = true,
                3 => self.italic = true,
                4 => self.underline = true,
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
                    let mode = nums.get(i + 1).copied().unwrap_or(0);
                    if mode == 5 {
                        let idx = nums.get(i + 2).copied().unwrap_or(0).clamp(0, 255) as u8;
                        if is_fg {
                            self.fg = TermColor::Indexed(idx);
                        } else {
                            self.bg = TermColor::Indexed(idx);
                        }
                        i += 2;
                    } else if mode == 2 {
                        let r = nums.get(i + 2).copied().unwrap_or(0).clamp(0, 255) as u8;
                        let g = nums.get(i + 3).copied().unwrap_or(0).clamp(0, 255) as u8;
                        let b = nums.get(i + 4).copied().unwrap_or(0).clamp(0, 255) as u8;
                        if is_fg {
                            self.fg = TermColor::Rgb(r, g, b);
                        } else {
                            self.bg = TermColor::Rgb(r, g, b);
                        }
                        i += 4;
                    }
                }
                _ => {}
            }
            i += 1;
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
