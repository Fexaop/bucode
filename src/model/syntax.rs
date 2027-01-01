//! Syntax highlighting backed by TextMate grammars.
//!
//! The grammars are the same TextMate `.tmLanguage` definitions VS Code-style
//! editors use, loaded from `syntect`'s default set plus `two-face`'s extras
//! (TypeScript/TSX, TOML, Swift, Dockerfile, Vue, Svelte...). Each grammar
//! produces scope stacks; scopes are mapped to the editor's token kinds so
//! colors stay controlled by the theme stylesheet.
//!
//! State is cached per line as `(ParseState, ScopeStack)` and computed lazily
//! from the nearest valid line. Tokenizing line N only parses lines since the
//! last cached one (typically just the edited line), so edits in a big file
//! don't re-lex the rest of it. Files above `MAX_SYNTAX_LINES` /
//! `MAX_SYNTAX_CHARS` skip tokenization entirely (like VS Code's large-file
//! limits).

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, RwLock};

use globset::{GlobBuilder, GlobMatcher};
use regex::Regex;
use syntect::parsing::{
    ParseState, Scope, ScopeStack, ScopeStackOp, SyntaxDefinition, SyntaxReference, SyntaxSet,
};

use super::rope::Rope;

/// Files bigger than this are not tokenized (rendered in the default color).
pub const MAX_SYNTAX_LINES: usize = 150_000;
pub const MAX_SYNTAX_CHARS: usize = 8_000_000;

/// When tokenizing jumps far ahead of the cached states (Ctrl+G to the middle
/// of a huge file), restart the grammar state at most this many lines before
/// the target instead of parsing everything from line 0 on the UI thread. A
/// multi-line construct crossing the resync point may be colored as if it
/// started fresh until the next state boundary.
const RESYNC_WINDOW: usize = 128;
const RESYNC_LINES: usize = 48;

/// Number of recent lines whose token vectors are kept. Scrolling and redraws
/// reuse them instead of re-running the grammar on every visible line.
const TOKEN_CACHE_LINES: usize = 512;

static SYNTAX_SET: LazyLock<Arc<SyntaxSet>> =
    LazyLock::new(|| Arc::new(two_face::syntax::extra_newlines()));

/// Eagerly initialize the shared built-in TextMate syntax set.
///
/// `SYNTAX_SET` decodes two-face's ~1 MB embedded grammar dump on first use.
/// Call this once from a background thread during startup to keep that
/// one-time cost off the UI thread; plain-text documents never force the load
/// themselves, and calls after the set is initialized are cheap no-ops.
pub fn prewarm() {
    let _ = &*SYNTAX_SET;
}

/// Metadata for a `contributes.languages` entry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LanguageSpec {
    pub id: String,
    pub aliases: Vec<String>,
    pub extensions: Vec<String>,
    pub filenames: Vec<String>,
    pub filename_patterns: Vec<String>,
    pub configuration: Option<PathBuf>,
}

/// Metadata for a `contributes.grammars` entry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GrammarSpec {
    pub language: Option<String>,
    pub scope_name: String,
    pub path: PathBuf,
}

/// One auto-closing pair from a language configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoClosingPair {
    pub open: String,
    pub close: String,
}

/// Compiled indentation rules from a language configuration.
#[derive(Clone, Debug, Default)]
pub struct IndentationRules {
    pub increase_indent: Option<Regex>,
    pub decrease_indent: Option<Regex>,
    pub indent_next_line: Option<Regex>,
    pub unindented_line: Option<Regex>,
}

/// What pressing Enter should do with indentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndentAction {
    None,
    Indent,
    IndentOutdent,
    Outdent,
}

impl Default for IndentAction {
    fn default() -> Self {
        IndentAction::None
    }
}

/// Compiled `action` of an `onEnterRules` entry.
#[derive(Clone, Debug, Default)]
pub struct EnterAction {
    pub indent_action: IndentAction,
    pub append_text: Option<String>,
    pub remove_text: usize,
}

/// One compiled `onEnterRules` entry.
#[derive(Clone, Debug)]
pub struct OnEnterRule {
    pub before_text: Regex,
    pub after_text: Option<Regex>,
    pub previous_line_text: Option<Regex>,
    pub action: EnterAction,
}

/// Compiled, effective language configuration (manifest merged with any
/// runtime `languages.setLanguageConfiguration` override).
#[derive(Clone, Debug, Default)]
pub struct LanguageConfiguration {
    pub line_comment: Option<&'static str>,
    pub line_comment_no_indent: bool,
    pub block_comment: Option<(String, String)>,
    pub brackets: Option<Vec<(String, String)>>,
    pub auto_closing_pairs: Option<Vec<AutoClosingPair>>,
    pub word_pattern: Option<Regex>,
    pub indentation_rules: Option<IndentationRules>,
    pub on_enter_rules: Vec<OnEnterRule>,
}

struct CustomLanguageInfo {
    id: String,
    name: String,
    badge: String,
}

#[derive(Default)]
struct LanguageRegistry {
    custom: Vec<CustomLanguageInfo>,
    by_id: HashMap<String, u32>,
    by_ext: HashMap<String, u32>,
    by_filename: HashMap<String, u32>,
    patterns: Vec<(GlobMatcher, u32)>,
    grammar_scope_by_lang: HashMap<String, String>,
    pending_grammars: HashMap<String, PathBuf>,
    loaded_grammar_defs: Vec<SyntaxDefinition>,
    loaded_grammar_scopes: HashSet<String>,
    attempted_grammar_scopes: HashSet<String>,
    custom_syntax_set: Option<Arc<SyntaxSet>>,
    manifest_configurations: HashMap<String, serde_json::Value>,
    runtime_configurations: HashMap<String, serde_json::Value>,
    compiled_configurations: HashMap<String, Arc<LanguageConfiguration>>,
    /// Exact conflict diagnostics already emitted in this run. Re-registering
    /// extensions (host restart, repeated Ready/reload) must not flood stderr
    /// with identical warnings while still reporting every distinct conflict.
    reported_conflicts: HashSet<String>,
}

static LANGUAGE_REGISTRY: LazyLock<RwLock<LanguageRegistry>> =
    LazyLock::new(|| RwLock::new(LanguageRegistry::default()));

/// Deduplicated interning for the few public APIs that still return
/// `&'static str`. Re-registering or recompiling identical language metadata
/// reuses the existing allocation instead of leaking a new copy every time.
fn intern_str(value: &str) -> &'static str {
    static INTERNED: LazyLock<Mutex<HashSet<&'static str>>> =
        LazyLock::new(|| Mutex::new(HashSet::new()));
    let mut set = INTERNED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = set.get(value) {
        return existing;
    }
    let leaked: &'static str = Box::leak(value.to_string().into_boxed_str());
    set.insert(leaked);
    leaked
}

fn read_language_configuration_value(path: &Path) -> Option<serde_json::Value> {
    // Extension-provided: reject non-regular/oversized files before parsing.
    let raw = super::read_text_file_limited(path, super::MAX_WORKSPACE_TEXT_BYTES).ok()?;
    let value = super::settings::parse_jsonc_ast(&raw).ok()??;
    value.is_object().then_some(value)
}

fn normalize_line_comment(raw: &str) -> Option<String> {
    let trimmed = raw.trim_end();
    if trimmed.is_empty() {
        None
    } else {
        Some(format!("{trimmed} "))
    }
}

fn regex_source(value: &serde_json::Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        return Some(text.to_string());
    }
    let obj = value.as_object()?;
    obj.get("source").and_then(serde_json::Value::as_str).map(str::to_string)
}

fn compile_regex(source: &str) -> Option<Regex> {
    Regex::new(source).ok()
}

fn parse_string_pair(value: &serde_json::Value) -> Option<(String, String)> {
    let pair = value.as_array()?;
    if pair.len() < 2 {
        return None;
    }
    let open = pair[0].as_str()?.to_string();
    let close = pair[1].as_str()?.to_string();
    if open.is_empty() && close.is_empty() {
        return None;
    }
    Some((open, close))
}

fn parse_on_enter_rule(value: &serde_json::Value) -> Option<OnEnterRule> {
    let obj = value.as_object()?;
    let before_text = compile_regex(&regex_source(obj.get("beforeText")?)?)?;
    let after_text = match obj.get("afterText") {
        Some(value) => Some(compile_regex(&regex_source(value)?)?),
        None => None,
    };
    let previous_line_text = match obj.get("previousLineText") {
        Some(value) => Some(compile_regex(&regex_source(value)?)?),
        None => None,
    };
    let action_obj = obj.get("action")?.as_object()?;
    let indent_action = match action_obj
        .get("indentAction")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0)
    {
        1 => IndentAction::Indent,
        2 => IndentAction::IndentOutdent,
        3 => IndentAction::Outdent,
        _ => IndentAction::None,
    };
    let append_text = action_obj
        .get("appendText")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let remove_text = action_obj
        .get("removeText")
        .and_then(serde_json::Value::as_f64)
        .unwrap_or(0.0)
        .max(0.0) as usize;
    Some(OnEnterRule {
        before_text,
        after_text,
        previous_line_text,
        action: EnterAction {
            indent_action,
            append_text,
            remove_text,
        },
    })
}

fn compile_language_configuration(value: &serde_json::Value) -> LanguageConfiguration {
    let mut out = LanguageConfiguration::default();
    let Some(obj) = value.as_object() else {
        return out;
    };
    if let Some(comments) = obj.get("comments").and_then(serde_json::Value::as_object) {
        if let Some(line_comment) = comments.get("lineComment") {
            if let Some(text) = line_comment.as_str() {
                out.line_comment = normalize_line_comment(text).map(|s| intern_str(&s));
            } else if let Some(rule) = line_comment.as_object() {
                if let Some(text) = rule.get("comment").and_then(serde_json::Value::as_str) {
                    out.line_comment = normalize_line_comment(text).map(|s| intern_str(&s));
                }
                out.line_comment_no_indent = rule
                    .get("noIndent")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
            }
        }
        if let Some(pair) = comments
            .get("blockComment")
            .and_then(parse_string_pair)
        {
            out.block_comment = Some(pair);
        }
    }
    if let Some(brackets) = obj.get("brackets").and_then(serde_json::Value::as_array) {
        out.brackets = Some(brackets.iter().filter_map(parse_string_pair).collect());
    }
    if let Some(pairs) = obj
        .get("autoClosingPairs")
        .and_then(serde_json::Value::as_array)
    {
        let parsed = pairs
            .iter()
            .filter_map(|item| {
                if let Some(pair) = parse_string_pair(item) {
                    return Some(AutoClosingPair {
                        open: pair.0,
                        close: pair.1,
                    });
                }
                let item = item.as_object()?;
                let open = item.get("open")?.as_str()?.to_string();
                let close = item.get("close")?.as_str()?.to_string();
                if open.is_empty() && close.is_empty() {
                    return None;
                }
                Some(AutoClosingPair { open, close })
            })
            .collect();
        out.auto_closing_pairs = Some(parsed);
    }
    if let Some(source) = obj.get("wordPattern").and_then(regex_source) {
        out.word_pattern = compile_regex(&source);
    }
    if let Some(rules) = obj
        .get("indentationRules")
        .and_then(serde_json::Value::as_object)
    {
        let regex = |key: &str| {
            rules
                .get(key)
                .and_then(regex_source)
                .and_then(|source| compile_regex(&source))
        };
        out.indentation_rules = Some(IndentationRules {
            increase_indent: regex("increaseIndentPattern"),
            decrease_indent: regex("decreaseIndentPattern"),
            indent_next_line: regex("indentNextLinePattern"),
            unindented_line: regex("unIndentedLinePattern"),
        });
    }
    if let Some(rules) = obj.get("onEnterRules").and_then(serde_json::Value::as_array) {
        out.on_enter_rules = rules.iter().filter_map(parse_on_enter_rule).collect();
    }
    out
}

