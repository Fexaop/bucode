//! VS Code snippet parsing and expansion.
//!
//! Supports plain text, escaped characters, tab stops (`$1`, `${1}`), final
//! cursor stop (`$0`), placeholders (`${1:default}`), nested placeholders
//! (`${1:${2:inner}}`), choices (`${1|one,two|}`), repeated tab-stop mirrors,
//! variables/transforms (`${1/regex/format/options}`,
//! `${TM_FILENAME/(.*)/${1:/upcase}/}`) and common file variables.
//! Stops use character offsets relative to the expanded snippet text so an
//! active snippet can follow edits without converting through line/column
//! positions on every keystroke.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use fancy_regex::{Regex, RegexBuilder};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnippetStop {
    pub index: usize,
    /// Inclusive start character offset in the expanded snippet text.
    pub start: usize,
    /// Exclusive end character offset in the expanded snippet text.
    pub end: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnippetMirror {
    /// Tab-stop index whose current value is transformed.
    pub index: usize,
    /// Inclusive start character offset of the transformed output.
    pub start: usize,
    /// Exclusive end character offset of the transformed output.
    pub end: usize,
    pub regex: String,
    pub format: String,
    pub options: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snippet {
    pub text: String,
    /// Stops sorted in tab-navigation order: numeric stop `1`, `2`, ... then
    /// the final `$0` stop. Repeated indexes represent mirrors.
    pub stops: Vec<SnippetStop>,
    /// Dynamic transform outputs derived from tab-stop values.
    pub mirrors: Vec<SnippetMirror>,
    /// Initial text value for each tab-stop index.
    pub values: HashMap<usize, String>,
}

/// State for a snippet whose tab stops are currently active in a document.
/// Offsets are absolute character offsets in the document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveSnippet {
    pub stops: Vec<SnippetStop>,
    /// Index into `stops` of the currently selected occurrence.
    pub current: usize,
    pub mirrors: Vec<SnippetMirror>,
    /// Current text value of each tab-stop index (used to update transforms).
    pub values: HashMap<usize, String>,
}

impl ActiveSnippet {
    /// Update stop/mirror offsets after `[start, end)` was replaced by
    /// `inserted` characters. Touched stops collapse to the end of the
    /// inserted text; a point stop at the edit position moves after the
    /// insertion so repeated typing inside an empty tab stop keeps advancing.
    pub fn after_edit(&mut self, start: usize, end: usize, inserted: usize) {
        let remap = |offset: usize| -> usize {
            if offset < start {
                offset
            } else if offset > end {
                offset + inserted - (end - start)
            } else if start == end && offset == start {
                start + inserted
            } else {
                start + inserted
            }
        };
        for stop in &mut self.stops {
            stop.start = remap(stop.start);
            stop.end = remap(stop.end);
        }
        for mirror in &mut self.mirrors {
            mirror.start = remap(mirror.start);
            mirror.end = remap(mirror.end);
        }
    }

    /// Effective document span of a stop. A collapsed point stop represents
    /// the current text of its value immediately before the point, so deleting
    /// or editing inside a value that has been typed into a point stop still
    /// finds the stop.
    pub fn stop_span(&self, ordinal: usize) -> Option<(usize, usize)> {
        let stop = self.stops.get(ordinal)?;
        if stop.start == stop.end {
            let value_chars = self
                .values
                .get(&stop.index)
                .map(|value| value.chars().count())
                .unwrap_or(0);
            Some((stop.end.saturating_sub(value_chars), stop.end))
        } else {
            Some((stop.start, stop.end))
        }
    }

    /// The tab-stop edit target containing `[start, end)`. Prefers the
    /// currently selected occurrence, then any other occurrence.
    pub fn edit_target(&self, start: usize, end: usize) -> Option<(usize, usize)> {
        let contains = |ordinal: usize| -> bool {
            if let Some((s, e)) = self.stop_span(ordinal) {
                if s == e {
                    start == s && end == e
                } else {
                    start >= s && end <= e
                }
            } else {
                false
            }
        };
        if let Some(stop) = self.stops.get(self.current) {
            if contains(self.current) {
                return Some((self.current, stop.index));
            }
        }
        self.stops
            .iter()
            .enumerate()
            .find(|(ordinal, _)| contains(*ordinal))
            .map(|(ordinal, stop)| (ordinal, stop.index))
    }
}

