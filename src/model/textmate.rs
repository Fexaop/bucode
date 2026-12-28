//! Convert VS Code TextMate grammars (`.tmLanguage` / `.tmLanguage.json`) to
//! syntect `SyntaxDefinition`s.
//!
//! VS Code grammars use the TextMate schema (`scopeName`, `patterns`,
//! `repository`, `begin`/`end`, `match`, `captures`), while syntect only
//! parses Sublime `.sublime-syntax` definitions (`scope`, `match`/`push`/`pop`
//! contexts). This module translates the TextMate schema into a Sublime-style
//! syntax document (as YAML) and feeds it to syntect's loader so regex
//! preprocessing, newline handling, scope validation, and context linking all
//! stay in syntect.

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use syntect::parsing::{Regex, SyntaxDefinition};

/// TextMate grammars are untrusted extension input. Bound conversion work so
/// deeply nested or oversized grammars cannot exhaust the stack or memory.
const MAX_PATTERN_DEPTH: usize = 64;
const MAX_RULES: usize = 50_000;
const MAX_REGEX_BYTES: usize = 256 * 1024;
const MAX_REGEX_CACHE_ENTRIES: usize = 4096;
const MAX_SCOPE_BYTES: usize = 1024;

#[derive(Clone, Debug)]
enum Yaml {
    Null,
    Bool(bool),
    Str(String),
    Seq(Vec<Yaml>),
    Map(Vec<(YamlKey, Yaml)>),
}

#[derive(Clone, Debug)]
enum YamlKey {
    Str(String),
    Int(usize),
}

impl Yaml {
    fn map(entries: Vec<(&str, Yaml)>) -> Yaml {
        Yaml::Map(
            entries
                .into_iter()
                .map(|(key, value)| (YamlKey::Str(key.to_string()), value))
                .collect(),
        )
    }
}

fn emit_scalar(value: &Yaml) -> Option<String> {
    match value {
        Yaml::Null => Some("null".to_string()),
        Yaml::Bool(b) => Some(if *b { "true" } else { "false" }.to_string()),
        // JSON string escaping is valid inside YAML double-quoted scalars.
        Yaml::Str(s) => Some(serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())),
        _ => None,
    }
}

fn emit_key(key: &YamlKey) -> String {
    match key {
        YamlKey::Str(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()),
        YamlKey::Int(i) => i.to_string(),
    }
}

fn emit_yaml(value: &Yaml, indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    match value {
        Yaml::Seq(items) => {
            if items.is_empty() {
                out.push_str(&pad);
                out.push_str("[]\n");
                return;
            }
            for item in items {
                out.push_str(&pad);
                out.push('-');
                if let Some(scalar) = emit_scalar(item) {
                    out.push(' ');
                    out.push_str(&scalar);
                    out.push('\n');
                } else {
                    match item {
                        Yaml::Seq(v) if v.is_empty() => {
                            out.push_str(" []\n");
                        }
                        Yaml::Map(v) if v.is_empty() => {
                            out.push_str(" {}\n");
                        }
                        _ => {
                            out.push('\n');
                            emit_yaml(item, indent + 2, out);
                        }
                    }
                }
            }
        }
        Yaml::Map(entries) => {
            if entries.is_empty() {
                out.push_str(&pad);
                out.push_str("{}\n");
                return;
            }
            for (key, item) in entries {
                out.push_str(&pad);
                out.push_str(&emit_key(key));
                out.push(':');
                if let Some(scalar) = emit_scalar(item) {
                    out.push(' ');
                    out.push_str(&scalar);
                    out.push('\n');
                } else {
                    match item {
                        Yaml::Seq(v) if v.is_empty() => {
                            out.push_str(" []\n");
                        }
                        Yaml::Map(v) if v.is_empty() => {
                            out.push_str(" {}\n");
                        }
                        _ => {
                            out.push('\n');
                            emit_yaml(item, indent + 2, out);
                        }
                    }
                }
            }
        }
        _ => {
            if let Some(scalar) = emit_scalar(value) {
                out.push_str(&pad);
                out.push_str(&scalar);
                out.push('\n');
            }
        }
    }
}

fn yaml_string(value: &str) -> Yaml {
    Yaml::Str(value.to_string())
}