fn merge_configuration_value(
    base: Option<&serde_json::Value>,
    overlay: Option<&serde_json::Value>,
) -> Option<serde_json::Value> {
    match (base, overlay) {
        (None, None) => None,
        (Some(base), None) => Some(base.clone()),
        (None, Some(overlay)) => Some(overlay.clone()),
        (Some(base), Some(overlay)) => {
            let mut merged = base.clone();
            if let (Some(base_obj), Some(overlay_obj)) =
                (merged.as_object_mut(), overlay.as_object())
            {
                for (key, value) in overlay_obj {
                    if matches!(key.as_str(), "comments" | "indentationRules") {
                        if let (Some(base_nested), Some(overlay_nested)) = (
                            base_obj.get_mut(key).and_then(serde_json::Value::as_object_mut),
                            value.as_object(),
                        ) {
                            for (nested_key, nested_value) in overlay_nested {
                                base_nested.insert(nested_key.clone(), nested_value.clone());
                            }
                            continue;
                        }
                    }
                    base_obj.insert(key.clone(), value.clone());
                }
            } else {
                merged = overlay.clone();
            }
            Some(merged)
        }
    }
}

fn effective_configuration_value(
    reg: &LanguageRegistry,
    key: &str,
) -> Option<serde_json::Value> {
    merge_configuration_value(
        reg.manifest_configurations.get(key),
        reg.runtime_configurations.get(key),
    )
}

fn make_badge(id: &str, name: &str) -> String {
    let source = if name.trim().is_empty() { id } else { name };
    let words: Vec<&str> = source
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if words.len() <= 1 {
        let word = words.first().copied().unwrap_or(source);
        let mut out = String::new();
        for ch in word.chars().take(2) {
            out.extend(ch.to_uppercase());
        }
        return if out.is_empty() { "?".to_string() } else { out };
    }
    let mut out = String::new();
    for word in words {
        if let Some(ch) = word.chars().next() {
            out.extend(ch.to_uppercase());
            if out.chars().count() >= 3 {
                break;
            }
        }
    }
    if out.is_empty() {
        "?".to_string()
    } else {
        out
    }
}

fn compile_filename_pattern(pattern: &str) -> Option<GlobMatcher> {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return None;
    }
    let glob = GlobBuilder::new(pattern)
        .case_insensitive(true)
        .literal_separator(true)
        .backslash_escape(false)
        .empty_alternates(true)
        .allow_unclosed_class(false)
        .build()
        .ok()?;
    Some(glob.compile_matcher())
}

/// Grammars come from extension packages and are untrusted: bound the file
/// before parsing so a huge or special file cannot exhaust memory or block.
const MAX_GRAMMAR_BYTES: u64 = 16 * 1024 * 1024;

fn read_grammar_bytes(path: &Path) -> Result<Vec<u8>, String> {
    let meta = fs::metadata(path).map_err(|e| format!("{e}"))?;
    if !meta.file_type().is_file() {
        return Err("grammar path is not a regular file".to_string());
    }
    if meta.len() > MAX_GRAMMAR_BYTES {
        return Err(format!("grammar exceeds {MAX_GRAMMAR_BYTES} bytes"));
    }
    let file = fs::File::open(path).map_err(|e| format!("{e}"))?;
    let meta = file.metadata().map_err(|e| format!("{e}"))?;
    if !meta.file_type().is_file() {
        return Err("grammar path is not a regular file".to_string());
    }
    if meta.len() > MAX_GRAMMAR_BYTES {
        return Err(format!("grammar exceeds {MAX_GRAMMAR_BYTES} bytes"));
    }
    let mut bytes = Vec::with_capacity(meta.len().min(64 * 1024) as usize);
    file.take(MAX_GRAMMAR_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{e}"))?;
    if bytes.len() as u64 > MAX_GRAMMAR_BYTES {
        return Err(format!("grammar exceeds {MAX_GRAMMAR_BYTES} bytes"));
    }
    Ok(bytes)
}

fn load_grammar_json(path: &Path) -> Result<serde_json::Value, String> {
    let bytes = read_grammar_bytes(path)?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let trimmed = text.trim_start();
    if trimmed.starts_with("bplist")
        || trimmed.starts_with("<?xml")
        || text.contains("<plist")
    {
        let value = plist::Value::from_reader(std::io::Cursor::new(&bytes))
            .map_err(|e| format!("{e}"))?;
        serde_json::to_value(&value).map_err(|e| format!("{e}"))
    } else {
        super::settings::parse_jsonc_ast(&text)?
            .ok_or_else(|| "expected a JSON value".to_string())
    }
}

fn is_sublime_syntax(value: &serde_json::Value) -> bool {
    value.get("scope").and_then(serde_json::Value::as_str).is_some()
        && value
            .get("contexts")
            .and_then(serde_json::Value::as_object)
            .is_some()
}

/// Sanitize a raw Sublime-syntax JSON value in place: drop includes that
/// point at scopes outside the allowed set (self or in-progress grammars can
/// otherwise form cross-grammar cycles) and break local context include
/// cycles, matching the TextMate converter's guarantees.
fn sanitize_sublime_syntax(
    value: &mut serde_json::Value,
    self_scope: &str,
    known_scopes: &HashSet<String>,
) {
    let Some(contexts) = value.get_mut("contexts").and_then(|c| c.as_object_mut()) else {
        return;
    };
    let mut names: Vec<String> = contexts.keys().cloned().collect();
    names.sort();
    let present: HashSet<String> = names.iter().cloned().collect();
    let index: HashMap<String, usize> = names
        .iter()
        .enumerate()
        .map(|(i, name)| (name.clone(), i))
        .collect();
    fn collect_includes(value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                if let Some(raw) = map.get("include").and_then(serde_json::Value::as_str) {
                    out.push(raw.trim().to_string());
                }
                for child in map.values() {
                    collect_includes(child, out);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    collect_includes(item, out);
                }
            }
            _ => {}
        }
    }
    let mut edges: Vec<Vec<String>> = Vec::with_capacity(names.len());
    for name in &names {
        let mut includes = Vec::new();
        if let Some(ctx) = contexts.get(name) {
            collect_includes(ctx, &mut includes);
        }
        let mut local = Vec::new();
        for raw in includes {
            let base = raw.split('#').next().unwrap_or("").trim();
            if base.is_empty()
                || base.starts_with("scope:")
                || base.ends_with(".sublime-syntax")
            {
                continue;
            }
            if present.contains(base) {
                local.push(base.to_string());
            }
        }
        edges.push(local);
    }
    let mut drop_targets: Vec<HashSet<String>> = vec![HashSet::new(); names.len()];
    let mut color = vec![0u8; names.len()];
    for start in 0..names.len() {
        if color[start] != 0 {
            continue;
        }
        color[start] = 1;
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
        while let Some(frame) = stack.last_mut() {
            let node = frame.0;
            let Some(target_name) = edges[node].get(frame.1).cloned() else {
                color[node] = 2;
                stack.pop();
                continue;
            };
            frame.1 += 1;
            let Some(&target) = index.get(&target_name) else {
                continue;
            };
            match color[target] {
                0 => {
                    color[target] = 1;
                    stack.push((target, 0));
                }
                1 => {
                    drop_targets[node].insert(target_name);
                }
                _ => {}
            }
        }
    }
    fn include_allowed(
        raw: &str,
        source: Option<&str>,
        drop_targets: Option<&HashSet<String>>,
        present: &HashSet<String>,
        self_scope: &str,
        known_scopes: &HashSet<String>,
    ) -> bool {
        let raw = raw.trim();
        if raw.is_empty() {
            return false;
        }
        let base = raw.split('#').next().unwrap_or("").trim();
        if let Some(scope) = base.strip_prefix("scope:") {
            return scope != self_scope && known_scopes.contains(scope);
        }
        if base.ends_with(".sublime-syntax") {
            return false;
        }
        if !present.contains(base) {
            return false;
        }
        if let Some(drops) = drop_targets {
            if drops.contains(base) {
                return false;
            }
        }
        let _ = source;
        true
    }
    fn filter_value(
        value: &mut serde_json::Value,
        source: Option<&str>,
        drop_targets: Option<&HashSet<String>>,
        present: &HashSet<String>,
        self_scope: &str,
        known_scopes: &HashSet<String>,
    ) {
        match value {
            serde_json::Value::Array(items) => {
                items.retain_mut(|item| {
                    if let Some(map) = item.as_object() {
                        if let Some(raw) = map.get("include").and_then(|v| v.as_str()) {
                            if !include_allowed(
                                raw,
                                source,
                                drop_targets,
                                present,
                                self_scope,
                                known_scopes,
                            ) {
                                return false;
                            }
                        }
                    }
                    filter_value(
                        item,
                        source,
                        drop_targets,
                        present,
                        self_scope,
                        known_scopes,
                    );
                    true
                });
            }
            serde_json::Value::Object(map) => {
                if let Some(raw) = map.get("include").and_then(|v| v.as_str()) {
                    if !include_allowed(
                        raw,
                        source,
                        drop_targets,
                        present,
                        self_scope,
                        known_scopes,
                    ) {
                        map.remove("include");
                    }
                }
                for child in map.values_mut() {
                    filter_value(
                        child,
                        source,
                        drop_targets,
                        present,
                        self_scope,
                        known_scopes,
                    );
                }
            }
            _ => {}
        }
    }
    for (i, name) in names.iter().enumerate() {
        let drops = drop_targets.get(i).filter(|d| !d.is_empty());
        if let Some(ctx) = contexts.get_mut(name) {
            filter_value(
                ctx,
                Some(name),
                drops,
                &present,
                self_scope,
                known_scopes,
            );
        }
    }
}

fn grammar_definition_from_value(
    value: &mut serde_json::Value,
    scope: &str,
    known_scopes: &HashSet<String>,
) -> Result<SyntaxDefinition, String> {
    if is_sublime_syntax(value) {
        let self_scope = value
            .get("scope")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(scope)
            .to_string();
        sanitize_sublime_syntax(value, &self_scope, known_scopes);
        let content = serde_json::to_string(value).map_err(|e| format!("{e}"))?;
        SyntaxDefinition::load_from_str(&content, true, Some(scope)).map_err(|e| format!("{e}"))
    } else {
        super::textmate::convert_textmate(value, scope, scope, known_scopes)
    }
}

fn collect_included_scopes(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(raw) = map.get("include").and_then(serde_json::Value::as_str) {
                let raw = raw.trim();
                if !raw.starts_with('#') && !raw.starts_with('$') {
                    let raw = raw.strip_prefix("scope:").unwrap_or(raw);
                    let base = raw.split('#').next().unwrap_or("").trim();
                    if !base.is_empty() && !base.starts_with('$') {
                        out.push(base.to_string());
                    }
                }
            }
            for child in map.values() {
                collect_included_scopes(child, out);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_included_scopes(item, out);
            }
        }
        _ => {}
    }
}

impl LanguageRegistry {
    /// Print a conflict diagnostic once per run; distinct messages still print.
    fn warn_conflict_once(&mut self, message: String) -> bool {
        if !self.reported_conflicts.insert(message.clone()) {
            return false;
        }
        eprintln!("{message}");
        true
    }