pub fn parse_snippet(input: &str, file_path: Option<&Path>) -> Snippet {
    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
    let mut parser = Parser {
        chars: normalized.chars().collect(),
        pos: 0,
        out: String::new(),
        char_count: 0,
        stops: Vec::new(),
        mirrors: Vec::new(),
        seen: HashSet::new(),
        first_values: HashMap::new(),
        file_path,
    };
    parser.parse_until(false, 0);
    if !parser.seen.contains(&0) {
        let end = parser.char_count;
        parser.record_point_stop(0);
        // `record_point_stop` may mirror an existing $0; ensure an implicit
        // final stop exists at the end instead.
        if !parser
            .stops
            .iter()
            .any(|stop| stop.index == 0 && stop.start == end && stop.end == end)
        {
            parser.stops.push(SnippetStop {
                index: 0,
                start: end,
                end: end,
            });
        }
    }
    let mut stops = parser.stops;
    stops.sort_by_key(|stop| if stop.index == 0 { usize::MAX } else { stop.index });
    Snippet {
        text: parser.out,
        stops,
        mirrors: parser.mirrors,
        values: parser.first_values,
    }
}

/// Nesting limit for placeholders inside placeholders. Very deep (or
/// malicious) snippets are expanded iteratively as literal text past this
/// point instead of overflowing the parser's stack.
const MAX_SNIPPET_DEPTH: usize = 64;

