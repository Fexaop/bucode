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

fn scope_string(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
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
/// across multiple lines. `fancy-regex` (used by syntect) rejects them, but
/// comments never affect matching so stripping them is lossless.
fn strip_inline_comments(regex: &str) -> String {
    let chars: Vec<char> = regex.chars().collect();
    let mut out = String::with_capacity(regex.len());
    let mut i = 0usize;
    let mut in_class = false;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' {
            out.push(ch);
            if i + 1 < chars.len() {
                out.push(chars[i + 1]);
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if in_class {
            if ch == ']' {
                in_class = false;
            }
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '[' {
            in_class = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '(' && chars.get(i + 1) == Some(&'?') && chars.get(i + 2) == Some(&'#') {
            i += 3;
            while i < chars.len() && chars[i] != ')' {
                i += 1;
            }
            if i < chars.len() {
                i += 1;
            }
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn sanitize_regex(raw: &str) -> String {
    strip_inline_comments(raw)
}

fn regex_is_valid(raw: &str) -> bool {
    let cleaned = sanitize_regex(raw);
    let rewritten = rewrite_posix_classes(&cleaned);
    // Backreferences are substituted by syntect before compilation; a
    // standalone backreference may fail to compile as-is in some engines.
    let checked = substitute_backref_placeholders(&rewritten);
    Regex::try_compile(&checked).is_none()
}

fn substitute_backref_placeholders(regex: &str) -> String {
    let mut out = String::with_capacity(regex.len());
    let mut chars = regex.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.peek().copied() {
                Some(d @ '0'..='9') => {
                    chars.next();
                    out.push_str(&format!("<placeholder_{d}>"));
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
            Value::String(s) => Some(s.clone()),
            Value::Object(obj) => obj.get("name").and_then(scope_string),
            _ => None,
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

struct Converter<'a> {
    known_scopes: &'a HashSet<String>,
    repo_keys: HashSet<String>,
    contexts: Vec<(String, Yaml)>,
    next_synthetic_id: usize,
}

impl<'a> Converter<'a> {
    fn new(grammar: &Value, known_scopes: &'a HashSet<String>) -> Self {
        let mut repo_keys = HashSet::new();
        if let Some(repo) = grammar.get("repository").and_then(Value::as_object) {
            for key in repo.keys() {
                repo_keys.insert(key.clone());
            }
        }
        Converter {
            known_scopes,
            repo_keys,
            contexts: Vec::new(),
            next_synthetic_id: 1,
        }
    }

    fn map_repo_name(&self, key: &str) -> String {
        if matches!(key, "main" | "__start" | "__main" | "prototype") || key.starts_with("__tm_") {
            format!("tm_repo_{key}")
        } else {
            key.to_string()
        }
    }

    fn synthetic_context_name(&mut self) -> String {
        let id = self.next_synthetic_id;
        self.next_synthetic_id += 1;
        format!("__tm_ctx_{id}")
    }

    fn convert_patterns(&mut self, patterns: Option<&Value>) -> Vec<Yaml> {
        let mut out = Vec::new();
        let Some(items) = patterns.and_then(Value::as_array) else {
            return out;
        };
        for rule in items {
            self.convert_rule(rule, &mut out);
        }
        out
    }

    fn convert_rule(&mut self, rule: &Value, out: &mut Vec<Yaml>) {
        let Some(obj) = rule.as_object() else {
            return;
        };
        if let Some(raw) = obj.get("include").and_then(Value::as_str) {
            if let Some(converted) = self.convert_include(raw) {
                out.push(Yaml::map(vec![("include", yaml_string(&converted))]));
            }
            return;
        }
        if let Some(raw_match) = obj.get("match").and_then(Value::as_str) {
            if !regex_is_valid(raw_match) {
                return;
            }
            let raw_match = sanitize_regex(raw_match);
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
            self.convert_begin(rule, begin, out);
            return;
        }
        if let Some(patterns) = obj.get("patterns") {
            // Plain grouping rule: flatten its child rules into the parent.
            out.extend(self.convert_patterns(Some(patterns)));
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
            if self.known_scopes.contains(base) {
                return Some(raw.to_string());
            }
            return None;
        }
        let base = raw.split('#').next().unwrap_or("");
        if base.is_empty() || !self.known_scopes.contains(base) {
            return None;
        }
        Some(format!("scope:{raw}"))
    }

    fn convert_begin(&mut self, rule: &Value, begin: &str, out: &mut Vec<Yaml>) {
        if !regex_is_valid(begin) {
            return;
        }
        let obj = rule.as_object().unwrap();
        let end = obj.get("end").and_then(Value::as_str);
        if end.is_none() {
            // `begin`/`while` blocks need line-start while semantics syntect
            // does not model; skipping them is safer than leaking scopes.
            return;
        }
        let end = end.unwrap();
        if !regex_is_valid(end) {
            return;
        }
        let begin = sanitize_regex(begin);
        let end = sanitize_regex(end);

        let inner = self.convert_patterns(obj.get("patterns"));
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
        if let Some(scope) = obj.get("name").and_then(scope_string) {
            begin_entries.push(("scope", yaml_string(&scope)));
        }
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
            let patterns: Vec<Yaml> = if value
                .as_object()
                .is_some_and(|o| o.contains_key("patterns") && !o.contains_key("match") && !o.contains_key("begin") && !o.contains_key("include"))
            {
                self.convert_patterns(value.get("patterns"))
            } else {
                let mut list = Vec::new();
                self.convert_rule(value, &mut list);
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
        let scope = grammar
            .get("scopeName")
            .and_then(scope_string)
            .unwrap_or_else(|| fallback_scope.to_string());
        if scope.trim().is_empty() {
            return Err("grammar has no scopeName".to_string());
        }
        let name = grammar
            .get("name")
            .and_then(scope_string)
            .unwrap_or_else(|| fallback_name.to_string());
        let file_extensions: Vec<Yaml> = grammar
            .get("fileTypes")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(scope_string)
                    .map(|s| yaml_string(&s))
                    .collect()
            })
            .unwrap_or_default();
        let first_line_match = grammar
            .get("firstLineMatch")
            .and_then(scope_string);

        let main_patterns = self.convert_patterns(grammar.get("patterns"));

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
            if regex_is_valid(&first_line) {
                root_entries.push((
                    YamlKey::Str("first_line_match".to_string()),
                    yaml_string(&sanitize_regex(&first_line)),
                ));
            }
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
    let converter = Converter::new(grammar, known_scopes);
    converter.build(grammar, fallback_name, fallback_scope)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxSet};

    fn scopes_by_text<'a>(
        set: &SyntaxSet,
        state: &mut ParseState,
        line: &'a str,
    ) -> Vec<(&'a str, String)> {
        let ops = state.parse_line(line, set).expect("parse line");
        let mut stack = ScopeStack::new();
        let mut out = Vec::new();
        let mut pos = 0usize;
        for (off, op) in ops {
            if off > pos {
                out.push((
                    &line[pos..off],
                    stack
                        .as_slice()
                        .iter()
                        .map(|s| s.build_string())
                        .collect::<Vec<_>>()
                        .join(" "),
                ));
                pos = off;
            }
            stack.apply(&op).expect("apply scope op");
        }
        if pos < line.len() {
            out.push((
                &line[pos..],
                stack
                    .as_slice()
                    .iter()
                    .map(|s| s.build_string())
                    .collect::<Vec<_>>()
                    .join(" "),
            ));
        }
        out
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



}