    fn register_language(&mut self, spec: &LanguageSpec) {
        let id = spec.id.trim();
        if id.is_empty() {
            return;
        }
        let key = id.to_lowercase();
        let idx = if let Some(&existing) = self.by_id.get(&key) {
            existing
        } else {
            let idx = self.custom.len() as u32;
            self.custom.push(CustomLanguageInfo {
                id: String::new(),
                name: String::new(),
                badge: String::new(),
            });
            idx
        };
        let aliases: Vec<String> = spec
            .aliases
            .iter()
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty())
            .collect();
        let name = aliases
            .first()
            .cloned()
            .unwrap_or_else(|| id.to_string());
        match spec
            .configuration
            .as_deref()
            .and_then(read_language_configuration_value)
        {
            Some(value) => {
                self.manifest_configurations.insert(key.clone(), value);
            }
            None => {
                self.manifest_configurations.remove(&key);
            }
        }
        self.compiled_configurations.remove(&key);
        // Extensions routinely re-contribute built-in language ids (json, xml,
        // rust, ...). Built-ins intentionally take precedence, so that expected
        // collision is kept quiet; only actionable extension-vs-extension
        // conflicts are diagnosed below.
        self.custom[idx as usize] = CustomLanguageInfo {
            id: id.to_string(),
            name,
            badge: make_badge(id, aliases.first().map(String::as_str).unwrap_or(id)),
        };
        self.by_id.insert(key, idx);
        self.by_ext.retain(|_, v| *v != idx);
        self.by_filename.retain(|_, v| *v != idx);
        self.patterns.retain(|(_, v)| *v != idx);
        for raw in &spec.extensions {
            let ext = raw.trim().trim_start_matches('.').to_lowercase();
            if !ext.is_empty() {
                // Built-in extension ownership intentionally wins; keep this
                // expected collision silent while still warning when one
                // extension claims another extension's extension.
                if let Some(&owner) = self.by_ext.get(&ext) {
                    if owner != idx {
                        let owner_id = self
                            .custom
                            .get(owner as usize)
                            .map(|info| info.id.as_str())
                            .unwrap_or("?")
                            .to_string();
                        self.warn_conflict_once(format!(
                            "bucode: contributed language '{}' extension '.{}' conflicts with language '{}'",
                            id, ext, owner_id
                        ));
                    }
                }
                self.by_ext.insert(ext, idx);
            }
        }
        for raw in &spec.filenames {
            let filename = raw.trim().to_lowercase();
            if !filename.is_empty() {
                if let Some(&owner) = self.by_filename.get(&filename) {
                    if owner != idx {
                        let owner_id = self
                            .custom
                            .get(owner as usize)
                            .map(|info| info.id.as_str())
                            .unwrap_or("?")
                            .to_string();
                        self.warn_conflict_once(format!(
                            "bucode: contributed language '{}' filename '{}' conflicts with language '{}'",
                            id, filename, owner_id
                        ));
                    }
                }
                self.by_filename.insert(filename, idx);
            }
        }
        for raw in &spec.filename_patterns {
            if let Some(matcher) = compile_filename_pattern(raw) {
                self.patterns.push((matcher, idx));
            }
        }
    }

    fn match_path(&self, path: &Path) -> Option<u32> {
        let filename = path.file_name()?.to_string_lossy();
        if let Some(&idx) = self.by_filename.get(&filename.to_lowercase()) {
            return Some(idx);
        }
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            if let Some(&idx) = self.by_ext.get(&ext.to_lowercase()) {
                return Some(idx);
            }
        }
        let full = path.to_string_lossy();
        for (matcher, idx) in self.patterns.iter().rev() {
            if matcher.is_match(filename.as_ref()) || matcher.is_match(full.as_ref()) {
                return Some(*idx);
            }
        }
        None
    }
}

/// Register language and grammar contributions from enabled extensions.
/// Language metadata updates immediately; grammar files are loaded lazily the
/// first time a language needs its syntax. Loading every installed grammar up
/// front is expensive (large TypeScript/JS grammars take seconds to compile),
/// so only the grammars actually used are converted and linked.
pub fn register_extension_languages(languages: &[LanguageSpec], grammars: &[GrammarSpec]) {
    let mut reg = LANGUAGE_REGISTRY
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for spec in languages {
        reg.register_language(spec);
    }
    for spec in grammars {
        let scope = spec.scope_name.trim();
        if scope.is_empty() {
            continue;
        }
        reg.pending_grammars
            .entry(scope.to_string())
            .or_insert_with(|| spec.path.clone());
        if let Some(lang) = spec
            .language
            .as_deref()
            .map(str::trim)
            .filter(|l| !l.is_empty())
        {
            reg.grammar_scope_by_lang
                .insert(lang.to_lowercase(), scope.to_string());
        }
    }
}

/// Apply (or clear, with `None`) a runtime language configuration override for
/// `language_id`. The override is merged field-by-field over the language's
/// manifest configuration and takes effect immediately for open documents.
pub fn set_runtime_language_configuration(
    language_id: &str,
    configuration: Option<serde_json::Value>,
) {
    let key = language_id.trim().to_lowercase();
    if key.is_empty() {
        return;
    }
    let mut reg = LANGUAGE_REGISTRY
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match configuration {
        Some(value) if value.is_object() => {
            reg.runtime_configurations.insert(key.clone(), value);
        }
        _ => {
            reg.runtime_configurations.remove(&key);
        }
    }
    reg.compiled_configurations.remove(&key);
}

/// Drop all runtime language configuration overrides (extension host exit or
/// workspace reset).
pub fn clear_runtime_language_configurations() {
    let mut reg = LANGUAGE_REGISTRY
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if reg.runtime_configurations.is_empty() {
        return;
    }
    reg.runtime_configurations.clear();
    reg.compiled_configurations.clear();
}

fn rebuild_custom_syntax_set(reg: &mut LanguageRegistry) {
    // `into_builder` consumes an owned SyntaxSet: clone the already-decoded
    // shared base rather than deserializing two-face's dump a second time.
    let mut builder = (**SYNTAX_SET).clone().into_builder();
    for def in &reg.loaded_grammar_defs {
        builder.add(def.clone());
    }
    let built = builder.build();
    let unlinked = built.find_unlinked_contexts();
    if !unlinked.is_empty() {
        eprintln!("bucode: unlinked grammar contexts: {unlinked:?}");
    }
    reg.custom_syntax_set = Some(Arc::new(built));
}

fn ensure_grammar_scope_loaded(reg: &mut LanguageRegistry, target_scope: &str) {
    if reg.loaded_grammar_scopes.contains(target_scope)
        || reg.attempted_grammar_scopes.contains(target_scope)
    {
        return;
    }
    let mut known_scopes: HashSet<String> = SYNTAX_SET
        .syntaxes()
        .iter()
        .map(|syntax| syntax.scope.build_string())
        .collect();
    known_scopes.extend(reg.loaded_grammar_scopes.iter().cloned());
    known_scopes.extend(reg.pending_grammars.keys().cloned());

    fn load_scope(
        reg: &mut LanguageRegistry,
        scope: &str,
        known_scopes: &HashSet<String>,
        in_progress: &mut HashSet<String>,
        loaded_any: &mut bool,
    ) {
        if reg.loaded_grammar_scopes.contains(scope)
            || reg.attempted_grammar_scopes.contains(scope)
        {
            return;
        }
        let Some(path) = reg.pending_grammars.get(scope).cloned() else {
            return;
        };
        reg.attempted_grammar_scopes.insert(scope.to_string());
        in_progress.insert(scope.to_string());
        let mut value = match load_grammar_json(&path) {
            Ok(value) => value,
            Err(err) => {
                eprintln!(
                    "bucode: failed to load grammar {} for {scope}: {err}",
                    path.display()
                );
                in_progress.remove(scope);
                return;
            }
        };
        let mut dependencies = Vec::new();
        collect_included_scopes(&value, &mut dependencies);
        for dep in dependencies {
            if dep != scope && reg.pending_grammars.contains_key(&dep) {
                load_scope(reg, &dep, known_scopes, in_progress, loaded_any);
            }
        }
        // Do not let a grammar include scopes that are still on the load
        // stack (including itself): mutual includes would form a cycle that
        // syntect's recursive include follower does not detect.
        let mut conversion_known = known_scopes.clone();
        for pending in in_progress.iter() {
            conversion_known.remove(pending);
        }
        let result = grammar_definition_from_value(&mut value, scope, &conversion_known);
        in_progress.remove(scope);
        match result {
            Ok(def) => {
                let loaded_scope = def.scope.build_string();
                reg.loaded_grammar_scopes.insert(loaded_scope);
                reg.loaded_grammar_defs.push(def);
                *loaded_any = true;
            }
            Err(err) => {
                eprintln!(
                    "bucode: failed to load grammar {} for {scope}: {err}",
                    path.display()
                );
            }
        }
    }

    let mut loaded_any = false;
    let mut in_progress = HashSet::new();
    load_scope(reg, target_scope, &known_scopes, &mut in_progress, &mut loaded_any);
    if loaded_any {
        rebuild_custom_syntax_set(reg);
    }
}

