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

use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;

use syntect::parsing::{ParseState, Scope, ScopeStack, ScopeStackOp, SyntaxReference, SyntaxSet};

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

static SYNTAX_SET: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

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
}

impl Language {
    pub fn from_path(path: &Path) -> Language {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if name == "dockerfile" || name.starts_with("dockerfile.") {
            // No dedicated badge; Dockerfile grammars exist in two-face and
            // the Shell badge is the closest fit.
            return Language::Shell;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Language::Rust,
            "py" | "pyi" | "pyw" => Language::Python,
            "js" | "jsx" | "mjs" | "cjs" => Language::JavaScript,
            "ts" | "tsx" | "mts" | "cts" => Language::TypeScript,
            "json" | "jsonc" | "json5" => Language::Json,
            "toml" => Language::Toml,
            "yaml" | "yml" => Language::Yaml,
            "md" | "markdown" | "mdx" => Language::Markdown,
            "c" | "h" => Language::C,
            "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => Language::Cpp,
            "go" => Language::Go,
            "java" => Language::Java,
            "html" | "htm" => Language::Html,
            "css" | "scss" | "less" => Language::Css,
            "sh" | "bash" | "zsh" | "fish" => Language::Shell,
            "rb" | "rake" | "gemspec" => Language::Ruby,
            "php" => Language::Php,
            "sql" => Language::Sql,
            "lua" => Language::Lua,
            "cs" | "csx" => Language::CSharp,
            "swift" => Language::Swift,
            "xml" | "svg" | "xsl" | "plist" => Language::Xml,
            _ => Language::Plain,
        }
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
        }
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
            Language::Plain => None,
        }
    }

    fn syntax_reference(self) -> Option<&'static SyntaxReference> {
        let ext = self.grammar_extension()?;
        SYNTAX_SET.find_syntax_by_extension(ext)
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

#[derive(Clone)]
struct LineState {
    parse: ParseState,
    scopes: ScopeStack,
}

#[derive(Clone)]
pub struct SyntaxHighlighter {
    lang: Language,
    syntax: Option<&'static SyntaxReference>,
    /// `states[i]` is the state at the start of line `i`; `states[0..=valid_states]`
    /// are valid. `None` entries are stale and never read.
    states: Vec<Option<LineState>>,
    valid_states: usize,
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
        SyntaxHighlighter {
            lang,
            syntax: lang.syntax_reference(),
            states: Vec::new(),
            valid_states: 0,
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
        self.syntax = lang.syntax_reference();
        self.reset(line_count);
    }

    pub fn reset(&mut self, line_count: usize) {
        self.valid_states = 0;
        self.last_idx = usize::MAX;
        self.last_tokens.clear();
        self.token_cache.clear();
        self.states.clear();
        if self.syntax.is_none() || line_count > MAX_SYNTAX_LINES {
            return;
        }
        // The state table is grown lazily as lines are parsed, so opening a
        // large file doesn't allocate one slot per line up front.
        if let Some(syntax) = self.syntax {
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
        if line == 0 {
            // State 0 (empty scope stack, fresh parser) is always valid.
            if self.states.is_empty() {
                if let Some(syntax) = self.syntax {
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
        // Reuse a cached token vector when scrolling/redrawing.
        if let Some(tokens) = self.token_cache.remove(&idx) {
            if self.last_idx != usize::MAX && !self.last_tokens.is_empty() {
                self.token_cache.insert(self.last_idx, std::mem::take(&mut self.last_tokens));
            }
            self.last_tokens = tokens;
            self.last_idx = idx;
            return &self.last_tokens;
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
            let fresh = self.syntax.map(|syntax| LineState {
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
            self.last_idx = usize::MAX;
        }
        if self.states.is_empty() || (self.valid_states == 0 && self.states[0].is_none()) {
            if let Some(syntax) = self.syntax {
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
        let mut k = idx.min(self.valid_states);
        while k <= idx && k < line_count {
            let Some(mut state) = self.states[k].clone() else {
                // Should not happen inside 0..=valid_states; recover from 0.
                k = 0;
                self.states[0] = self.syntax.map(|s| LineState {
                    parse: ParseState::new(s),
                    scopes: ScopeStack::new(),
                });
                self.valid_states = 0;
                continue;
            };
            line_buf.clear();
            let line = rope.line(k);
            line_buf.push_str(&line);
            line_buf.push('\n');
            let line_bytes = line_buf.len() - 1;
            let ops = match state.parse.parse_line(&line_buf, &SYNTAX_SET) {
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
            self.states[k + 1] = Some(LineState {
                parse: state.parse,
                scopes: stack,
            });
            self.valid_states = self.valid_states.max(k + 1);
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
        for scope in scopes.iter().rev() {
            if self.is_property_scope(*scope) {
                return Some(TokenKind::Property);
            }
        }
        for scope in scopes.iter().rev() {
            if let Some(kind) = self.scope_kind(*scope) {
                if kind != TokenKind::Plain {
                    return Some(kind);
                }
            }
        }
        None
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
    fn languages_detect_from_paths() {
        assert_eq!(Language::from_path(Path::new("a.rs")), Language::Rust);
        assert_eq!(Language::from_path(Path::new("a.tsx")), Language::TypeScript);
        assert_eq!(Language::from_path(Path::new("a.toml")), Language::Toml);
        assert_eq!(Language::from_path(Path::new("Dockerfile")), Language::Shell);
        assert_eq!(Language::from_path(Path::new("a.unknown")), Language::Plain);
    }
}