struct Parser<'a> {
    chars: Vec<char>,
    pos: usize,
    out: String,
    char_count: usize,
    stops: Vec<SnippetStop>,
    mirrors: Vec<SnippetMirror>,
    seen: HashSet<usize>,
    first_values: HashMap<usize, String>,
    file_path: Option<&'a Path>,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.pos + offset).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn push_char(&mut self, ch: char) {
        self.out.push(ch);
        self.char_count += 1;
    }

    fn push_str(&mut self, text: &str) {
        for ch in text.chars() {
            self.push_char(ch);
        }
    }

    fn output_slice(&self, start: usize, end: usize) -> String {
        self.out
            .chars()
            .skip(start)
            .take(end.saturating_sub(start))
            .collect()
    }

    fn stop_value(&self, index: usize) -> String {
        if let Some(value) = self.first_values.get(&index) {
            return value.clone();
        }
        self.stops
            .iter()
            .find(|stop| stop.index == index)
            .map(|stop| self.output_slice(stop.start, stop.end))
            .unwrap_or_default()
    }

    fn record_stop(&mut self, index: usize, start: usize, end: usize) {
        self.stops.push(SnippetStop { index, start, end });
    }

    fn record_point_stop(&mut self, index: usize) {
        if index == 0 && self.seen.contains(&0) {
            return;
        }
        let at = self.char_count;
        self.seen.insert(index);
        if let Some(value) = self.first_values.get(&index).cloned() {
            self.push_str(&value);
            self.record_stop(index, at, self.char_count);
        } else {
            self.first_values.insert(index, String::new());
            self.record_stop(index, at, at);
        }
    }

    fn parse_until(&mut self, stop_at_brace: bool, depth: usize) {
        if depth >= MAX_SNIPPET_DEPTH {
            self.consume_deep_literal(stop_at_brace);
            return;
        }
        while let Some(ch) = self.peek() {
            if stop_at_brace && ch == '}' {
                self.pos += 1;
                return;
            }
            self.pos += 1;
            match ch {
                '\\' => {
                    if let Some(next) = self.bump() {
                        self.push_char(next);
                    } else {
                        self.push_char('\\');
                    }
                }
                '$' => self.parse_dollar(depth),
                _ => self.push_char(ch),
            }
        }
    }

    /// Past `MAX_SNIPPET_DEPTH`, copy the remaining placeholder content
    /// literally (respecting nested braces so the enclosing stop closes at
    /// the right `}`) without recursing.
    fn consume_deep_literal(&mut self, stop_at_brace: bool) {
        if !stop_at_brace {
            while let Some(ch) = self.bump() {
                self.push_char(ch);
            }
            return;
        }
        let mut braces = 1usize;
        while let Some(ch) = self.bump() {
            match ch {
                '\\' => {
                    self.push_char(ch);
                    if let Some(next) = self.bump() {
                        self.push_char(next);
                    }
                }
                '{' => {
                    braces += 1;
                    self.push_char(ch);
                }
                '}' => {
                    braces -= 1;
                    if braces == 0 {
                        return;
                    }
                    self.push_char(ch);
                }
                _ => self.push_char(ch),
            }
        }
    }

    fn parse_dollar(&mut self, depth: usize) {
        match self.peek() {
            Some('{') => {
                self.pos += 1;
                self.parse_braced(depth);
            }
            Some(ch) if ch.is_ascii_digit() => {
                let index = self.parse_number();
                self.record_point_stop(index);
            }
            Some(ch) if ch.is_ascii_alphabetic() || ch == '_' => {
                let name = self.parse_identifier();
                let value = variable_value(&name, self.file_path);
                self.push_str(&value);
            }
            _ => self.push_char('$'),
        }
    }

    fn parse_number(&mut self) -> usize {
        let mut value = 0usize;
        while let Some(ch) = self.peek() {
            if let Some(digit) = ch.to_digit(10) {
                value = value.saturating_mul(10).saturating_add(digit as usize);
                self.pos += 1;
            } else {
                break;
            }
        }
        value
    }

    fn parse_identifier(&mut self) -> String {
        let mut name = String::new();
        while let Some(ch) = self.peek() {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                name.push(ch);
                self.pos += 1;
            } else {
                break;
            }
        }
        name
    }

    fn parse_braced(&mut self, depth: usize) {
        if self.peek().is_some_and(|ch| ch.is_ascii_digit()) {
            let index = self.parse_number();
            match self.peek() {
                Some(':') => {
                    self.pos += 1;
                    self.parse_placeholder(index, depth);
                }
                Some('|') => {
                    self.pos += 1;
                    self.parse_choice(index);
                }
                Some('}') => {
                    self.pos += 1;
                    self.record_point_stop(index);
                }
                Some('/') => {
                    self.pos += 1;
                    let (regex, format, options) = self.parse_transform_braced();
                    let value = self.stop_value(index);
                    let transformed = apply_transform(&value, &regex, &format, &options);
                    let start = self.char_count;
                    self.push_str(&transformed);
                    let end = self.char_count;
                    self.mirrors.push(SnippetMirror {
                        index,
                        start,
                        end,
                        regex,
                        format,
                        options,
                    });
                }
                _ => {
                    // Malformed braced stop: keep the literal text.
                    self.push_char('$');
                    self.push_char('{');
                    self.push_str(&index.to_string());
                }
            }
            return;
        }
        let name_start = self.pos;
        while let Some(ch) = self.peek() {
            if ch == '}' || ch == ':' || ch == '/' {
                break;
            }
            self.pos += 1;
        }
        let raw_name: String = self.chars[name_start..self.pos].iter().collect();
        match self.peek() {
            Some('/') => {
                self.pos += 1;
                let (regex, format, options) = self.parse_transform_braced();
                let value = variable_value(&raw_name, self.file_path);
                let transformed = apply_transform(&value, &regex, &format, &options);
                self.push_str(&transformed);
            }
            Some(':') => {
                self.pos += 1;
                let value = variable_value(&raw_name, self.file_path);
                if value.is_empty() {
                    self.parse_until(true, depth + 1);
                } else {
                    self.skip_braced_content();
                    self.push_str(&value);
                }
            }
            _ => {
                if self.peek() == Some('}') {
                    self.pos += 1;
                }
                let value = variable_value(&raw_name, self.file_path);
                self.push_str(&value);
            }
        }
    }

    fn parse_placeholder(&mut self, index: usize, depth: usize) {
        if let Some(value) = self.first_values.get(&index).cloned() {
            self.skip_braced_content();
            let start = self.char_count;
            self.push_str(&value);
            self.record_stop(index, start, self.char_count);
            return;
        }
        let start = self.char_count;
        self.parse_until(true, depth + 1);
        let end = self.char_count;
        self.seen.insert(index);
        self.first_values.insert(index, self.output_slice(start, end));
        self.record_stop(index, start, end);
    }

    fn parse_choice(&mut self, index: usize) {
        if let Some(value) = self.first_values.get(&index).cloned() {
            self.skip_choice();
            let start = self.char_count;
            self.push_str(&value);
            self.record_stop(index, start, self.char_count);
            return;
        }
        let start = self.char_count;
        self.parse_choice_first_option();
        let end = self.char_count;
        self.seen.insert(index);
        self.first_values.insert(index, self.output_slice(start, end));
        self.record_stop(index, start, end);
    }

    fn skip_braced_content(&mut self) {
        let mut depth = 1usize;
        while let Some(ch) = self.bump() {
            if ch == '\\' {
                let _ = self.bump();
                continue;
            }
            if ch == '{' {
                depth += 1;
            } else if ch == '}' {
                depth -= 1;
                if depth == 0 {
                    return;
                }
            }
        }
    }

    fn skip_choice(&mut self) {
        while let Some(ch) = self.bump() {
            if ch == '\\' {
                let _ = self.bump();
                continue;
            }
            // Malformed repeated choices may omit the final `|`; stop at the
            // closing brace just like `parse_choice_first_option`, otherwise
            // the skip would swallow the rest of the snippet.
            if ch == '}' {
                return;
            }
            if ch == '|' && self.peek() == Some('}') {
                self.pos += 1;
                return;
            }
        }
    }

    fn parse_choice_first_option(&mut self) {
        let mut first = true;
        while let Some(ch) = self.peek() {
            self.pos += 1;
            match ch {
                '\\' => {
                    if let Some(next) = self.bump() {
                        if first {
                            self.push_char(next);
                        }
                    }
                }
                ',' if first => {
                    first = false;
                }
                '|' => {
                    if self.peek() == Some('}') {
                        self.pos += 1;
                        return;
                    }
                }
                '}' => return,
                other => {
                    if first {
                        self.push_char(other);
                    }
                }
            }
        }
    }

    fn parse_transform_braced(&mut self) -> (String, String, String) {
        let (regex, _) = self.read_transform_part('/', false);
        let (format, found_slash) = self.read_transform_part('/', true);
        let options = if found_slash {
            let (options, _) = self.read_transform_part('}', false);
            options
        } else {
            if self.peek() == Some('}') {
                self.pos += 1;
            }
            String::new()
        };
        (regex, format, options)
    }

    fn read_transform_part(&mut self, delimiter: char, track_braces: bool) -> (String, bool) {
        let mut out = String::new();
        let mut depth = 0usize;
        while let Some(ch) = self.peek() {
            if track_braces && ch == '$' && self.peek_at(1) == Some('{') {
                out.push('$');
                out.push('{');
                self.pos += 2;
                depth += 1;
                continue;
            }
            if track_braces && ch == '}' && depth > 0 {
                out.push('}');
                self.pos += 1;
                depth -= 1;
                continue;
            }
            if ch == '\\' {
                self.pos += 1;
                if let Some(next) = self.bump() {
                    if next == delimiter || (track_braces && next == '}') {
                        out.push(next);
                    } else {
                        out.push('\\');
                        out.push(next);
                    }
                } else {
                    out.push('\\');
                }
                continue;
            }
            if ch == delimiter && depth == 0 {
                self.pos += 1;
                return (out, true);
            }
            if track_braces && ch == '}' && depth == 0 {
                return (out, false);
            }
            self.pos += 1;
            out.push(ch);
        }
        (out, false)
    }
}