fn syntax_for_language(lang: Language) -> Option<(Arc<SyntaxSet>, SyntaxReference)> {
    if lang == Language::Plain {
        return None;
    }
    let (custom_id, lang_id, grammar_scope) = {
        let reg = LANGUAGE_REGISTRY
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let custom_id = match lang {
            Language::Custom(idx) => reg
                .custom
                .get(idx as usize)
                .map(|info| (info.id.clone(), idx as usize)),
            _ => None,
        };
        let lang_id: Option<String> = match &custom_id {
            Some((id, _)) => Some(id.clone()),
            None => lang.lsp_id().map(str::to_string),
        };
        let grammar_scope = lang_id.as_deref().and_then(|id| {
            reg.grammar_scope_by_lang
                .get(&id.to_lowercase())
                .cloned()
        });
        (custom_id, lang_id, grammar_scope)
    };
    if let Some(scope) = grammar_scope.as_deref() {
        let need_load = {
            let reg = LANGUAGE_REGISTRY
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            !reg.loaded_grammar_scopes.contains(scope)
                && !reg.attempted_grammar_scopes.contains(scope)
                && reg.pending_grammars.contains_key(scope)
        };
        if need_load {
            let mut reg = LANGUAGE_REGISTRY
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            ensure_grammar_scope_loaded(&mut reg, scope);
        }
    }
    let reg = LANGUAGE_REGISTRY
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(ref id) = lang_id {
        if let Some(scope_name) = reg.grammar_scope_by_lang.get(&id.to_lowercase()) {
            if let Some(set) = reg.custom_syntax_set.as_ref() {
                if let Ok(scope) = Scope::new(scope_name) {
                    if let Some(syntax) = set.find_syntax_by_scope(scope) {
                        return Some((Arc::clone(set), syntax.clone()));
                    }
                }
            }
        }
        if custom_id.is_some() {
            if let Some(set) = reg.custom_syntax_set.as_ref() {
                if let Ok(scope) = Scope::new(id) {
                    if let Some(syntax) = set.find_syntax_by_scope(scope) {
                        return Some((Arc::clone(set), syntax.clone()));
                    }
                }
                if let Some(syntax) = set.find_syntax_by_token(id) {
                    return Some((Arc::clone(set), syntax.clone()));
                }
            }
            if let Ok(scope) = Scope::new(id) {
                if let Some(syntax) = SYNTAX_SET.find_syntax_by_scope(scope) {
                    return Some((Arc::clone(&SYNTAX_SET), syntax.clone()));
                }
            }
            if let Some(syntax) = SYNTAX_SET.find_syntax_by_token(id) {
                return Some((Arc::clone(&SYNTAX_SET), syntax.clone()));
            }
        }
    }
    if let Some(ext) = lang.grammar_extension() {
        if let Some(syntax) = SYNTAX_SET.find_syntax_by_extension(ext) {
            return Some((Arc::clone(&SYNTAX_SET), syntax.clone()));
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Language {
    Rust,
    Python,
    JavaScript,
    TypeScript,
    Json,
    Toml,
    Yaml,
    Markdown,
    C,
    Cpp,
    Go,
    Java,
    Html,
    Css,
    Shell,
    Ruby,
    Php,
    Sql,
    Lua,
    CSharp,
    Swift,
    Xml,
    Plain,
    /// A language contributed by an extension (index into the registry).
    Custom(u32),
}

impl Language {
    /// Built-in languages in the order shown by the language picker.
    pub const BUILTINS: [Language; 23] = [
        Language::Plain,
        Language::Rust,
        Language::Python,
        Language::JavaScript,
        Language::TypeScript,
        Language::Json,
        Language::Toml,
        Language::Yaml,
        Language::Markdown,
        Language::C,
        Language::Cpp,
        Language::Go,
        Language::Java,
        Language::Html,
        Language::Css,
        Language::Shell,
        Language::Ruby,
        Language::Php,
        Language::Sql,
        Language::Lua,
        Language::CSharp,
        Language::Swift,
        Language::Xml,
    ];

    /// Every selectable language: built-ins followed by extension-contributed
    /// languages currently registered.
    pub fn all() -> Vec<Language> {
        let mut out = Self::BUILTINS.to_vec();
        let reg = LANGUAGE_REGISTRY
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        out.extend((0..reg.custom.len() as u32).map(Language::Custom));
        out
    }

    /// Stable identifier suitable for session metadata; `plaintext` is the
    /// VS Code id for the plain-text language.
    pub fn id(self) -> &'static str {
        self.lsp_id().unwrap_or("plaintext")
    }

    fn builtin_from_path(path: &Path) -> Option<Language> {
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let dockerfile = file_name.eq_ignore_ascii_case("dockerfile")
            || (file_name
                .get(..11)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("dockerfile"))
                && file_name.as_bytes().get(11) == Some(&b'.'));
        if dockerfile {
            // No dedicated badge; Dockerfile grammars exist in two-face and
            // the Shell badge is the closest fit.
            return Some(Language::Shell);
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        Self::builtin_from_extension(ext)
    }

    fn builtin_from_extension(ext: &str) -> Option<Language> {
        if ext.is_empty() {
            return None;
        }
        Some(if ext.eq_ignore_ascii_case("rs") {
            Language::Rust
        } else if ext.eq_ignore_ascii_case("py")
            || ext.eq_ignore_ascii_case("pyi")
            || ext.eq_ignore_ascii_case("pyw")
        {
            Language::Python
        } else if ext.eq_ignore_ascii_case("js")
            || ext.eq_ignore_ascii_case("jsx")
            || ext.eq_ignore_ascii_case("mjs")
            || ext.eq_ignore_ascii_case("cjs")
        {
            Language::JavaScript
        } else if ext.eq_ignore_ascii_case("ts")
            || ext.eq_ignore_ascii_case("tsx")
            || ext.eq_ignore_ascii_case("mts")
            || ext.eq_ignore_ascii_case("cts")
        {
            Language::TypeScript
        } else if ext.eq_ignore_ascii_case("json")
            || ext.eq_ignore_ascii_case("jsonc")
            || ext.eq_ignore_ascii_case("json5")
        {
            Language::Json
        } else if ext.eq_ignore_ascii_case("toml") {
            Language::Toml
        } else if ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml") {
            Language::Yaml
        } else if ext.eq_ignore_ascii_case("md")
            || ext.eq_ignore_ascii_case("markdown")
            || ext.eq_ignore_ascii_case("mdx")
        {
            Language::Markdown
        } else if ext.eq_ignore_ascii_case("c") || ext.eq_ignore_ascii_case("h") {
            Language::C
        } else if ext.eq_ignore_ascii_case("cpp")
            || ext.eq_ignore_ascii_case("cc")
            || ext.eq_ignore_ascii_case("cxx")
            || ext.eq_ignore_ascii_case("hpp")
            || ext.eq_ignore_ascii_case("hh")
            || ext.eq_ignore_ascii_case("hxx")
        {
            Language::Cpp
        } else if ext.eq_ignore_ascii_case("go") {
            Language::Go
        } else if ext.eq_ignore_ascii_case("java") {
            Language::Java
        } else if ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm") {
            Language::Html
        } else if ext.eq_ignore_ascii_case("css")
            || ext.eq_ignore_ascii_case("scss")
            || ext.eq_ignore_ascii_case("less")
        {
            Language::Css
        } else if ext.eq_ignore_ascii_case("sh")
            || ext.eq_ignore_ascii_case("bash")
            || ext.eq_ignore_ascii_case("zsh")
            || ext.eq_ignore_ascii_case("fish")
        {
            Language::Shell
        } else if ext.eq_ignore_ascii_case("rb")
            || ext.eq_ignore_ascii_case("rake")
            || ext.eq_ignore_ascii_case("gemspec")
        {
            Language::Ruby
        } else if ext.eq_ignore_ascii_case("php") {
            Language::Php
        } else if ext.eq_ignore_ascii_case("sql") {
            Language::Sql
        } else if ext.eq_ignore_ascii_case("lua") {
            Language::Lua
        } else if ext.eq_ignore_ascii_case("cs") || ext.eq_ignore_ascii_case("csx") {
            Language::CSharp
        } else if ext.eq_ignore_ascii_case("swift") {
            Language::Swift
        } else if ext.eq_ignore_ascii_case("xml")
            || ext.eq_ignore_ascii_case("svg")
            || ext.eq_ignore_ascii_case("xsl")
            || ext.eq_ignore_ascii_case("plist")
        {
            Language::Xml
        } else {
            return None;
        })
    }

    pub fn from_path(path: &Path) -> Language {
        if let Some(builtin) = Self::builtin_from_path(path) {
            return builtin;
        }
        let reg = LANGUAGE_REGISTRY
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(idx) = reg.match_path(path) {
            return Language::Custom(idx);
        }
        Language::Plain
    }

    fn builtin_from_id(id: &str) -> Option<Language> {
        let lower = id.trim().to_lowercase();
        for builtin in [
            Language::Rust,
            Language::Python,
            Language::JavaScript,
            Language::TypeScript,
            Language::Json,
            Language::Toml,
            Language::Yaml,
            Language::Markdown,
            Language::C,
            Language::Cpp,
            Language::Go,
            Language::Java,
            Language::Html,
            Language::Css,
            Language::Shell,
            Language::Ruby,
            Language::Php,
            Language::Sql,
            Language::Lua,
            Language::CSharp,
            Language::Swift,
            Language::Xml,
        ] {
            if builtin.lsp_id().is_some_and(|l| l.eq_ignore_ascii_case(&lower)) {
                return Some(builtin);
            }
        }
        None
    }

    pub fn from_id(id: &str) -> Language {
        Self::from_id_exact(id).unwrap_or(Language::Plain)
    }

    /// Resolve a known language id without falling back to plain text, so
    /// stale or extension-specific ids from session metadata can be ignored.
    pub fn from_id_exact(id: &str) -> Option<Language> {
        let lower = id.trim().to_lowercase();
        if lower == "plaintext" || lower == "plain" {
            return Some(Language::Plain);
        }
        if let Some(builtin) = Self::builtin_from_id(&lower) {
            return Some(builtin);
        }
        let reg = LANGUAGE_REGISTRY
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reg.by_id
            .get(&lower)
            .map(|&idx| Language::Custom(idx))
    }

    pub fn name(self) -> &'static str {
        match self {
            Language::Rust => "Rust",
            Language::Python => "Python",
            Language::JavaScript => "JavaScript",
            Language::TypeScript => "TypeScript",
            Language::Json => "JSON",
            Language::Toml => "TOML",
            Language::Yaml => "YAML",
            Language::Markdown => "Markdown",
            Language::C => "C",
            Language::Cpp => "C++",
            Language::Go => "Go",
            Language::Java => "Java",
            Language::Html => "HTML",
            Language::Css => "CSS",
            Language::Shell => "Shell Script",
            Language::Ruby => "Ruby",
            Language::Php => "PHP",
            Language::Sql => "SQL",
            Language::Lua => "Lua",
            Language::CSharp => "C#",
            Language::Swift => "Swift",
            Language::Xml => "XML",
            Language::Plain => "Plain Text",
            Language::Custom(idx) => {
                let reg = LANGUAGE_REGISTRY
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                reg.custom
                    .get(idx as usize)
                    .map(|info| intern_str(&info.name))
                    .unwrap_or("Plain Text")
            }
        }
    }

    /// Short badge shown as the file icon.
    pub fn badge(self) -> &'static str {
        match self {
            Language::Rust => "RS",
            Language::Python => "PY",
            Language::JavaScript => "JS",
            Language::TypeScript => "TS",
            Language::Json => "{}",
            Language::Toml => "TO",
            Language::Yaml => "YML",
            Language::Markdown => "MD",
            Language::C => "C",
            Language::Cpp => "C++",
            Language::Go => "GO",
            Language::Java => "JV",
            Language::Html => "<>",
            Language::Css => "#",
            Language::Shell => "SH",
            Language::Ruby => "RB",
            Language::Php => "PHP",
            Language::Sql => "SQL",
            Language::Lua => "LUA",
            Language::CSharp => "C#",
            Language::Swift => "SW",
            Language::Xml => "XML",
            Language::Plain => "",
            Language::Custom(idx) => {
                let reg = LANGUAGE_REGISTRY
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                reg.custom
                    .get(idx as usize)
                    .map(|info| intern_str(&info.badge))
                    .unwrap_or("")
            }
        }
    }

    /// LSP language identifier (what `textDocument/didOpen` sends).
    pub fn lsp_id(self) -> Option<&'static str> {
        match self {
            Language::Rust => Some("rust"),
            Language::Python => Some("python"),
            Language::JavaScript => Some("javascript"),
            Language::TypeScript => Some("typescript"),
            Language::Json => Some("json"),
            Language::Toml => Some("toml"),
            Language::Yaml => Some("yaml"),
            Language::Markdown => Some("markdown"),
            Language::C => Some("c"),
            Language::Cpp => Some("cpp"),
            Language::Go => Some("go"),
            Language::Java => Some("java"),
            Language::Html => Some("html"),
            Language::Css => Some("css"),
            Language::Shell => Some("shellscript"),
            Language::Ruby => Some("ruby"),
            Language::Php => Some("php"),
            Language::Sql => Some("sql"),
            Language::Lua => Some("lua"),
            Language::CSharp => Some("csharp"),
            Language::Swift => Some("swift"),
            Language::Xml => Some("xml"),
            Language::Plain => None,
            Language::Custom(idx) => {
                let reg = LANGUAGE_REGISTRY
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                reg.custom
                    .get(idx as usize)
                    .map(|info| info.id.as_str())
                    .filter(|id| !id.is_empty())
                    .map(intern_str)
            }
        }
    }

    fn language_id_key(self) -> Option<Cow<'static, str>> {
        match self {
            Language::Custom(idx) => {
                let reg = LANGUAGE_REGISTRY
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let id = reg.custom.get(idx as usize)?.id.as_str();
                if id.is_empty() {
                    None
                } else {
                    Some(Cow::Owned(id.to_lowercase()))
                }
            }
            other => other
                .lsp_id()
                .filter(|id| !id.is_empty())
                .map(Cow::Borrowed),
        }
    }

    /// Effective compiled language configuration (manifest contribution merged
    /// with any active runtime `languages.setLanguageConfiguration` override).
    /// Cloning the returned `Arc` is O(1) and avoids deep-cloning regexes and
    /// rule lists on per-keystroke paths.
    pub fn language_configuration(self) -> Option<Arc<LanguageConfiguration>> {
        let key = self.language_id_key()?;
        {
            let reg = LANGUAGE_REGISTRY
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(config) = reg.compiled_configurations.get(key.as_ref()) {
                return Some(Arc::clone(config));
            }
        }
        let mut reg = LANGUAGE_REGISTRY
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !reg.compiled_configurations.contains_key(key.as_ref()) {
            if let Some(value) = effective_configuration_value(&reg, key.as_ref()) {
                let compiled = Arc::new(compile_language_configuration(&value));
                reg.compiled_configurations
                    .insert(key.as_ref().to_string(), compiled);
            }
        }
        reg.compiled_configurations.get(key.as_ref()).cloned()
    }

    /// Line comment prefix for comment toggling, if the language has one.
    pub fn line_comment(self) -> Option<&'static str> {
        if let Some(comment) = self
            .language_configuration()
            .and_then(|config| config.line_comment)
        {
            return Some(comment);
        }
        match self {
            Language::Rust
            | Language::C
            | Language::Cpp
            | Language::Go
            | Language::Java
            | Language::JavaScript
            | Language::TypeScript
            | Language::Json
            | Language::CSharp
            | Language::Swift => Some("// "),
            Language::Python
            | Language::Shell
            | Language::Toml
            | Language::Yaml
            | Language::Ruby
            | Language::Php
            | Language::Sql
            | Language::Lua => Some("# "),
            Language::Html | Language::Css | Language::Markdown | Language::Xml | Language::Plain => {
                None
            }
            Language::Custom(_) => None,
        }
    }

    /// Block comment delimiter pair for comment toggling, if the language has
    /// one. Runtime/extension configuration overrides builtin defaults.
    pub fn block_comment(self) -> Option<(String, String)> {
        if let Some(config) = self.language_configuration() {
            if let Some((open, close)) = config.block_comment.clone() {
                if open.is_empty() || close.is_empty() {
                    return None;
                }
                return Some((open, close));
            }
        }
        let (open, close) = match self {
            Language::Rust
            | Language::C
            | Language::Cpp
            | Language::Go
            | Language::Java
            | Language::JavaScript
            | Language::TypeScript
            | Language::Json
            | Language::CSharp
            | Language::Swift
            | Language::Php
            | Language::Sql
            | Language::Css => ("/*", "*/"),
            Language::Html | Language::Xml | Language::Markdown => ("<!--", "-->"),
            Language::Python => ("\"\"\"", "\"\"\""),
            Language::Ruby => ("=begin", "=end"),
            Language::Lua => ("--[[", "]]"),
            Language::Shell
            | Language::Toml
            | Language::Yaml
            | Language::Plain
            | Language::Custom(_) => return None,
        };
        Some((open.to_string(), close.to_string()))
    }

    pub fn indent_folds(self) -> bool {
        matches!(self, Language::Python | Language::Yaml)
    }

    pub fn brace_folds(self) -> bool {
        matches!(
            self,
            Language::Rust
                | Language::C
                | Language::Cpp
                | Language::JavaScript
                | Language::TypeScript
                | Language::Go
                | Language::Java
                | Language::Json
                | Language::Html
                | Language::Css
                | Language::Php
                | Language::CSharp
                | Language::Swift
        )
    }

    /// Extension token used to find the grammar in the TextMate set.
    pub fn grammar_extension(self) -> Option<&'static str> {
        match self {
            Language::Rust => Some("rs"),
            Language::Python => Some("py"),
            Language::JavaScript => Some("js"),
            Language::TypeScript => Some("ts"),
            Language::Json => Some("json"),
            Language::Toml => Some("toml"),
            Language::Yaml => Some("yaml"),
            Language::Markdown => Some("md"),
            Language::C => Some("c"),
            Language::Cpp => Some("cpp"),
            Language::Go => Some("go"),
            Language::Java => Some("java"),
            Language::Html => Some("html"),
            Language::Css => Some("css"),
            Language::Shell => Some("sh"),
            Language::Ruby => Some("rb"),
            Language::Php => Some("php"),
            Language::Sql => Some("sql"),
            Language::Lua => Some("lua"),
            Language::CSharp => Some("cs"),
            Language::Swift => Some("swift"),
            Language::Xml => Some("xml"),
            Language::Plain | Language::Custom(_) => None,
        }
    }

}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Plain,
    Comment,
    Keyword,
    Control,
    Type,
    Function,
    Macro,
    String,
    Number,
    Operator,
    Punctuation,
    Property,
    Tag,
    Attribute,
    Constant,
    Variable,
    Heading,
    Link,
    Emphasis,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    pub start: usize,
    pub end: usize,
    pub kind: TokenKind,
}