fn non_empty_string(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn scope_is_valid(scope: &str) -> bool {
    !scope.trim().is_empty()
        && scope.len() <= MAX_SCOPE_BYTES
        && scope
            .split_whitespace()
            .all(|part| part.trim_end_matches('.').split('.').count() <= 8)
}

fn scope_string(value: &Value) -> Option<String> {
    let scope = value.as_str()?.trim();
    if !scope_is_valid(scope) {
        return None;
    }
    Some(scope.to_string())
}

/// Mirror syntect's POSIX class rewrite so regex validation accepts the same
/// patterns its YAML loader rewrites.
fn rewrite_posix_classes(regex: &str) -> String {
    regex
        .replace("[:alpha:]", r"\p{L}")
        .replace("[:alnum:]", r"\p{L}\p{N}")
        .replace("[:lower:]", r"\p{Ll}")
        .replace("[:upper:]", r"\p{Lu}")
        .replace("[:digit:]", r"\p{Nd}")
}

/// Remove Oniguruma inline comments `(?# ... )`, which some grammars embed
/// across multiple lines and nested inside groups. `fancy-regex` (used by
/// syntect) rejects some placements, but comments never affect matching so
/// stripping them is lossless. Character classes are copied verbatim,
/// including escapes and nested POSIX classes like `[[:alpha:]]`.
fn strip_inline_comments(regex: &str) -> Option<String> {
    if !regex.contains("(?#") {
        return Some(regex.to_string());
    }
    let bytes = regex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                out.push(b'\\');
                i += 1;
                if i < bytes.len() {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b'[' => {
                out.push(b'[');
                i += 1;
                if i < bytes.len() && bytes[i] == b'^' {
                    out.push(b'^');
                    i += 1;
                }
                // An unescaped `]` right after `[` or `[^` is part of the class.
                if i < bytes.len() && bytes[i] == b']' {
                    out.push(b']');
                    i += 1;
                }
                let mut nesting = 0usize;
                while i < bytes.len() {
                    match bytes[i] {
                        b'\\' => {
                            out.push(b'\\');
                            i += 1;
                            if i < bytes.len() {
                                out.push(bytes[i]);
                                i += 1;
                            }
                        }
                        b'[' => {
                            out.push(b'[');
                            i += 1;
                            nesting += 1;
                        }
                        b']' => {
                            out.push(b']');
                            i += 1;
                            if nesting == 0 {
                                break;
                            }
                            nesting -= 1;
                        }
                        b => {
                            out.push(b);
                            i += 1;
                        }
                    }
                }
            }
            b'(' if bytes.get(i + 1) == Some(&b'?')
                && bytes.get(i + 2) == Some(&b'#') =>
            {
                let mut j = i + 3;
                let mut closed = false;
                while j < bytes.len() {
                    match bytes[j] {
                        // fancy-regex allows escaping `)` inside comments.
                        b'\\' => {
                            j += 1;
                            if j >= bytes.len() {
                                break;
                            }
                            j += 1;
                        }
                        b')' => {
                            j += 1;
                            closed = true;
                            break;
                        }
                        _ => j += 1,
                    }
                }
                if !closed {
                    // Leave unclosed comments invalid so the rule is dropped.
                    return None;
                }
                i = j;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn prepare_regex_inner(raw: &str, allow_backrefs: bool) -> Option<String> {
    if raw.is_empty() || raw.len() > MAX_REGEX_BYTES {
        return None;
    }
    let cleaned = strip_inline_comments(raw)?;
    if cleaned.is_empty() {
        return None;
    }
    let checked = if allow_backrefs {
        // Patterns pass through syntect's POSIX and backreference
        // preprocessing before they are compiled.
        let rewritten = rewrite_posix_classes(&cleaned);
        substitute_backref_placeholders(&rewritten)
    } else {
        // `firstLineMatch` is compiled as-is by syntect; an invalid regex
        // would panic lazily when first-line matching runs.
        cleaned.clone()
    };
    if Regex::try_compile(&checked).is_some() {
        return None;
    }
    Some(cleaned)
}

fn prepare_regex(raw: &str) -> Option<String> {
    prepare_regex_inner(raw, true)
}

fn prepare_first_line_regex(raw: &str) -> Option<String> {
    prepare_regex_inner(raw, false)
}

fn substitute_backref_placeholders(regex: &str) -> String {
    let mut out = String::with_capacity(regex.len());
    let mut chars = regex.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.peek().copied() {
                Some(d @ '0'..='9') => {
                    chars.next();
                    out.push_str("<placeholder_");
                    out.push(d);
                    out.push('>');
                }
                Some(next) => {
                    chars.next();
                    out.push('\\');
                    out.push(next);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn captures_yaml(rule: &Value, key: &str) -> Option<Yaml> {
    let captures = rule.get(key)?.as_object()?;
    let mut entries: Vec<(YamlKey, Yaml)> = Vec::new();
    for (index, value) in captures {
        let Ok(index_num) = index.parse::<usize>() else {
            continue;
        };
        let name = match value {
            Value::Object(obj) => obj.get("name").and_then(scope_string),
            other => scope_string(other),
        };
        if let Some(name) = name {
            entries.push((YamlKey::Int(index_num), yaml_string(&name)));
        }
    }
    if entries.is_empty() {
        None
    } else {
        Some(Yaml::Map(entries))
    }
}

fn include_target(entry: &Yaml) -> Option<&str> {
    let Yaml::Map(fields) = entry else {
        return None;
    };
    fields.iter().find_map(|(key, value)| match (key, value) {
        (YamlKey::Str(key), Yaml::Str(target)) if key == "include" => Some(target.as_str()),
        _ => None,
    })
}

/// Remove local includes to missing contexts and break include cycles. syntect's
/// `MatchIter` follows includes recursively without cycle detection, so a cyclic
/// grammar would loop forever (or overflow the stack) while tokenizing.
fn sanitize_context_includes(contexts: &mut HashMap<String, Yaml>) {
    let mut names: Vec<String> = contexts.keys().cloned().collect();
    names.sort();
    let index: HashMap<String, usize> = names
        .iter()
        .enumerate()
        .map(|(i, name)| (name.clone(), i))
        .collect();
    let mut edges: Vec<Vec<(usize, usize)>> = Vec::with_capacity(names.len());
    for name in &names {
        let Some(Yaml::Seq(entries)) = contexts.get_mut(name) else {
            edges.push(Vec::new());
            continue;
        };
        entries.retain(|entry| match include_target(entry) {
            Some(target)
                if !target.starts_with("scope:") && !target.ends_with(".sublime-syntax") =>
            {
                index.contains_key(target)
            }
            _ => true,
        });
        let mut local_edges = Vec::new();
        for (pos, entry) in entries.iter().enumerate() {
            let Some(target) = include_target(entry) else {
                continue;
            };
            if target.starts_with("scope:") || target.ends_with(".sublime-syntax") {
                continue;
            }
            if let Some(&target_idx) = index.get(target) {
                local_edges.push((pos, target_idx));
            }
        }
        edges.push(local_edges);
    }

    // Iterative DFS over sorted nodes: drop back edges that close a cycle.
    let mut removed: Vec<HashSet<usize>> = vec![HashSet::new(); names.len()];
    let mut color = vec![0u8; names.len()];
    for start in 0..names.len() {
        if color[start] != 0 {
            continue;
        }
        color[start] = 1;
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
        while let Some(frame) = stack.last_mut() {
            let node = frame.0;
            let Some(&(entry_pos, target)) = edges[node].get(frame.1) else {
                color[node] = 2;
                stack.pop();
                continue;
            };
            frame.1 += 1;
            if removed[node].contains(&entry_pos) {
                continue;
            }
            match color[target] {
                0 => {
                    color[target] = 1;
                    stack.push((target, 0));
                }
                1 => {
                    removed[node].insert(entry_pos);
                }
                _ => {}
            }
        }
    }
    for (i, name) in names.iter().enumerate() {
        if removed[i].is_empty() {
            continue;
        }
        if let Some(Yaml::Seq(entries)) = contexts.get_mut(name) {
            let removed_set = &removed[i];
            let mut pos = 0usize;
            entries.retain(|_| {
                let keep = !removed_set.contains(&pos);
                pos += 1;
                keep
            });
        }
    }
}

struct Converter<'a> {
    known_scopes: &'a HashSet<String>,
    self_scope: String,
    repo_keys: HashSet<String>,
    contexts: Vec<(String, Yaml)>,
    next_synthetic_id: usize,
    regex_cache: HashMap<String, Option<String>>,
    rule_count: usize,
}

impl<'a> Converter<'a> {
    fn new(grammar: &Value, known_scopes: &'a HashSet<String>, self_scope: String) -> Self {
        let mut repo_keys = HashSet::new();
        if let Some(repo) = grammar.get("repository").and_then(Value::as_object) {
            for key in repo.keys() {
                repo_keys.insert(key.clone());
            }
        }
        Converter {
            known_scopes,
            self_scope,
            repo_keys,
            contexts: Vec::new(),
            next_synthetic_id: 1,
            regex_cache: HashMap::new(),
            rule_count: 0,
        }
    }

    fn map_repo_name(&self, key: &str) -> String {
        // Context names that collide with syntect internals (or that syntect's
        // include parser treats specially) are hex-escaped into a unique,
        // plain-name context.
        let needs_mapping = matches!(
            key,
            "main" | "__start" | "__main" | "prototype" | "$top_level_main"
        ) || key.starts_with("__tm_")
            || key.starts_with("tm_repo_")
            || key.starts_with("scope:")
            || key.ends_with(".sublime-syntax")
            || key.contains('#');
        if !needs_mapping {
            return key.to_string();
        }
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut mapped = String::with_capacity("tm_repo_".len() + key.len() * 2);
        mapped.push_str("tm_repo_");
        for &byte in key.as_bytes() {
            mapped.push(HEX[(byte >> 4) as usize] as char);
            mapped.push(HEX[(byte & 0x0f) as usize] as char);
        }
        mapped
    }

    fn synthetic_context_name(&mut self) -> String {
        let id = self.next_synthetic_id;
        self.next_synthetic_id += 1;
        format!("__tm_ctx_{id}")
    }

    fn valid_regex(&mut self, raw: &str) -> Option<String> {
        if let Some(cached) = self.regex_cache.get(raw) {
            return cached.clone();
        }
        let prepared = prepare_regex(raw);
        if self.regex_cache.len() < MAX_REGEX_CACHE_ENTRIES {
            self.regex_cache.insert(raw.to_string(), prepared.clone());
        }
        prepared
    }

    fn take_rule_budget(&mut self) -> bool {
        if self.rule_count >= MAX_RULES {
            return false;
        }
        self.rule_count += 1;
        true
    }

    fn convert_patterns(&mut self, patterns: Option<&Value>, depth: usize) -> Vec<Yaml> {
        let mut out = Vec::new();
        if depth >= MAX_PATTERN_DEPTH {
            return out;
        }
        let Some(items) = patterns.and_then(Value::as_array) else {
            return out;
        };
        for rule in items {
            if self.rule_count >= MAX_RULES {
                break;
            }
            self.convert_rule(rule, &mut out, depth);
        }
        out
    }

    fn convert_rule(&mut self, rule: &Value, out: &mut Vec<Yaml>, depth: usize) {
        let Some(obj) = rule.as_object() else {
            return;
        };
        if !self.take_rule_budget() {
            return;
        }
        if let Some(raw) = obj.get("include").and_then(Value::as_str) {
            if let Some(converted) = self.convert_include(raw) {
                out.push(Yaml::map(vec![("include", yaml_string(&converted))]));
            }
            return;
        }
        if let Some(raw_match) = obj.get("match").and_then(Value::as_str) {
            let Some(raw_match) = self.valid_regex(raw_match) else {
                return;
            };
            let mut entries = vec![("match", yaml_string(&raw_match))];
            if let Some(scope) = obj.get("name").and_then(scope_string) {
                entries.push(("scope", yaml_string(&scope)));
            }
            if let Some(captures) = captures_yaml(rule, "captures") {
                entries.push(("captures", captures));
            }
            out.push(Yaml::map(entries));
            return;
        }
        if let Some(begin) = obj.get("begin").and_then(Value::as_str) {
            self.convert_begin(rule, begin, out, depth);
            return;
        }
        if let Some(patterns) = obj.get("patterns") {
            // Plain grouping rule: flatten its child rules into the parent.
            out.extend(self.convert_patterns(Some(patterns), depth + 1));
        }
    }

    fn convert_include(&self, raw: &str) -> Option<String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        if let Some(key) = raw.strip_prefix('#') {
            if !self.repo_keys.contains(key) {
                return None;
            }
            return Some(self.map_repo_name(key));
        }
        if matches!(raw, "$self" | "$base" | "$top_level_main") {
            return Some("main".to_string());
        }
        if let Some(rest) = raw.strip_prefix("scope:") {
            let base = rest.split('#').next().unwrap_or("");
            if base != self.self_scope && self.known_scopes.contains(base) {
                return Some(raw.to_string());
            }
            return None;
        }
        let base = raw.split('#').next().unwrap_or("");
        if base.is_empty() || base == self.self_scope || !self.known_scopes.contains(base) {
            return None;
        }
        Some(format!("scope:{raw}"))
    }

    fn convert_begin(&mut self, rule: &Value, begin: &str, out: &mut Vec<Yaml>, depth: usize) {
        let Some(obj) = rule.as_object() else {
            return;
        };
        let Some(end_raw) = obj.get("end").and_then(Value::as_str) else {
            // `begin`/`while` blocks need line-start while semantics syntect
            // does not model; skipping them is safer than leaking scopes.
            return;
        };
        let Some(begin) = self.valid_regex(begin) else {
            return;
        };
        let Some(end) = self.valid_regex(end_raw) else {
            return;
        };

        let inner = self.convert_patterns(obj.get("patterns"), depth + 1);
        let mut body_patterns: Vec<Yaml> = Vec::new();
        let mut end_entries = vec![
            ("match", yaml_string(&end)),
            ("pop", Yaml::Bool(true)),
        ];
        let end_captures = captures_yaml(rule, "endCaptures")
            .or_else(|| captures_yaml(rule, "captures"));
        if let Some(captures) = end_captures {
            end_entries.push(("captures", captures));
        }
        let end_rule = Yaml::map(end_entries);
        let apply_end_last = obj
            .get("applyEndPatternLast")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || obj
                .get("applyEndPatternLast")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                != 0;
        if apply_end_last {
            body_patterns.extend(inner);
            body_patterns.push(end_rule);
        } else {
            body_patterns.push(end_rule);
            body_patterns.extend(inner);
        }

        let context_name = self.synthetic_context_name();
        let mut context_entries: Vec<Yaml> = vec![Yaml::map(vec![(
            "meta_include_prototype",
            Yaml::Bool(false),
        )])];
        if let Some(name) = obj.get("name").and_then(scope_string) {
            context_entries.push(Yaml::map(vec![("meta_scope", yaml_string(&name))]));
        }
        if let Some(content) = obj.get("contentName").and_then(scope_string) {
            context_entries.push(Yaml::map(vec![(
                "meta_content_scope",
                yaml_string(&content),
            )]));
        }
        context_entries.extend(body_patterns);
        self.contexts
            .push((context_name.clone(), Yaml::Seq(context_entries)));

        let mut begin_entries = vec![
            ("match", yaml_string(&begin)),
            ("push", yaml_string(&context_name)),
        ];
        let begin_captures = captures_yaml(rule, "beginCaptures")
            .or_else(|| captures_yaml(rule, "captures"));
        if let Some(captures) = begin_captures {
            begin_entries.push(("captures", captures));
        }
        out.push(Yaml::map(begin_entries));
    }

    fn convert_repository(
        &mut self,
        grammar: &Value,
        contexts: &mut HashMap<String, Yaml>,
    ) -> Result<(), String> {
        let Some(repo) = grammar.get("repository").and_then(Value::as_object) else {
            return Ok(());
        };
        for (key, value) in repo {
            if !self.take_rule_budget() {
                break;
            }
            let patterns: Vec<Yaml> = if value
                .as_object()
                .is_some_and(|o| o.contains_key("patterns") && !o.contains_key("match") && !o.contains_key("begin") && !o.contains_key("include"))
            {
                self.convert_patterns(value.get("patterns"), 0)
            } else {
                let mut list = Vec::new();
                self.convert_rule(value, &mut list, 0);
                list
            };
            let mut entries: Vec<Yaml> = vec![Yaml::map(vec![(
                "meta_include_prototype",
                Yaml::Bool(false),
            )])];
            if let Some(value_obj) = value.as_object() {
                if !value_obj.contains_key("match") && !value_obj.contains_key("begin") {
                    if let Some(name) = value_obj.get("name").and_then(scope_string) {
                        entries.push(Yaml::map(vec![("meta_scope", yaml_string(&name))]));
                    }
                }
            }
            entries.extend(patterns);
            contexts.insert(self.map_repo_name(key), Yaml::Seq(entries));
        }
        Ok(())
    }

    fn build(
        mut self,
        grammar: &Value,
        fallback_name: &str,
        fallback_scope: &str,
    ) -> Result<SyntaxDefinition, String> {
        let scope = match grammar.get("scopeName") {
            Some(raw) => scope_string(raw)
                .ok_or_else(|| "grammar has invalid scopeName".to_string())?,
            None => {
                let fallback = fallback_scope.trim();
                if fallback.is_empty() {
                    return Err("grammar has no scopeName".to_string());
                }
                if !scope_is_valid(fallback) {
                    return Err(format!("grammar has invalid scopeName: {fallback}"));
                }
                fallback.to_string()
            }
        };
        let name = grammar
            .get("name")
            .and_then(non_empty_string)
            .unwrap_or_else(|| fallback_name.to_string());
        let file_extensions: Vec<Yaml> = grammar
            .get("fileTypes")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(non_empty_string)
                    .map(|s| yaml_string(&s))
                    .collect()
            })
            .unwrap_or_default();
        let first_line_match = grammar
            .get("firstLineMatch")
            .and_then(non_empty_string)
            .and_then(|raw| prepare_first_line_regex(&raw));

        let main_patterns = self.convert_patterns(grammar.get("patterns"), 0);

        let mut contexts: HashMap<String, Yaml> = HashMap::new();
        self.convert_repository(grammar, &mut contexts)?;
        for (name, context) in self.contexts {
            contexts.insert(name, context);
        }

        let mut main_entries: Vec<Yaml> = vec![Yaml::map(vec![(
            "meta_include_prototype",
            Yaml::Bool(false),
        )])];
        main_entries.extend(main_patterns);
        contexts.insert("main".to_string(), Yaml::Seq(main_entries));
        sanitize_context_includes(&mut contexts);

        // Deterministic output order keeps debugging/testing reproducible.
        let mut context_keys: Vec<String> = contexts.keys().cloned().collect();
        context_keys.sort();
        let context_entries: Vec<(YamlKey, Yaml)> = context_keys
            .into_iter()
            .map(|key| {
                (
                    YamlKey::Str(key.clone()),
                    contexts.remove(&key).unwrap_or(Yaml::Null),
                )
            })
            .collect();

        let mut root_entries: Vec<(YamlKey, Yaml)> = vec![
            (YamlKey::Str("name".to_string()), yaml_string(&name)),
            (YamlKey::Str("scope".to_string()), yaml_string(&scope)),
        ];
        if !file_extensions.is_empty() {
            root_entries.push((
                YamlKey::Str("file_extensions".to_string()),
                Yaml::Seq(file_extensions),
            ));
        }
        if let Some(first_line) = first_line_match {
            root_entries.push((
                YamlKey::Str("first_line_match".to_string()),
                yaml_string(&first_line),
            ));
        }
        root_entries.push((
            YamlKey::Str("contexts".to_string()),
            Yaml::Map(context_entries),
        ));

        let mut yaml = String::new();
        emit_yaml(&Yaml::Map(root_entries), 0, &mut yaml);

        SyntaxDefinition::load_from_str(&yaml, true, Some(&name))
            .map_err(|err| format!("{err}"))
    }
}

/// Convert a parsed TextMate grammar JSON value into a syntect syntax
/// definition. Cross-grammar includes are dropped when the target scope is not
/// present in `known_scopes` so syntect never emits unresolved references.
pub fn convert_textmate(
    grammar: &Value,
    fallback_name: &str,
    fallback_scope: &str,
    known_scopes: &HashSet<String>,
) -> Result<SyntaxDefinition, String> {
    if !grammar.is_object() {
        return Err("TextMate grammar is not an object".to_string());
    }
    if grammar.get("scopeName").and_then(Value::as_str).is_none()
        && grammar.get("patterns").and_then(Value::as_array).is_none()
        && grammar.get("repository").and_then(Value::as_object).is_none()
    {
        return Err("not a TextMate grammar".to_string());
    }
    let self_scope = grammar
        .get("scopeName")
        .and_then(scope_string)
        .unwrap_or_else(|| fallback_scope.trim().to_string());
    let converter = Converter::new(grammar, known_scopes, self_scope);
    converter.build(grammar, fallback_name, fallback_scope)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxSet};

    fn scopes_by_text_with_stack<'a>(
        set: &SyntaxSet,
        state: &mut ParseState,
        stack: &mut ScopeStack,
        line: &'a str,
    ) -> Vec<(&'a str, String)> {
        let ops = state.parse_line(line, set).expect("parse line");
        let mut out = Vec::new();
        let mut pos = 0usize;
        let current = |stack: &ScopeStack| {
            stack
                .as_slice()
                .iter()
                .map(|s| s.build_string())
                .collect::<Vec<_>>()
                .join(" ")
        };
        for (off, op) in ops {
            if off > pos {
                out.push((&line[pos..off], current(stack)));
                pos = off;
            }
            stack.apply(&op).expect("apply scope op");
        }
        if pos < line.len() {
            out.push((&line[pos..], current(stack)));
        }
        out
    }

    fn scopes_by_text<'a>(
        set: &SyntaxSet,
        state: &mut ParseState,
        line: &'a str,
    ) -> Vec<(&'a str, String)> {
        scopes_by_text_with_stack(set, state, &mut ScopeStack::new(), line)
    }

    fn scope_for<'a>(pieces: &[(&'a str, String)], token: &str) -> String {
        pieces
            .iter()
            .filter(|(text, _)| text.contains(token))
            .map(|(_, scope)| scope.clone())
            .collect::<Vec<_>>()
            .join(" | ")
    }

    #[test]
    fn converts_textmate_rules_captures_and_includes() {
        let grammar = json!({
            "name": "Acme",
            "scopeName": "source.acme",
            "patterns": [
                { "include": "#comments" },
                { "include": "#strings" },
                {
                    "match": "\\b(fn)\\s+([A-Za-z_]+)",
                    "captures": {
                        "1": { "name": "keyword.declaration.acme" },
                        "2": { "name": "entity.name.function.acme" }
                    }
                },
                { "match": "\\b(return)\\b", "name": "keyword.control.acme" }
            ],
            "repository": {
                "comments": { "patterns": [
                    { "name": "comment.line.acme", "match": "//.*$" }
                ]},
                "strings": {
                    "name": "string.quoted.double.acme",
                    "contentName": "string.quoted.double.content.acme",
                    "begin": "\"",
                    "end": "\"",
                    "patterns": [
                        { "match": "\\\\.", "name": "constant.character.escape.acme" }
                    ]
                }
            }
        });
        let known = HashSet::from(["source.acme".to_string()]);
        let def = convert_textmate(&grammar, "Acme", "source.acme", &known).expect("convert");
        assert_eq!(def.scope.build_string(), "source.acme");

        let mut builder = SyntaxSet::new().into_builder();
        builder.add(def);
        let set = builder.build();
        assert!(set.find_unlinked_contexts().is_empty());
        let syntax = set
            .find_syntax_by_scope(Scope::new("source.acme").unwrap())
            .expect("syntax by scope");
        let mut state = ParseState::new(syntax);
        let line = "fn foo() // hi";
        let pieces = scopes_by_text(&set, &mut state, line);
        assert!(scope_for(&pieces, "fn").contains("keyword.declaration.acme"));
        assert!(scope_for(&pieces, "foo").contains("entity.name.function.acme"));
        assert!(scope_for(&pieces, "// hi").contains("comment.line.acme"));

        let line = "\"a\\nb\" return";
        let pieces = scopes_by_text(&set, &mut state, line);
        assert!(pieces.iter().any(|(text, scope)| {
            *text == "a" && scope.contains("string.quoted.double")
        }));
        assert!(scope_for(&pieces, "\\n").contains("constant.character.escape.acme"));
        assert!(scope_for(&pieces, "return").contains("keyword.control.acme"));
    }

    #[test]
    fn drops_unknown_cross_scope_includes() {
        let grammar = json!({
            "name": "Acme",
            "scopeName": "source.acme2",
            "patterns": [
                { "include": "source.missing#thing" },
                { "name": "keyword.control.acme2", "match": "go" }
            ]
        });
        let known = HashSet::from(["source.acme2".to_string()]);
        let def = convert_textmate(&grammar, "Acme", "source.acme2", &known).expect("convert");
        let mut builder = SyntaxSet::new().into_builder();
        builder.add(def);
        let set = builder.build();
        assert!(set.find_unlinked_contexts().is_empty());
    }

    #[test]
    fn drops_external_include_of_own_scope() {
        let grammar = json!({
            "name": "Self",
            "scopeName": "source.self",
            "patterns": [
                { "include": "source.self" },
                { "include": "scope:source.self#sub" },
                { "match": "go", "name": "keyword.control.self" }
            ]
        });
        let known = HashSet::from(["source.self".to_string()]);
        let def = convert_textmate(&grammar, "Self", "source.self", &known).expect("convert");
        let mut builder = SyntaxSet::new().into_builder();
        builder.add(def);
        let set = builder.build();
        assert!(set.find_unlinked_contexts().is_empty());
        let syntax = set
            .find_syntax_by_scope(Scope::new("source.self").unwrap())
            .expect("syntax by scope");
        let mut state = ParseState::new(syntax);
        let pieces = scopes_by_text(&set, &mut state, "go\n");
        assert!(scope_for(&pieces, "go").contains("keyword.control.self"));
    }

    #[test]
    fn sanitizes_inline_comments_and_rewrites_posix_classes() {
        assert_eq!(
            strip_inline_comments(r"a(?# note \) still)a").as_deref(),
            Some("aa")
        );
        assert_eq!(
            strip_inline_comments(r"[(?#]").as_deref(),
            Some("[(?#]")
        );
        assert_eq!(
            strip_inline_comments(r"[[:alpha:](?#]").as_deref(),
            Some("[[:alpha:](?#]")
        );
        assert_eq!(strip_inline_comments(r"a(?# unclosed"), None);
        assert_eq!(strip_inline_comments("plain"), Some("plain".to_string()));

        assert_eq!(prepare_regex(r"\b(if)\b").as_deref(), Some(r"\b(if)\b"));
        assert_eq!(prepare_regex(""), None);
        assert_eq!(prepare_regex(r"(?# only a comment)"), None);
        assert_eq!(prepare_regex("("), None);
        assert_eq!(prepare_regex(r"[[:alpha:]]+").as_deref(), Some(r"[[:alpha:]]+"));
        assert!(prepare_regex(&"a".repeat(MAX_REGEX_BYTES + 1)).is_none());

        assert_eq!(
            prepare_first_line_regex("^#!/bin/sh"),
            Some("^#!/bin/sh".to_string())
        );
        assert_eq!(prepare_first_line_regex("("), None);
        assert_eq!(prepare_first_line_regex(r"(?# only a comment)"), None);

        assert!(scope_is_valid("source.acme"));
        assert!(!scope_is_valid("a.b.c.d.e.f.g.h.i"));
        assert!(!scope_is_valid(&"a".repeat(MAX_SCOPE_BYTES + 1)));
    }

    #[test]
    fn caches_validated_regexes_per_grammar() {
        let grammar = json!({});
        let known = HashSet::new();
        let mut converter = Converter::new(&grammar, &known, "source.test".to_string());
        assert_eq!(
            converter.valid_regex(r"//.*$"),
            Some(r"//.*$".to_string())
        );
        assert_eq!(
            converter.valid_regex(r"//.*$"),
            Some(r"//.*$".to_string())
        );
        assert_eq!(converter.regex_cache.len(), 1);
        assert_eq!(converter.valid_regex("("), None);
        assert_eq!(converter.valid_regex("("), None);
        assert_eq!(converter.regex_cache.len(), 2);
    }

    #[test]
    fn multi_line_begin_end_state_and_captures() {
        let grammar = json!({
            "name": "Acme Multi",
            "scopeName": "source.acme.multi",
            "patterns": [
                {
                    "name": "comment.block.acme",
                    "contentName": "comment.block.content.acme",
                    "begin": "/\\*",
                    "end": "\\*/",
                    "beginCaptures": {
                        "0": { "name": "punctuation.definition.comment.begin.acme" }
                    },
                    "endCaptures": {
                        "0": { "name": "punctuation.definition.comment.end.acme" }
                    }
                },
                { "match": "\\b(if)\\b", "name": "keyword.control.acme" }
            ]
        });
        let known = HashSet::from(["source.acme.multi".to_string()]);
        let def = convert_textmate(&grammar, "Acme Multi", "source.acme.multi", &known)
            .expect("convert");
        let mut builder = SyntaxSet::new().into_builder();
        builder.add(def);
        let set = builder.build();
        assert!(set.find_unlinked_contexts().is_empty());
        let syntax = set
            .find_syntax_by_scope(Scope::new("source.acme.multi").unwrap())
            .expect("syntax by scope");
        let mut state = ParseState::new(syntax);
        let mut stack = ScopeStack::new();

        let line = "/* open\n";
        let pieces = scopes_by_text_with_stack(&set, &mut state, &mut stack, line);
        assert!(scope_for(&pieces, "open").contains("comment.block.acme"));
        let begin_scope = scope_for(&pieces, "/*");
        assert!(begin_scope.contains("punctuation.definition.comment.begin.acme"));
        assert_eq!(
            begin_scope
                .split_whitespace()
                .filter(|scope| *scope == "comment.block.acme")
                .count(),
            1
        );

        let line = "still inside\n";
        let pieces = scopes_by_text_with_stack(&set, &mut state, &mut stack, line);
        assert!(scope_for(&pieces, "still inside").contains("comment.block.acme"));
        assert!(scope_for(&pieces, "still inside").contains("comment.block.content.acme"));

        let line = "closed */ if\n";
        let pieces = scopes_by_text_with_stack(&set, &mut state, &mut stack, line);
        assert!(scope_for(&pieces, "closed").contains("comment.block.acme"));
        let end_scope = scope_for(&pieces, "*/");
        assert!(end_scope.contains("comment.block.acme"));
        assert!(end_scope.contains("punctuation.definition.comment.end.acme"));
        let if_scope = scope_for(&pieces, "if");
        assert!(if_scope.contains("keyword.control.acme"));
        assert!(!if_scope.contains("comment.block.acme"));

        let line = "/* inline */ if\n";
        let pieces = scopes_by_text_with_stack(&set, &mut state, &mut stack, line);
        assert!(scope_for(&pieces, "inline").contains("comment.block.acme"));
        let if_scope = scope_for(&pieces, "if");
        assert!(if_scope.contains("keyword.control.acme"));
        assert!(!if_scope.contains("comment.block.acme"));
    }

    #[test]
    fn drops_empty_invalid_and_unsupported_rules() {
        let grammar = json!({
            "name": "Acme Bad Rules",
            "scopeName": "source.acme.bad",
            "firstLineMatch": "(",
            "patterns": [
                { "match": "", "name": "bad.empty" },
                { "match": "(?# only comment)", "name": "bad.comment" },
                { "match": "(", "name": "bad.invalid" },
                { "begin": "", "end": "x", "name": "bad.begin.empty" },
                { "begin": "x", "end": "(", "name": "bad.end.invalid" },
                { "begin": "\\{", "name": "bad.while" },
                { "match": "\\bbad\\b", "name": "a.b.c.d.e.f.g.h.i" },
                { "match": "(cap)", "captures": { "1": "a.b.c.d.e.f.g.h.i" } },
                { "match": "\\bok\\b", "name": "keyword.ok" }
            ]
        });
        let known = HashSet::from(["source.acme.bad".to_string()]);
        let def = convert_textmate(&grammar, "Acme Bad Rules", "source.acme.bad", &known)
            .expect("convert");
        assert!(def.first_line_match.is_none());
        let mut builder = SyntaxSet::new().into_builder();
        builder.add(def);
        let set = builder.build();
        assert!(set.find_unlinked_contexts().is_empty());
        let syntax = set
            .find_syntax_by_scope(Scope::new("source.acme.bad").unwrap())
            .expect("syntax by scope");
        let mut state = ParseState::new(syntax);

        let pieces = scopes_by_text(&set, &mut state, "ok bad\n");
        assert!(scope_for(&pieces, "ok").contains("keyword.ok"));
        assert!(pieces
            .iter()
            .all(|(_, scope)| !scope.contains("bad.")));
    }

    #[test]
    fn rejects_invalid_grammar_scope() {
        let grammar = json!({
            "name": "Bad Scope",
            "scopeName": "a.b.c.d.e.f.g.h.i",
            "patterns": []
        });
        let known = HashSet::new();
        assert!(convert_textmate(&grammar, "Bad Scope", "", &known).is_err());
        assert!(
            convert_textmate(&grammar, "Bad Scope", "source.fallback", &known).is_err()
        );

        let fallback = json!({
            "name": "Fallback Scope",
            "patterns": []
        });
        let def = convert_textmate(&fallback, "Fallback", "source.fallback", &known)
            .expect("fallback scope");
        assert_eq!(def.scope.build_string(), "source.fallback");

        let bad_fallback = json!({
            "name": "Bad Fallback",
            "patterns": []
        });
        assert!(
            convert_textmate(&bad_fallback, "Bad Fallback", "a.b.c.d.e.f.g.h.i", &known)
                .is_err()
        );
    }

    #[test]
    fn breaks_local_include_cycles() {
        let grammar = json!({
            "name": "Cycle",
            "scopeName": "source.cycle",
            "patterns": [
                { "include": "#a" },
                { "include": "$self" }
            ],
            "repository": {
                "a": { "patterns": [
                    { "include": "#b" },
                    { "match": "x", "name": "scope.x" }
                ]},
                "b": { "patterns": [
                    { "include": "#a" },
                    { "match": "y", "name": "scope.y" }
                ]}
            }
        });
        let known = HashSet::from(["source.cycle".to_string()]);
        let def = convert_textmate(&grammar, "Cycle", "source.cycle", &known).expect("convert");
        let mut builder = SyntaxSet::new().into_builder();
        builder.add(def);
        let set = builder.build();
        assert!(set.find_unlinked_contexts().is_empty());
        let syntax = set
            .find_syntax_by_scope(Scope::new("source.cycle").unwrap())
            .expect("syntax by scope");
        let mut state = ParseState::new(syntax);
        let pieces = scopes_by_text(&set, &mut state, "x y\n");
        assert!(scope_for(&pieces, "x").contains("scope.x"));
        assert!(scope_for(&pieces, "y").contains("scope.y"));
    }

    #[test]
    fn escapes_reserved_and_special_repository_names() {
        let grammar = json!({
            "name": "Repo Names",
            "scopeName": "source.repo.names",
            "patterns": [
                { "include": "#main" },
                { "include": "#tm_repo_main" },
                { "include": "#prototype" },
                { "include": "#has#hash" },
                { "include": "#scope:weird" }
            ],
            "repository": {
                "main": { "match": "m", "name": "scope.m" },
                "tm_repo_main": { "match": "t", "name": "scope.t" },
                "prototype": { "match": "p", "name": "scope.p" },
                "has#hash": { "match": "h", "name": "scope.h" },
                "scope:weird": { "match": "w", "name": "scope.w" }
            }
        });
        let known = HashSet::from(["source.repo.names".to_string()]);
        let def = convert_textmate(&grammar, "Repo Names", "source.repo.names", &known)
            .expect("convert");
        let mut builder = SyntaxSet::new().into_builder();
        builder.add(def);
        let set = builder.build();
        assert!(set.find_unlinked_contexts().is_empty());
        let syntax = set
            .find_syntax_by_scope(Scope::new("source.repo.names").unwrap())
            .expect("syntax by scope");
        let mut state = ParseState::new(syntax);
        let pieces = scopes_by_text(&set, &mut state, "m t p h w\n");
        assert!(scope_for(&pieces, "m").contains("scope.m"));
        assert!(scope_for(&pieces, "t").contains("scope.t"));
        assert!(scope_for(&pieces, "p").contains("scope.p"));
        assert!(scope_for(&pieces, "h").contains("scope.h"));
        assert!(scope_for(&pieces, "w").contains("scope.w"));
    }

    #[test]
    fn bounds_deep_pattern_nesting() {
        let mut deep = json!({ "match": "deep", "name": "keyword.deep" });
        for _ in 0..512 {
            deep = json!({ "patterns": [deep] });
        }
        let mut shallow = json!({ "match": "shallow", "name": "keyword.shallow" });
        for _ in 0..8 {
            shallow = json!({ "patterns": [shallow] });
        }
        let grammar = json!({
            "name": "Deep",
            "scopeName": "source.deep",
            "patterns": [deep, shallow]
        });
        let known = HashSet::from(["source.deep".to_string()]);
        let def = convert_textmate(&grammar, "Deep", "source.deep", &known).expect("convert");
        let mut builder = SyntaxSet::new().into_builder();
        builder.add(def);
        let set = builder.build();
        assert!(set.find_unlinked_contexts().is_empty());
        let syntax = set
            .find_syntax_by_scope(Scope::new("source.deep").unwrap())
            .expect("syntax by scope");
        let mut state = ParseState::new(syntax);
        let pieces = scopes_by_text(&set, &mut state, "deep\n");
        assert!(!scope_for(&pieces, "deep").contains("keyword.deep"));
        let pieces = scopes_by_text(&set, &mut state, "shallow\n");
        assert!(scope_for(&pieces, "shallow").contains("keyword.shallow"));
    }

}