/// Current UTC year from the system clock (civil-from-days conversion).
fn current_year() -> i64 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let z = secs.div_euclid(86_400) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 { y + 1 } else { y }
}

fn variable_value(name: &str, file_path: Option<&Path>) -> String {
    if name == "CURRENT_YEAR" {
        return current_year().to_string();
    }
    let Some(path) = file_path else {
        return String::new();
    };
    match name {
        "TM_FILENAME" => path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        "TM_FILENAME_BASE" => path
            .file_stem()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        "TM_DIRECTORY" => path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        "TM_FILEPATH" => path.to_string_lossy().into_owned(),
        _ => String::new(),
    }
}

fn words_of(value: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = value.chars().collect();
    for (i, ch) in chars.iter().copied().enumerate() {
        if !ch.is_alphanumeric() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }
        let prev = i.checked_sub(1).and_then(|idx| chars.get(idx)).copied();
        let next = chars.get(i + 1).copied();
        let boundary = ch.is_uppercase()
            && !current.is_empty()
            && (prev.is_some_and(|p| p.is_lowercase() || p.is_ascii_digit())
                || next.is_some_and(|n| n.is_lowercase()));
        if boundary && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        current.push(ch);
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn apply_named_transform(value: &str, name: &str) -> String {
    match name {
        "upcase" => value.to_uppercase(),
        "downcase" => value.to_lowercase(),
        "capitalize" => {
            let mut chars = value.chars();
            match chars.next() {
                Some(first) => {
                    let mut out: String = first.to_uppercase().collect();
                    out.push_str(&chars.as_str().to_lowercase());
                    out
                }
                None => String::new(),
            }
        }
        "pascalcase" => words_of(value)
            .into_iter()
            .map(|word| {
                let mut chars = word.chars();
                match chars.next() {
                    Some(first) => {
                        let mut out: String = first.to_uppercase().collect();
                        out.push_str(&chars.as_str().to_lowercase());
                        out
                    }
                    None => String::new(),
                }
            })
            .collect(),
        "camelcase" => {
            let mut words = words_of(value);
            if words.is_empty() {
                return String::new();
            }
            let first = words.remove(0).to_lowercase();
            let rest: String = words
                .into_iter()
                .map(|word| {
                    let mut chars = word.chars();
                    match chars.next() {
                        Some(ch) => {
                            let mut out: String = ch.to_uppercase().collect();
                            out.push_str(&chars.as_str().to_lowercase());
                            out
                        }
                        None => String::new(),
                    }
                })
                .collect();
            format!("{first}{rest}")
        }
        "snakecase" => words_of(value)
            .into_iter()
            .map(|word| word.to_lowercase())
            .collect::<Vec<_>>()
            .join("_"),
        "kebabcase" => words_of(value)
            .into_iter()
            .map(|word| word.to_lowercase())
            .collect::<Vec<_>>()
            .join("-"),
        _ => value.to_string(),
    }
}

fn expand_transform_format(caps: &fancy_regex::Captures<'_>, format: &str) -> String {
    let chars: Vec<char> = format.chars().collect();
    let mut out = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && i + 1 < chars.len() {
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if ch != '$' {
            out.push(ch);
            i += 1;
            continue;
        }
        if chars.get(i + 1) == Some(&'{') {
            let close = chars
                .iter()
                .enumerate()
                .skip(i + 2)
                .find(|(_, c)| **c == '}')
                .map(|(idx, _)| idx);
            if let Some(close) = close {
                let inner: String = chars[i + 2..close].iter().collect();
                if let Some((group, transform_name)) = inner.split_once(':') {
                    if let Ok(index) = group.trim().parse::<usize>() {
                        let captured = caps
                            .get(index)
                            .map(|m| m.as_str())
                            .unwrap_or("");
                        out.push_str(&apply_named_transform(
                            captured,
                            transform_name.trim().trim_start_matches('/'),
                        ));
                        i = close + 1;
                        continue;
                    }
                } else if let Ok(index) = inner.trim().parse::<usize>() {
                    if let Some(captured) = caps.get(index) {
                        out.push_str(captured.as_str());
                    }
                    i = close + 1;
                    continue;
                }
            }
        }
        if chars.get(i + 1).is_some_and(|c| c.is_ascii_digit()) {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            let index: usize = chars[i + 1..j].iter().collect::<String>().parse().unwrap_or(0);
            if let Some(captured) = caps.get(index) {
                out.push_str(captured.as_str());
            }
            i = j;
            continue;
        }
        out.push('$');
        i += 1;
    }
    out
}

/// Snippet transforms run on tab-stop edits, so cache a bounded set of
/// compiled patterns per thread instead of recompiling on every keystroke.
const MAX_TRANSFORM_REGEX_CACHE: usize = 16;
/// Keep untrusted snippet regexes from burning long backtracking searches.
const MAX_TRANSFORM_BACKTRACKS: usize = 100_000;

thread_local! {
    static TRANSFORM_REGEX_CACHE: RefCell<Vec<(String, bool, bool, bool, Option<Regex>)>> =
        const { RefCell::new(Vec::new()) };
}

fn cached_transform_regex(regex: &str, options: &str) -> Option<Regex> {
    let case_insensitive = options.contains('i');
    let multi_line = options.contains('m');
    let dot_matches_new_line = options.contains('s');
    TRANSFORM_REGEX_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(entry) = cache.iter().find(|entry| {
            entry.0 == regex
                && entry.1 == case_insensitive
                && entry.2 == multi_line
                && entry.3 == dot_matches_new_line
        }) {
            return entry.4.clone();
        }
        let mut builder = RegexBuilder::new(regex);
        builder
            .case_insensitive(case_insensitive)
            .multi_line(multi_line)
            .dot_matches_new_line(dot_matches_new_line)
            .backtrack_limit(MAX_TRANSFORM_BACKTRACKS);
        let compiled = builder.build().ok();
        if cache.len() >= MAX_TRANSFORM_REGEX_CACHE {
            cache.remove(0);
        }
        cache.push((
            regex.to_string(),
            case_insensitive,
            multi_line,
            dot_matches_new_line,
            compiled.clone(),
        ));
        compiled
    })
}