impl std::fmt::Debug for SyntaxHighlighter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyntaxHighlighter")
            .field("lang", &self.lang)
            .field("valid_states", &self.valid_states)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
struct LineState {
    parse: ParseState,
    scopes: ScopeStack,
}

#[derive(Clone)]
pub struct SyntaxHighlighter {
    lang: Language,
    syntax: Option<SyntaxReference>,
    /// Only populated when a grammar was found, so plain/no-grammar
    /// highlighters never initialize the global syntax set.
    syntax_set: Option<Arc<SyntaxSet>>,
    /// `states[i]` is the state at the start of line `i`; `states[0..=valid_states]`
    /// are valid. `None` entries are stale and never read.
    states: Vec<Option<LineState>>,
    valid_states: usize,
    /// After a single-line edit, states up to this index remain reusable if
    /// the re-parsed state converges to the old state. 0 when not reusing.
    reuse_until: usize,
    last_idx: usize,
    last_tokens: Vec<Token>,
    token_cache: HashMap<usize, Vec<Token>>,
    kind_cache: HashMap<Scope, Option<TokenKind>>,
    meta_cache: HashMap<Scope, bool>,
    /// Reusable line + `\n` buffer for grammar parsing.
    line_buf: String,
}

impl SyntaxHighlighter {
    pub fn new(lang: Language) -> Self {
        let (syntax_set, syntax) = match syntax_for_language(lang) {
            Some((set, syntax)) => (Some(set), Some(syntax)),
            None => (None, None),
        };
        SyntaxHighlighter {
            lang,
            syntax,
            syntax_set,
            states: Vec::new(),
            valid_states: 0,
            reuse_until: 0,
            last_idx: usize::MAX,
            last_tokens: Vec::new(),
            token_cache: HashMap::new(),
            kind_cache: HashMap::new(),
            meta_cache: HashMap::new(),
            line_buf: String::new(),
        }
    }

    pub fn set_language(&mut self, lang: Language, line_count: usize) {
        self.lang = lang;
        match syntax_for_language(lang) {
            Some((set, syntax)) => {
                self.syntax_set = Some(set);
                self.syntax = Some(syntax);
            }
            None => {
                self.syntax_set = None;
                self.syntax = None;
            }
        }
        self.reset(line_count);
    }

    pub fn reset(&mut self, line_count: usize) {
        self.valid_states = 0;
        self.reuse_until = 0;
        self.last_idx = usize::MAX;
        self.last_tokens.clear();
        self.token_cache.clear();
        self.states.clear();
        if self.syntax.is_none() || line_count > MAX_SYNTAX_LINES {
            return;
        }
        // The state table is grown lazily as lines are parsed, so opening a
        // large file doesn't allocate one slot per line up front.
        if let Some(syntax) = self.syntax.as_ref() {
            self.states.push(Some(LineState {
                parse: ParseState::new(syntax),
                scopes: ScopeStack::new(),
            }));
        }
    }

    /// Lines changed at or after `line`; drop cached states from there.
    pub fn invalidate(&mut self, line: usize) {
        let line = line.min(self.valid_states);
        self.valid_states = line;
        self.reuse_until = 0;
        if line == 0 {
            // State 0 (empty scope stack, fresh parser) is always valid.
            if self.states.is_empty() {
                if let Some(syntax) = self.syntax.as_ref() {
                    self.states.push(Some(LineState {
                        parse: ParseState::new(syntax),
                        scopes: ScopeStack::new(),
                    }));
                }
            }
        }
        self.last_idx = usize::MAX;
        self.token_cache.clear();
    }

    /// One logical line was edited in place without changing line count or
    /// touching later line text. Keep the old states and cached tokens beyond
    /// the edit as candidates: tokenization reuses them as soon as the parse
    /// state after the edited line matches the old state again. This is the
    /// common typing case, where re-lexing the whole visible viewport for one
    /// keystroke is unnecessary.
    pub fn on_single_line_edit(&mut self, line: usize) {
        let old_valid = self.valid_states;
        let start = line.min(old_valid);
        self.valid_states = start;
        self.reuse_until = if old_valid > start { old_valid } else { 0 };
        // Preserve the previous last-line token vector in the cache when it is
        // still a candidate (the next render may reuse it after convergence).
        if self.last_idx != usize::MAX && self.last_idx != line && !self.last_tokens.is_empty() {
            let prev = std::mem::take(&mut self.last_tokens);
            if self.token_cache.len() >= TOKEN_CACHE_LINES {
                if let Some(key) = self.token_cache.keys().next().copied() {
                    self.token_cache.remove(&key);
                }
            }
            self.token_cache.insert(self.last_idx, prev);
        }
        self.last_tokens.clear();
        self.last_idx = usize::MAX;
        self.token_cache.remove(&line);
        if start == 0 && self.states.is_empty() {
            if let Some(syntax) = self.syntax.as_ref() {
                self.states.push(Some(LineState {
                    parse: ParseState::new(syntax),
                    scopes: ScopeStack::new(),
                }));
            }
        }
    }

    /// The line count changed (newlines inserted or removed).
    pub fn on_lines_changed(&mut self, line_count: usize, first_changed_line: usize) {
        self.invalidate(first_changed_line);
        if self.syntax.is_none() || line_count > MAX_SYNTAX_LINES {
            self.states.clear();
            self.valid_states = 0;
            return;
        }
        self.valid_states = self.valid_states.min(line_count);
    }

    pub fn language(&self) -> Language {
        self.lang
    }

    /// Whether this document is small enough to tokenize.
    pub fn is_enabled_for(&self, rope: &Rope) -> bool {
        self.syntax.is_some()
            && rope.line_count() <= MAX_SYNTAX_LINES
            && rope.char_len() <= MAX_SYNTAX_CHARS
    }

    /// Tokens for line `idx`, computing any missing states from the nearest
    /// valid line. Returns byte ranges within the line (no newline).
    pub fn tokens_for(&mut self, rope: &Rope, idx: usize) -> &[Token] {
        if idx == self.last_idx {
            return &self.last_tokens;
        }
        let line_count = rope.line_count();
        if !self.is_enabled_for(rope) || idx >= line_count {
            self.last_tokens.clear();
            self.last_idx = usize::MAX;
            return &self.last_tokens;
        }
        // Reuse a cached token vector when scrolling/redrawing. Tokens past
        // the valid-state boundary after an edit are only candidates until
        // parsing converges back to their old state.
        if idx <= self.valid_states {
            if let Some(tokens) = self.token_cache.remove(&idx) {
                if self.last_idx != usize::MAX && !self.last_tokens.is_empty() {
                    self.token_cache.insert(self.last_idx, std::mem::take(&mut self.last_tokens));
                }
                self.last_tokens = tokens;
                self.last_idx = idx;
                return &self.last_tokens;
            }
        }
        if self.last_idx != usize::MAX && !self.last_tokens.is_empty() {
            let prev = std::mem::take(&mut self.last_tokens);
            if self.token_cache.len() >= TOKEN_CACHE_LINES {
                if let Some(key) = self.token_cache.keys().next().copied() {
                    self.token_cache.remove(&key);
                }
            }
            self.token_cache.insert(self.last_idx, prev);
        }
        if idx > self.valid_states.saturating_add(RESYNC_WINDOW) {
            let start = idx.saturating_sub(RESYNC_LINES).min(line_count - 1);
            let fresh = self.syntax.as_ref().map(|syntax| LineState {
                parse: ParseState::new(syntax),
                scopes: ScopeStack::new(),
            });
            self.states.clear();
            self.states.resize_with(idx + 2, || None);
            if let Some(fresh) = fresh {
                self.states[start] = Some(fresh);
            }
            self.token_cache.clear();
            self.valid_states = start;
            self.reuse_until = 0;
            self.last_idx = usize::MAX;
        }
        if self.states.is_empty() || (self.valid_states == 0 && self.states[0].is_none()) {
            if let Some(syntax) = self.syntax.as_ref() {
                if self.states.len() <= idx + 1 {
                    self.states.resize_with(idx + 2, || None);
                }
                self.states[0] = Some(LineState {
                    parse: ParseState::new(syntax),
                    scopes: ScopeStack::new(),
                });
                self.valid_states = 0;
            }
        }
        if self.states.len() < idx + 2 {
            self.states.resize_with(idx + 2, || None);
        }
        let mut line_buf = std::mem::take(&mut self.line_buf);
        let Some(syntax_set) = self.syntax_set.as_ref().map(Arc::clone) else {
            // No grammar (plain text / unresolved custom language): tokenization
            // is disabled, so there is nothing to parse.
            self.line_buf = line_buf;
            self.last_tokens.clear();
            self.last_idx = usize::MAX;
            return &self.last_tokens;
        };
        let mut k = idx.min(self.valid_states);
        if self.reuse_until == 0 {
            // No convergence-reuse window is active: cached token vectors
            // beyond the valid state boundary belong to an older parse.
            let valid = self.valid_states;
            self.token_cache.retain(|&line, _| line <= valid);
        }
        while k <= idx && k < line_count {
            // Line `k` is being re-tokenized now; drop any old candidate
            // vector so a later lookup cannot return tokens from the previous
            // parse state.
            self.token_cache.remove(&k);
            let Some(mut state) = self.states[k].clone() else {
                // Should not happen inside 0..=valid_states; recover from 0.
                k = 0;
                self.states[0] = self.syntax.as_ref().map(|s| LineState {
                    parse: ParseState::new(s),
                    scopes: ScopeStack::new(),
                });
                self.valid_states = 0;
                self.reuse_until = 0;
                continue;
            };
            line_buf.clear();
            let line = rope.line(k);
            line_buf.push_str(&line);
            line_buf.push('\n');
            let line_bytes = line_buf.len() - 1;
            let ops = match state.parse.parse_line(&line_buf, &syntax_set) {
                Ok(ops) => ops,
                Err(_) => Vec::new(),
            };
            let mut stack = state.scopes.clone();
            if k == idx {
                self.last_tokens = self.emit_tokens(&line_buf[..line_bytes], &ops, &mut stack);
                self.last_idx = idx;
            } else {
                for (_, op) in &ops {
                    let _ = stack.apply(op);
                }
            }
            let next = LineState {
                parse: state.parse,
                scopes: stack,
            };
            let converged = self.reuse_until > k
                && self
                    .states
                    .get(k + 1)
                    .and_then(|slot| slot.as_ref())
                    .is_some_and(|old| *old == next);
            if converged {
                // The edited line ended in the same grammar state as before:
                // every later parse state and cached token vector is valid
                // again. Skip directly to `idx` when it lies further ahead.
                let reuse_until = self.reuse_until;
                self.reuse_until = 0;
                self.valid_states = reuse_until;
                self.states[k + 1] = Some(next);
                if k < idx {
                    k = idx;
                    continue;
                }
            } else {
                if self.reuse_until > 0 {
                    self.reuse_until = 0;
                    self.token_cache.retain(|&line, _| line <= k);
                }
                self.states[k + 1] = Some(next);
                self.valid_states = self.valid_states.max(k + 1);
            }
            k += 1;
        }
        self.line_buf = line_buf;
        if idx >= line_count {
            self.last_tokens.clear();
            self.last_idx = usize::MAX;
        }
        &self.last_tokens
    }

    fn emit_tokens(
        &mut self,
        line: &str,
        ops: &[(usize, ScopeStackOp)],
        stack: &mut ScopeStack,
    ) -> Vec<Token> {
        let mut tokens: Vec<Token> = Vec::new();
        let line_len = line.len();
        let mut pos = 0usize;

        let push = |tokens: &mut Vec<Token>, start: usize, end: usize, kind: TokenKind| {
            if end <= start || kind == TokenKind::Plain {
                return;
            }
            if let Some(last) = tokens.last_mut() {
                if last.kind == kind && last.end == start {
                    last.end = end;
                    return;
                }
            }
            tokens.push(Token {
                start,
                end,
                kind,
            });
        };

        for (off, op) in ops {
            let off = (*off).min(line_len);
            if off > pos {
                let kind = self.kind_for_stack(stack).unwrap_or(TokenKind::Plain);
                push(&mut tokens, pos, off, kind);
                pos = off;
            }
            let _ = stack.apply(op);
        }
        if pos < line_len {
            let kind = self.kind_for_stack(stack).unwrap_or(TokenKind::Plain);
            push(&mut tokens, pos, line_len, kind);
        }
        tokens
    }

    fn kind_for_stack(&mut self, stack: &ScopeStack) -> Option<TokenKind> {
        let scopes = stack.as_slice();
        // Special-case property names that grammars wrap in a `meta.*` scope
        // (JSON/JS object keys): those strings should read as properties.
        // Combine the two scans into one pass while preserving property-wins
        // precedence.
        let mut fallback = None;
        for scope in scopes.iter().rev() {
            if self.is_property_scope(*scope) {
                return Some(TokenKind::Property);
            }
            if fallback.is_none() {
                if let Some(kind) = self.scope_kind(*scope) {
                    if kind != TokenKind::Plain {
                        fallback = Some(kind);
                    }
                }
            }
        }
        fallback
    }

    fn is_property_scope(&mut self, scope: Scope) -> bool {
        if let Some(&hit) = self.meta_cache.get(&scope) {
            return hit;
        }
        let name = scope.build_string();
        let is = name.contains(".mapping.key")
            || name.ends_with(".object-literal.key")
            || name.ends_with("meta.property-name");
        self.meta_cache.insert(scope, is);
        is
    }

    fn scope_kind(&mut self, scope: Scope) -> Option<TokenKind> {
        if let Some(&hit) = self.kind_cache.get(&scope) {
            return hit;
        }
        let name = scope.build_string();
        let kind = classify_scope(&name);
        self.kind_cache.insert(scope, kind);
        kind
    }
}