fn apply_transform(value: &str, regex: &str, format: &str, options: &str) -> String {
    let global = options.contains('g');
    let Some(re) = cached_transform_regex(regex, options) else {
        return value.to_string();
    };
    let mut out = String::new();
    let mut last = 0usize;
    let mut matched = false;
    for caps in re.captures_iter(value) {
        let Ok(caps) = caps else {
            // Backtrack limit or another runtime failure: leave the original
            // value untouched rather than returning partial output.
            return value.to_string();
        };
        let Some(whole) = caps.get(0) else {
            continue;
        };
        if !global && matched {
            break;
        }
        out.push_str(&value[last..whole.start()]);
        out.push_str(&expand_transform_format(&caps, format));
        last = whole.end();
        matched = true;
    }
    if !matched {
        return value.to_string();
    }
    out.push_str(&value[last..]);
    out
}

/// Apply a dynamic snippet transform to a tab-stop value.
pub fn apply_snippet_transform(
    value: &str,
    regex: &str,
    format: &str,
    options: &str,
) -> String {
    apply_transform(value, regex, format, options)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_placeholders_and_ordered_tab_stops() {
        let snippet = parse_snippet("fn ${1:name}($2) { $0 }", Some(Path::new("/tmp/main.rs")));
        assert_eq!(snippet.text, "fn name() {  }");
        let indices: Vec<usize> = snippet.stops.iter().map(|s| s.index).collect();
        assert_eq!(indices, vec![1, 2, 0]);
        assert_eq!((snippet.stops[0].start, snippet.stops[0].end), (3, 7));
        assert_eq!((snippet.stops[1].start, snippet.stops[1].end), (8, 8));
        assert_eq!(
            (snippet.stops[2].start, snippet.stops[2].end),
            (12, 12)
        );
    }

    #[test]
    fn supports_choices_escapes_and_file_variables() {
        let snippet = parse_snippet(
            "${1|one,two|} $TM_FILENAME \\$literal ${TM_FILENAME_BASE}",
            Some(Path::new("/tmp/demo.rs")),
        );
        assert_eq!(snippet.text, "one demo.rs $literal demo");
        assert_eq!(snippet.stops[0].index, 1);
        assert_eq!((snippet.stops[0].start, snippet.stops[0].end), (0, 3));
    }

    #[test]
    fn active_stops_follow_edits() {
        let mut active = ActiveSnippet {
            stops: vec![
                SnippetStop {
                    index: 1,
                    start: 3,
                    end: 7,
                },
                SnippetStop {
                    index: 2,
                    start: 8,
                    end: 8,
                },
            ],
            current: 0,
            mirrors: Vec::new(),
            values: HashMap::new(),
        };
        // Replace placeholder [3, 7) with one character.
        active.after_edit(3, 7, 1);
        assert_eq!((active.stops[0].start, active.stops[0].end), (4, 4));
        assert_eq!((active.stops[1].start, active.stops[1].end), (5, 5));
    }

    #[test]
    fn expands_nested_placeholders() {
        let snippet = parse_snippet(
            "fn ${1:${2:name}}(${3:arg})",
            Some(Path::new("/tmp/a.rs")),
        );
        assert_eq!(snippet.text, "fn name(arg)");
        let indices: Vec<usize> = snippet.stops.iter().map(|s| s.index).collect();
        assert_eq!(indices, vec![1, 2, 3, 0]);
        let stop1 = snippet.stops.iter().find(|s| s.index == 1).unwrap();
        let stop2 = snippet.stops.iter().find(|s| s.index == 2).unwrap();
        assert_eq!((stop1.start, stop1.end), (3, 7));
        assert_eq!((stop2.start, stop2.end), (3, 7));
    }

    #[test]
    fn mirrors_repeated_tab_stops() {
        let snippet = parse_snippet("${1:name} = $1;", None);
        assert_eq!(snippet.text, "name = name;");
        let indexes: Vec<usize> = snippet.stops.iter().map(|s| s.index).collect();
        assert_eq!(indexes, vec![1, 1, 0]);
        assert_eq!((snippet.stops[0].start, snippet.stops[0].end), (0, 4));
        assert_eq!((snippet.stops[1].start, snippet.stops[1].end), (7, 11));
    }

    #[test]
    fn current_year_comes_from_clock_and_deep_nesting_is_bounded() {
        let snippet = parse_snippet("${CURRENT_YEAR}", None);
        assert_eq!(snippet.text, current_year().to_string());
        assert!(snippet.text.len() == 4);

        let mut deep = String::new();
        for _ in 0..300 {
            deep.push_str("${1:");
        }
        deep.push('x');
        for _ in 0..300 {
            deep.push('}');
        }
        let parsed = parse_snippet(&deep, None);
        assert!(parsed.text.contains('x'));
    }

    #[test]
    fn malformed_repeated_choice_stops_at_its_closing_brace() {
        let snippet = parse_snippet("${1|a,b} ${1|c,d} tail", None);
        assert_eq!(snippet.text, "a a tail");
        let well_formed = parse_snippet("${1|a,b} ${1|c,d|} tail", None);
        assert_eq!(well_formed.text, "a a tail");
    }

    #[test]
    fn transform_regex_cache_and_backtrack_limit_keep_failures_bounded() {
        // Reusing the same pattern should reuse the compiled cache entry.
        for _ in 0..3 {
            assert_eq!(apply_transform("hello_world", "_", "+", "g"), "hello+world");
        }
        assert_eq!(apply_transform("abc", "(", "x", ""), "abc");
        let hostile = "a".repeat(40) + "b";
        let start = std::time::Instant::now();
        assert_eq!(apply_transform(&hostile, "(a+)+$", "x", ""), hostile);
        assert!(start.elapsed().as_millis() < 500);
    }

    #[test]
    fn applies_variable_and_stop_transforms() {
        let variable = parse_snippet(
            "${TM_FILENAME/(.*)\\..+$/${1:/upcase}/}",
            Some(Path::new("/tmp/hello_world.rs")),
        );
        assert_eq!(variable.text, "HELLO_WORLD");
        let stop = parse_snippet("${1:hello world} ${1/(.*)/${1:/pascalcase}/}", None);
        assert_eq!(stop.text, "hello world HelloWorld");
        assert_eq!(stop.mirrors.len(), 1);
        assert_eq!(stop.mirrors[0].index, 1);
        let other = parse_snippet(
            "${1:hello-world}/$1/${1/-/_/g}",
            None,
        );
        assert_eq!(other.text, "hello-world/hello-world/hello_world");
    }
}