fn classify_scope(name: &str) -> Option<TokenKind> {
    if name.starts_with("comment") || name.starts_with("punctuation.definition.comment") {
        return Some(TokenKind::Comment);
    }
    if name.starts_with("punctuation.definition.string") {
        return Some(TokenKind::String);
    }
    if name.starts_with("string") {
        return Some(TokenKind::String);
    }
    if name.starts_with("constant.numeric") {
        return Some(TokenKind::Number);
    }
    if name.starts_with("constant.character.escape") {
        return Some(TokenKind::String);
    }
    if name.starts_with("constant.language")
        || name.starts_with("constant.other")
        || name.starts_with("constant")
    {
        return Some(TokenKind::Constant);
    }
    if name.starts_with("keyword.control") {
        return Some(TokenKind::Control);
    }
    if name.starts_with("keyword.operator") {
        return Some(TokenKind::Operator);
    }
    if name.starts_with("keyword") {
        return Some(TokenKind::Keyword);
    }
    if name.contains("macro") && !name.starts_with("meta.function") && name != "meta.macro" {
        return Some(TokenKind::Macro);
    }
    if name.starts_with("support.macro") || name.starts_with("entity.name.macro") {
        return Some(TokenKind::Macro);
    }
    if name.starts_with("entity.name.function")
        || name.starts_with("support.function")
        || name.starts_with("variable.function")
    {
        return Some(TokenKind::Function);
    }
    if name.starts_with("entity.name.type")
        || name.starts_with("entity.name.struct")
        || name.starts_with("entity.name.enum")
        || name.starts_with("entity.name.class")
        || name.starts_with("entity.name.trait")
        || name.starts_with("entity.name.interface")
        || name.starts_with("entity.name.impl")
        || name.starts_with("entity.name.union")
        || name.starts_with("entity.other.inherited-class")
        || name.starts_with("support.type")
        || name.starts_with("support.class")
        || name.starts_with("storage.type.primitive")
        || name.starts_with("storage.type.entity")
    {
        return Some(TokenKind::Type);
    }
    if name.starts_with("storage") {
        return Some(TokenKind::Keyword);
    }
    if name.starts_with("entity.name.tag") || name.starts_with("punctuation.definition.tag") {
        return Some(TokenKind::Tag);
    }
    if name.starts_with("entity.other.attribute-name") {
        return Some(TokenKind::Attribute);
    }
    if name.starts_with("support.type.property-name")
        || name.starts_with("variable.other.member")
        || name.starts_with("variable.other.property")
        || name.starts_with("entity.name.label")
        || name.ends_with("object-literal.key")
    {
        return Some(TokenKind::Property);
    }
    if name.starts_with("variable") || name.starts_with("meta.definition.variable") {
        return Some(TokenKind::Variable);
    }
    if name.starts_with("markup.heading") {
        return Some(TokenKind::Heading);
    }
    if name.starts_with("markup.underline.link") || name.starts_with("string.other.link") {
        return Some(TokenKind::Link);
    }
    if name.starts_with("markup.italic")
        || name.starts_with("markup.bold")
        || name.starts_with("markup.raw")
        || name.starts_with("markup.quote")
    {
        return Some(TokenKind::Emphasis);
    }
    if name.starts_with("punctuation") {
        return Some(TokenKind::Punctuation);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens_of(lang: Language, text: &str) -> Vec<Vec<(String, TokenKind)>> {
        let rope = Rope::from_str(text);
        let mut h = SyntaxHighlighter::new(lang);
        h.set_language(lang, rope.line_count());
        let mut out = Vec::new();
        for i in 0..rope.line_count() {
            let line = rope.line(i).into_owned();
            let toks = h.tokens_for(&rope, i).to_vec();
            out.push(
                toks.into_iter()
                    .map(|t| (line[t.start..t.end].to_string(), t.kind))
                    .collect(),
            );
        }
        out
    }

    fn kinds_of_line(lang: Language, line: &str) -> Vec<TokenKind> {
        let rope = Rope::from_str(line);
        let mut h = SyntaxHighlighter::new(lang);
        h.set_language(lang, rope.line_count());
        h.tokens_for(&rope, 0).iter().map(|t| t.kind).collect()
    }

    #[test]
    fn grammar_reader_bounds_size_and_rejects_non_files() {
        let dir = std::env::temp_dir().join(format!(
            "bucode-grammar-reader-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(read_grammar_bytes(&dir).is_err());
        let big = dir.join("big.tmLanguage.json");
        let file = fs::File::create(&big).unwrap();
        file.set_len(MAX_GRAMMAR_BYTES + 1).unwrap();
        let err = read_grammar_bytes(&big).unwrap_err();
        assert!(err.contains("exceeds"), "{err}");
        let ok = dir.join("ok.json");
        fs::write(&ok, br#"{"scopeName":"source.ok"}"#).unwrap();
        assert_eq!(
            read_grammar_bytes(&ok).unwrap(),
            br#"{"scopeName":"source.ok"}"#
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sublime_sanitizer_drops_self_external_and_cyclic_includes() {
        let mut value = serde_json::json!({
            "scope": "source.sanitize",
            "contexts": {
                "main": [
                    { "include": "scope:source.sanitize" },
                    { "include": "scope:source.allowed" },
                    { "include": "scope:source.denied" },
                    { "include": "other.sublime-syntax" },
                    { "include": "missing" },
                    { "include": "loop_a" },
                    { "match": "ok", "name": "keyword.ok" }
                ],
                "loop_a": [{ "include": "loop_b" }],
                "loop_b": [
                    { "include": "loop_a" },
                    { "match": "x", "name": "scope.x" }
                ]
            }
        });
        let known: HashSet<String> = ["source.sanitize", "source.allowed"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        sanitize_sublime_syntax(&mut value, "source.sanitize", &known);
        let includes = |ctx: &str| -> Vec<String> {
            value["contexts"][ctx]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|item| {
                    item.get("include")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                })
                .collect()
        };
        assert_eq!(
            includes("main"),
            vec!["scope:source.allowed".to_string(), "loop_a".to_string()]
        );
        assert_eq!(includes("loop_a"), vec!["loop_b".to_string()]);
        assert!(includes("loop_b").is_empty());
        assert_eq!(value["contexts"]["loop_b"][0]["match"], "x");
    }

    #[test]
    fn reparsing_never_returns_stale_cached_tokens() {
        let mut rope = Rope::from_str("let a = 1;\nlet b = 2;\nlet c = 3;");
        let mut h = SyntaxHighlighter::new(Language::Rust);
        h.set_language(Language::Rust, rope.line_count());
        let first = h.tokens_for(&rope, 1).to_vec();
        assert!(first.iter().any(|t| t.kind == TokenKind::Keyword));
        let _ = h.tokens_for(&rope, 2).to_vec();
        assert!(h.token_cache.contains_key(&1));
        // Edit line 0 into an unterminated block comment and register two
        // edits before rendering. That ends the convergence-reuse window while
        // pre-edit cached token vectors are still sitting in token_cache.
        let end = rope.line_end(0);
        rope.replace(0, end, "/*");
        h.on_single_line_edit(0);
        h.on_single_line_edit(0);
        assert_eq!(h.reuse_until, 0);
        let _ = h.tokens_for(&rope, 2).to_vec();
        let line1 = h.tokens_for(&rope, 1).to_vec();
        assert!(
            line1.iter().all(|t| t.kind == TokenKind::Comment),
            "stale cached tokens returned: {line1:?}"
        );
    }

    #[test]
    fn rust_keywords_functions_strings_comments() {
        let lines = tokens_of(Language::Rust, "pub fn main() { let x = \"hi\"; }");
        let toks = &lines[0];
        let kinds: Vec<TokenKind> = toks.iter().map(|(_, k)| *k).collect();
        assert!(kinds.contains(&TokenKind::Keyword), "{toks:?}");
        assert!(kinds.contains(&TokenKind::Function), "{toks:?}");
        assert!(kinds.contains(&TokenKind::String), "{toks:?}");
        assert!(toks.iter().any(|(t, k)| t == "main" && *k == TokenKind::Function));
        assert!(toks.iter().any(|(t, k)| t == "\"hi\"" && *k == TokenKind::String));
        let lines = tokens_of(Language::Rust, "// hello\nfn f() { /* block */ }");
        assert!(lines[0].iter().any(|(t, k)| t.contains("hello") && *k == TokenKind::Comment));
    }

    #[test]
    fn rust_block_comment_carries_state_across_lines() {
        let lines = tokens_of(Language::Rust, "/* start\nstill\nend */ let x = 1;");
        assert!(lines[0].iter().all(|(_, k)| *k == TokenKind::Comment));
        assert!(lines[1].iter().all(|(_, k)| *k == TokenKind::Comment));
        assert!(lines[2].iter().any(|(t, k)| t == "let" && *k == TokenKind::Keyword));
        assert!(lines[2].iter().any(|(t, k)| t == "1" && *k == TokenKind::Number));
    }

    #[test]
    fn rust_macros_and_types() {
        let toks = tokens_of(Language::Rust, "let v = vec![1]; let s = String::new();")[0].clone();
        assert!(toks.iter().any(|(t, k)| t == "vec!" && *k == TokenKind::Macro), "{toks:?}");
        assert!(toks.iter().any(|(t, k)| t == "String" && *k == TokenKind::Type), "{toks:?}");
    }

    #[test]
    fn json_keys_are_properties() {
        let toks = tokens_of(Language::Json, "{\"name\": \"x\"}")[0].clone();
        assert!(toks.iter().any(|(t, k)| t.contains("name") && *k == TokenKind::Property), "{toks:?}");
        assert!(toks.iter().any(|(t, k)| t.contains("x") && *k == TokenKind::String), "{toks:?}");
    }

    #[test]
    fn python_triple_string_spans_lines() {
        let lines = tokens_of(Language::Python, "s = \"\"\"hello\nworld\"\"\" + x");
        assert!(lines[0].iter().any(|(_, k)| *k == TokenKind::String));
        assert!(lines[1].iter().any(|(t, k)| t.contains("world") && *k == TokenKind::String));
        assert!(lines[1].iter().any(|(t, k)| t == "+" && *k == TokenKind::Operator), "{:?}", lines[1]);
    }

    #[test]
    fn markdown_heading() {
        let toks = sorts_of_line(Language::Markdown, "## Title");
        assert!(toks.iter().any(|k| *k == TokenKind::Heading), "{toks:?}");
    }

    fn sorts_of_line(lang: Language, line: &str) -> Vec<TokenKind> {
        let rope = Rope::from_str(line);
        let mut h = SyntaxHighlighter::new(lang);
        h.set_language(lang, rope.line_count());
        let toks = h.tokens_for(&rope, 0).to_vec();
        assert!(!toks.is_empty() || lang == Language::Plain);
        toks.into_iter().map(|t| t.kind).collect()
    }

    #[test]
    fn toml_and_typescript_use_extra_grammars() {
        let toml = tokens_of(Language::Toml, "[package]\nname = \"bucode\" # c");
        assert!(toml[1].iter().any(|(t, k)| t.contains("bucode") && *k == TokenKind::String), "{:?}", toml[1]);
        assert!(toml[1].iter().any(|(t, k)| t.contains('c') && *k == TokenKind::Comment), "{:?}", toml[1]);
        let ts = tokens_of(Language::TypeScript, "interface A { a: number }\nfunction f(x: string): void {}");
        assert!(!ts[0].is_empty(), "TypeScript grammar missing");
        assert!(ts[1].iter().any(|(t, k)| t == "function" && *k == TokenKind::Keyword), "{:?}", ts[1]);
    }

    #[test]
    fn highlighter_is_incremental_and_invalidates() {
        let rope = Rope::from_str("let a = 1;\n/* c\nstill */ let b = 2;");
        let mut h = SyntaxHighlighter::new(Language::Rust);
        h.set_language(Language::Rust, rope.line_count());
        let t2 = h.tokens_for(&rope, 2).to_vec();
        assert!(t2.iter().any(|t| t.kind == TokenKind::Keyword));
        assert_eq!(h.valid_states, 3);
        h.invalidate(1);
        assert_eq!(h.valid_states, 1);
        let _ = h.tokens_for(&rope, 0);
        assert_eq!(h.valid_states, 1);
        // After re-tokenizing line 2, the block comment is still tracked.
        let t2b = h.tokens_for(&rope, 2).to_vec();
        assert!(t2b.iter().any(|t| t.kind == TokenKind::Keyword));
    }

    #[test]
    fn editing_one_line_does_not_retokenize_prefix() {
        let mut text = String::new();
        for i in 0..400 {
            text.push_str(&format!("let v{i} = {i};\n"));
        }
        let mut rope = Rope::from_str(&text);
        let mut h = SyntaxHighlighter::new(Language::Rust);
        h.set_language(Language::Rust, rope.line_count());
        let _ = h.tokens_for(&rope, 399).to_vec();
        assert_eq!(h.valid_states, 400);
        // Edit the last line: invalidation keeps the 399 earlier states.
        let at = rope.char_len();
        rope.insert(at, "let tail = 1;");
        h.on_lines_changed(rope.line_count(), 399);
        assert!(h.valid_states >= 399);
        let toks = h.tokens_for(&rope, 399).to_vec();
        assert!(toks.iter().any(|t| t.kind == TokenKind::Keyword));
    }


    #[test]
    fn far_jump_resyncs_within_bounded_work() {
        let mut text = String::new();
        for i in 0..3000 {
            text.push_str(&format!("fn f{i}() {{ let x = {i}; }}\n"));
        }
        let rope = Rope::from_str(&text);
        let mut h = SyntaxHighlighter::new(Language::Rust);
        h.set_language(Language::Rust, rope.line_count());
        let start = std::time::Instant::now();
        let toks = h.tokens_for(&rope, 2900).to_vec();
        let elapsed = start.elapsed();
        assert!(toks.iter().any(|t| t.kind == TokenKind::Keyword));
        // Without resync this parses 2900 lines of TextMate regexes; with the
        // bounded window it parses at most RESYNC_LINES+1.
        assert!(h.valid_states <= 2901);
        assert!(elapsed.as_millis() < 800, "resync took {elapsed:?}");
        // Earlier lines still tokenize when requested later.
        let early = h.tokens_for(&rope, 3).to_vec();
        assert!(early.iter().any(|t| t.kind == TokenKind::Keyword));
    }

    #[test]
    fn plain_highlighter_holds_no_syntax_set() {
        let mut h = SyntaxHighlighter::new(Language::Plain);
        assert!(h.syntax.is_none());
        assert!(h.syntax_set.is_none());
        h.set_language(Language::Plain, 1);
        assert!(h.syntax_set.is_none());
        let rope = Rope::from_str("hello");
        assert!(!h.is_enabled_for(&rope));
        assert!(h.tokens_for(&rope, 0).is_empty());
    }

    #[test]
    fn prewarm_keeps_builtin_highlighting_working() {
        prewarm();
        let toks = kinds_of_line(Language::Rust, "fn main() {}");
        assert!(toks.contains(&TokenKind::Keyword));
    }

    #[test]
    fn plain_and_large_files_skip_tokens() {
        assert!(kinds_of_line(Language::Plain, "hello").is_empty());
        let big = "a\n".repeat(MAX_SYNTAX_LINES + 1);
        let rope = Rope::from_str(&big);
        let mut h = SyntaxHighlighter::new(Language::Rust);
        h.set_language(Language::Rust, rope.line_count());
        assert!(h.tokens_for(&rope, 0).is_empty());
        assert!(!h.is_enabled_for(&rope));
    }

    #[test]
    fn language_configuration_read_rejects_directories_and_oversized_files() {
        let dir = std::env::temp_dir().join(format!(
            "bucode-syntax-config-read-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(read_language_configuration_value(&dir).is_none());

        let big = dir.join("big-config.json");
        let file = fs::File::create(&big).unwrap();
        file.set_len(super::super::MAX_WORKSPACE_TEXT_BYTES + 1).unwrap();
        assert!(read_language_configuration_value(&big).is_none());

        let valid = dir.join("ok.json");
        fs::write(&valid, r#"{"comments":{"lineComment":"//"}}"#).unwrap();
        assert!(read_language_configuration_value(&valid).is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn languages_detect_from_paths() {
        assert_eq!(Language::from_path(Path::new("a.rs")), Language::Rust);
        assert_eq!(Language::from_path(Path::new("a.tsx")), Language::TypeScript);
        assert_eq!(Language::from_path(Path::new("a.toml")), Language::Toml);
        assert_eq!(Language::from_path(Path::new("Dockerfile")), Language::Shell);
        assert_eq!(Language::from_path(Path::new("a.unknown")), Language::Plain);
    }
    #[test]
    fn contributed_language_grammar_and_configuration_register() {
        let dir = std::env::temp_dir().join(format!(
            "bucode-syntax-lang-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("language-configuration.json");
        fs::write(
            &config_path,
            r#"{
                // JSONC comment allowed
                "comments": { "lineComment": ";;" }
            }"#,
        )
        .unwrap();
        let grammar_path = dir.join("acme.tmLanguage.json");
        fs::write(
            &grammar_path,
            serde_json::json!({
                "name": "Acme Lang",
                "scopeName": "source.bucode-acme-test",
                "patterns": [
                    { "name": "keyword.control.acme", "match": "\\blet\\b" },
                    { "name": "comment.line.acme", "match": "//.*$" },
                    {
                        "name": "string.quoted.double.acme",
                        "begin": "\"",
                        "end": "\"",
                        "patterns": [
                            { "name": "constant.character.escape.acme", "match": "\\\\. " }
                        ]
                    },
                    { "include": "source.bucode-other-missing#x" }
                ]
            })
            .to_string(),
        )
        .unwrap();

        let language = LanguageSpec {
            id: "bucode-acme-test".into(),
            aliases: vec!["Acme Test".into(), "Acme".into()],
            extensions: vec![".acmet".into()],
            filenames: vec!["AcmeFile".into()],
            filename_patterns: vec!["**/*.acmepat".into()],
            configuration: Some(config_path),
        };
        let grammar = GrammarSpec {
            language: Some("bucode-acme-test".into()),
            scope_name: "source.bucode-acme-test".into(),
            path: grammar_path,
        };
        register_extension_languages(&[language], &[grammar]);

        let lang = Language::from_id("bucode-acme-test");
        assert_eq!(lang, Language::from_path(Path::new("dir/sample.acmet")));
        assert_eq!(lang, Language::from_path(Path::new("nested/AcmeFile")));
        assert_eq!(lang, Language::from_path(Path::new("nested/file.acmepat")));
        assert_eq!(Language::from_path(Path::new("main.rs")), Language::Rust);
        assert_eq!(lang.name(), "Acme Test");
        assert_eq!(lang.badge(), "AT");
        assert_eq!(lang.lsp_id(), Some("bucode-acme-test"));
        assert_eq!(lang.line_comment(), Some(";; "));

        let lines = tokens_of(lang, "let x = \"a\\n\" // go");
        let toks = &lines[0];
        assert!(toks.iter().any(|(text, kind)| text == "let" && *kind == TokenKind::Control));
        assert!(toks.iter().any(|(text, kind)| text == "// go" && *kind == TokenKind::Comment));
        assert!(toks.iter().any(|(text, kind)| text.contains('"') && *kind == TokenKind::String));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn language_configuration_merges_manifest_and_runtime_and_parses_rules() {
        let dir = std::env::temp_dir().join(format!(
            "bucode-syntax-cfg-merge-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("language-configuration.json");
        fs::write(
            &config_path,
            r#"{
                // JSONC comments are accepted
                "comments": {
                    "lineComment": ";;",
                    "blockComment": ["/*", "*/"]
                },
                "brackets": [["(", ")"], ["<", ">"]],
                "autoClosingPairs": [{ "open": "<", "close": ">" }],
                "wordPattern": "[A-Za-z]+",
                "indentationRules": {
                    "increaseIndentPattern": "^\\s*\\{$",
                    "decreaseIndentPattern": "^\\s*\\}$",
                    "indentNextLinePattern": "^\\s*=>$",
                    "unIndentedLinePattern": "^\\s*#"
                },
                "onEnterRules": [
                    {
                        "beforeText": "^\\s*//",
                        "action": { "indentAction": 0, "appendText": "// " }
                    },
                    {
                        "beforeText": "a",
                        "afterText": "b",
                        "previousLineText": "c",
                        "action": { "indentAction": 3, "removeText": 2 }
                    },
                    {
                        "beforeText": "x",
                        "action": { "indentAction": 99 }
                    }
                ]
            }"#,
        )
        .unwrap();
        let spec = LanguageSpec {
            id: "bucode-cfg-merge-test".into(),
            aliases: vec!["Cfg Merge".into()],
            configuration: Some(config_path),
            ..Default::default()
        };
        register_extension_languages(&[spec], &[]);
        let lang = Language::from_id("bucode-cfg-merge-test");
        let config = lang.language_configuration().expect("manifest config");
        assert_eq!(config.line_comment, Some(";; "));
        assert_eq!(
            config.block_comment,
            Some(("/*".into(), "*/".into()))
        );
        assert_eq!(
            config.brackets,
            Some(vec![
                ("(".into(), ")".into()),
                ("<".into(), ">".into())
            ])
        );
        assert_eq!(
            config.auto_closing_pairs,
            Some(vec![AutoClosingPair {
                open: "<".into(),
                close: ">".into()
            }])
        );
        let word = config.word_pattern.as_ref().expect("word pattern");
        assert!(word.is_match("abc"));
        assert!(!word.is_match("123"));
        let rules = config.indentation_rules.as_ref().expect("indent rules");
        assert!(rules.increase_indent.as_ref().unwrap().is_match("  {"));
        assert!(!rules.increase_indent.as_ref().unwrap().is_match("  { x"));
        assert!(rules.decrease_indent.as_ref().unwrap().is_match("  }"));
        assert!(rules.indent_next_line.as_ref().unwrap().is_match(" =>"));
        assert!(rules.unindented_line.as_ref().unwrap().is_match("  # x"));
        assert_eq!(config.on_enter_rules.len(), 3);
        assert_eq!(config.on_enter_rules[0].action.indent_action, IndentAction::None);
        assert_eq!(
            config.on_enter_rules[0].action.append_text.as_deref(),
            Some("// ")
        );
        assert!(config.on_enter_rules[0].after_text.is_none());
        assert!(config.on_enter_rules[1].after_text.is_some());
        assert!(config.on_enter_rules[1].previous_line_text.is_some());
        assert_eq!(config.on_enter_rules[1].action.indent_action, IndentAction::Outdent);
        assert_eq!(config.on_enter_rules[1].action.remove_text, 2);
        assert_eq!(config.on_enter_rules[2].action.indent_action, IndentAction::None);

        // Runtime registration merges field-by-field over the manifest config.
        set_runtime_language_configuration(
            "bucode-cfg-merge-test",
            Some(serde_json::json!({
                "comments": {
                    "lineComment": { "comment": "##", "noIndent": true }
                },
                "onEnterRules": [
                    { "beforeText": "(?!bad)ok", "action": { "indentAction": 1 } },
                    { "beforeText": "^ok$", "action": { "indentAction": 1 } }
                ]
            })),
        );
        let runtime = lang.language_configuration().expect("runtime config");
        assert_eq!(runtime.line_comment, Some("## "));
        assert!(runtime.line_comment_no_indent);
        assert_eq!(
            runtime.block_comment,
            Some(("/*".into(), "*/".into()))
        );
        assert_eq!(runtime.brackets, config.brackets);
        assert_eq!(runtime.auto_closing_pairs, config.auto_closing_pairs);
        assert!(runtime.word_pattern.is_some());
        assert!(runtime.indentation_rules.is_some());
        assert_eq!(runtime.on_enter_rules.len(), 1);
        assert_eq!(
            runtime.on_enter_rules[0].action.indent_action,
            IndentAction::Indent
        );

        set_runtime_language_configuration("bucode-cfg-merge-test", None);
        let restored = lang.language_configuration().expect("restored config");
        assert_eq!(restored.line_comment, Some(";; "));
        assert_eq!(restored.on_enter_rules.len(), 3);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn jsonc_parsing_preserves_utf8_and_string_literals() {
        let raw = r#"
        {
            // 顶部注释 😀
            "name": "中文 😀",
            "slash": "a // not comment and /* still string */",
            "escaped": "quote \" and backslash \\ and }",
            /* 块注释
               多行 😀 */
            "nested": { "ok": true }, // trailing
        }
        "#;
        let value = crate::model::settings::parse_jsonc(raw).expect("valid JSONC");
        assert_eq!(value["name"], "中文 😀");
        assert_eq!(value["slash"], "a // not comment and /* still string */");
        assert_eq!(value["escaped"], "quote \" and backslash \\ and }");
        assert_eq!(value["nested"]["ok"], true);
        let object = value.as_object().expect("object");
        assert_eq!(object.len(), 4);
        assert!(!object.contains_key("顶部注释"));
        assert!(!object.contains_key("块注释"));
        assert!(!object.contains_key("trailing"));
    }

    #[test]
    fn filename_globs_group_alternatives_and_nested_braces() {
        let grouped = compile_filename_pattern("*.{ts,tsx}").expect("glob");
        assert!(grouped.is_match("x.ts"));
        assert!(grouped.is_match("x.tsx"));
        assert!(!grouped.is_match("x.ts.bak"));
        assert!(!grouped.is_match("x.tsx.bak"));

        let nested = compile_filename_pattern("{a,{b,c}}.txt").expect("nested glob");
        assert!(nested.is_match("a.txt"));
        assert!(nested.is_match("b.txt"));
        assert!(nested.is_match("c.txt"));
        assert!(!nested.is_match("d.txt"));
        assert!(!nested.is_match("b.txt.bak"));

        let comma = compile_filename_pattern("a,b.txt").expect("literal comma");
        assert!(comma.is_match("a,b.txt"));
        assert!(!comma.is_match("a.txt"));

        let path_group =
            compile_filename_pattern("src/{*.{rs,toml},*.md}").expect("path group");
        assert!(path_group.is_match("src/a.rs"));
        assert!(path_group.is_match("src/a.toml"));
        assert!(path_group.is_match("src/README.md"));
        assert!(!path_group.is_match("src/a.rs.bak"));
        assert!(!path_group.is_match("other/a.rs"));
    }

    #[test]
    fn filename_globs_are_case_insensitive_and_reject_invalid_patterns() {
        let glob = compile_filename_pattern("*.{ts,tsx}").expect("glob");
        assert!(glob.is_match("MAIN.TS"));
        assert!(glob.is_match("Main.Tsx"));
        assert!(!glob.is_match("dir/Main.Ts"));

        let single = compile_filename_pattern("file?.txt").expect("single glob");
        assert!(single.is_match("FILE1.TXT"));
        assert!(!single.is_match("file12.txt"));
        assert!(!single.is_match("file/.txt"));

        let deep = compile_filename_pattern("**/*.acmepat").expect("recursive glob");
        assert!(deep.is_match("root.acmepat"));
        assert!(deep.is_match("nested/dir/root.ACMEPAT"));
        assert!(!deep.is_match("nested/dir/root.other"));

        assert!(compile_filename_pattern("   ").is_none());
        assert!(compile_filename_pattern("[abc").is_none());
        assert!(compile_filename_pattern("{a,b").is_none());
    }

    #[test]
    fn repeated_language_registration_reuses_interned_metadata() {
        let id = "bucode-syntax-intern-test";
        let spec = LanguageSpec {
            id: id.into(),
            aliases: vec!["Intern Test".into()],
            extensions: vec![".intern".into()],
            ..Default::default()
        };
        register_extension_languages(std::slice::from_ref(&spec), &[]);
        let first = Language::from_id(id);
        assert_eq!(first.name(), "Intern Test");
        assert_eq!(first.badge(), "IT");
        assert_eq!(first.lsp_id(), Some(id));
        let name_ptr = first.name().as_ptr();
        let badge_ptr = first.badge().as_ptr();
        let id_ptr = first.lsp_id().expect("id").as_ptr();

        register_extension_languages(std::slice::from_ref(&spec), &[]);
        let second = Language::from_id(id);
        assert_eq!(second.name(), "Intern Test");
        assert_eq!(second.badge(), "IT");
        assert_eq!(second.lsp_id(), Some(id));
        assert_eq!(second.name().as_ptr(), name_ptr);
        assert_eq!(second.badge().as_ptr(), badge_ptr);
        assert_eq!(second.lsp_id().expect("id").as_ptr(), id_ptr);
    }

    #[test]
    fn repeated_language_conflicts_warn_once_per_distinct_message() {
        let mut reg = LanguageRegistry::default();
        assert!(reg.warn_conflict_once("bucode: test conflict alpha".into()));
        assert!(!reg.warn_conflict_once("bucode: test conflict alpha".into()));
        assert!(reg.warn_conflict_once("bucode: test conflict beta".into()));
        assert!(!reg.warn_conflict_once("bucode: test conflict beta".into()));
        assert_eq!(reg.reported_conflicts.len(), 2);

        let first = LanguageSpec {
            id: "bucode-warn-dedupe-a".into(),
            extensions: vec!["bwarn".into()],
            ..Default::default()
        };
        let second = LanguageSpec {
            id: "bucode-warn-dedupe-b".into(),
            extensions: vec!["bwarn".into()],
            ..Default::default()
        };
        let mut reg = LanguageRegistry::default();
        reg.register_language(&first);
        reg.register_language(&second);
        reg.register_language(&second);
        assert!(reg.reported_conflicts.contains(
            "bucode: contributed language 'bucode-warn-dedupe-b' extension '.bwarn' conflicts with language 'bucode-warn-dedupe-a'"
        ));
        assert_eq!(reg.reported_conflicts.len(), 1);
    }

    #[test]
    fn builtin_language_collisions_stay_quiet_but_extension_conflicts_warn() {
        let mut reg = LanguageRegistry::default();
        let builtin_spec = LanguageSpec {
            id: "rust".into(),
            extensions: vec!["rs".into()],
            ..Default::default()
        };
        reg.register_language(&builtin_spec);
        assert!(reg.reported_conflicts.is_empty());
        assert_eq!(Language::from_id("rust"), Language::Rust);
        assert_eq!(Language::from_path(Path::new("main.rs")), Language::Rust);

        let competing = LanguageSpec {
            id: "bucode-quiet-conflict-test".into(),
            extensions: vec!["rs".into()],
            ..Default::default()
        };
        reg.register_language(&competing);
        assert!(reg.reported_conflicts.contains(
            "bucode: contributed language 'bucode-quiet-conflict-test' extension '.rs' conflicts with language 'rust'"
        ));
        assert_eq!(reg.reported_conflicts.len(), 1);
    }

    #[test]
    fn builtin_languages_and_latest_contributed_owner_take_precedence() {
        let builtin_spec = LanguageSpec {
            id: "rust".into(),
            aliases: vec!["Contributed Rust".into()],
            extensions: vec!["rs".into()],
            ..Default::default()
        };
        register_extension_languages(&[builtin_spec], &[]);
        assert_eq!(Language::from_id("rust"), Language::Rust);
        assert_eq!(Language::from_path(Path::new("main.rs")), Language::Rust);

        let a = LanguageSpec {
            id: "bucode-syntax-conflict-a".into(),
            aliases: vec!["Conflict A".into()],
            extensions: vec!["bconf".into()],
            filenames: vec!["BucodeConflictFile".into()],
            filename_patterns: vec!["**/*.bpat".into()],
            ..Default::default()
        };
        let b = LanguageSpec {
            id: "bucode-syntax-conflict-b".into(),
            aliases: vec!["Conflict B".into()],
            extensions: vec!["bconf".into()],
            filenames: vec!["BucodeConflictFile".into()],
            filename_patterns: vec!["**/*.bpat".into()],
            ..Default::default()
        };
        register_extension_languages(&[a, b], &[]);
        let lang_b = Language::from_id("bucode-syntax-conflict-b");
        assert_eq!(Language::from_path(Path::new("x.bconf")), lang_b);
        assert_eq!(
            Language::from_path(Path::new("dir/BucodeConflictFile")),
            lang_b
        );
        assert_eq!(Language::from_path(Path::new("dir/x.bpat")), lang_b);
    }

}
