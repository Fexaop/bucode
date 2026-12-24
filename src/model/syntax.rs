//! Syntax highlighting: language detection and a stateful, line-based lexer.
//!
//! Plain data, no UI. Tokens are byte ranges within a line. The highlighter
//! keeps the lexer state at the start of each line and recomputes lazily from
//! the first changed line, so editing line 5000 of a large file costs only
//! that line.

use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    Plain,
}

impl Language {
    pub fn from_path(path: &Path) -> Language {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Language::Rust,
            "py" | "pyi" => Language::Python,
            "js" | "jsx" | "mjs" | "cjs" => Language::JavaScript,
            "ts" | "tsx" | "mts" | "cts" => Language::TypeScript,
            "json" | "jsonc" => Language::Json,
            "toml" => Language::Toml,
            "yaml" | "yml" => Language::Yaml,
            "md" | "markdown" => Language::Markdown,
            "c" | "h" => Language::C,
            "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => Language::Cpp,
            "go" => Language::Go,
            "java" => Language::Java,
            "html" | "htm" => Language::Html,
            "css" => Language::Css,
            "sh" | "bash" | "zsh" => Language::Shell,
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
            Language::Plain => "",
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

/// Lexer states carried across lines.
const ST_NORMAL: u32 = 0;
const ST_BLOCK_COMMENT: u32 = 1; // 1..=15: nested block comment depth
const ST_PY_SINGLE: u32 = 20; // ''' ... '''
const ST_PY_DOUBLE: u32 = 21; // """ ... """
const ST_JS_TEMPLATE: u32 = 22; // ` ... `
const ST_MD_FENCE: u32 = 23; // ``` ... ```
const ST_HTML_COMMENT: u32 = 24; // <!-- ... -->

#[derive(Clone, Debug)]
pub struct SyntaxHighlighter {
    lang: Language,
    /// `states[i]` is the lexer state at the start of line `i`.
    /// `states[0..=valid_states]` are valid.
    states: Vec<u32>,
    valid_states: usize,
    last_idx: usize,
    last_tokens: Vec<Token>,
}

impl SyntaxHighlighter {
    pub fn new(lang: Language) -> Self {
        SyntaxHighlighter {
            lang,
            states: vec![0],
            valid_states: 0,
            last_idx: usize::MAX,
            last_tokens: Vec::new(),
        }
    }

    pub fn set_language(&mut self, lang: Language, line_count: usize) {
        self.lang = lang;
        self.reset(line_count);
    }

    pub fn reset(&mut self, line_count: usize) {
        self.states.clear();
        self.states.resize(line_count + 1, 0);
        self.valid_states = 0;
        self.last_idx = usize::MAX;
        self.last_tokens.clear();
    }

    /// Lines changed at or after `line`; drop cached states from there.
    pub fn invalidate(&mut self, line: usize) {
        let line = line.min(self.valid_states);
        self.valid_states = line;
        if line == 0 {
            self.states[0] = 0;
        }
        self.last_idx = usize::MAX;
    }

    /// The line count changed (newlines inserted or removed).
    pub fn on_lines_changed(&mut self, line_count: usize, first_changed_line: usize) {
        self.invalidate(first_changed_line);
        if self.states.len() < line_count + 1 {
            self.states.resize(line_count + 1, 0);
        } else {
            self.states.truncate(line_count + 1);
        }
        self.valid_states = self.valid_states.min(line_count);
    }

    /// Tokens for line `idx`, recomputing states up to that line lazily.
    pub fn tokens_for(&mut self, lines: &[String], idx: usize) -> &[Token] {
        if idx == self.last_idx {
            return &self.last_tokens;
        }
        if self.states.len() < lines.len() + 1 {
            self.states.resize(lines.len() + 1, 0);
        }
        while self.valid_states <= idx && self.valid_states < lines.len() {
            let k = self.valid_states;
            let state = self.states[k];
            let (tokens, next) = lex_line(self.lang, state, &lines[k]);
            self.states[k + 1] = next;
            self.valid_states = k + 1;
            if k == idx {
                self.last_tokens = tokens;
                self.last_idx = idx;
                return &self.last_tokens;
            }
        }
        if idx < lines.len() {
            // idx was already valid; recompute its tokens without touching later states
            let (tokens, _) = lex_line(self.lang, self.states[idx], &lines[idx]);
            self.last_tokens = tokens;
            self.last_idx = idx;
        } else {
            self.last_tokens.clear();
            self.last_idx = usize::MAX;
        }
        &self.last_tokens
    }
}

// ==========================================================================
// Lexer

struct Lx<'a> {
    b: &'a [u8],
    i: usize,
    out: Vec<Token>,
    /// For C-like lexers: what kind of name the next identifier should be.
    expect: Option<TokenKind>,
}

impl<'a> Lx<'a> {
    fn new(_lang: Language, s: &'a str) -> Self {
        Lx {
            b: s.as_bytes(),
            i: 0,
            out: Vec::new(),
            expect: None,
        }
    }

    fn at(&self, pat: &str) -> bool {
        self.b[self.i..].starts_with(pat.as_bytes())
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn peek_at(&self, off: usize) -> Option<u8> {
        self.b.get(self.i + off).copied()
    }

    fn push(&mut self, start: usize, end: usize, kind: TokenKind) {
        if end > start && kind != TokenKind::Plain {
            self.out.push(Token { start, end, kind });
        }
    }

    fn prev_non_ws(&self, from: usize) -> Option<u8> {
        self.b[..from]
            .iter()
            .rev()
            .find(|c| !c.is_ascii_whitespace())
            .copied()
    }

    fn next_non_ws(&self, from: usize) -> Option<u8> {
        self.b[from..]
            .iter()
            .find(|c| !c.is_ascii_whitespace())
            .copied()
    }

    fn is_ident_start(c: u8) -> bool {
        c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
    }

    fn is_ident_char(c: u8) -> bool {
        c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
    }

    fn eat_ident(&mut self) -> (usize, usize) {
        let start = self.i;
        while self.i < self.b.len() && Self::is_ident_char(self.b[self.i]) {
            self.i += 1;
        }
        (start, self.i)
    }

    fn eat_number(&mut self) {
        let start = self.i;
        // hex / bin / oct
        if self.b[self.i] == b'0'
            && matches!(
                self.peek_at(1),
                Some(b'x' | b'X' | b'b' | b'B' | b'o' | b'O')
            )
        {
            self.i += 2;
            while self.i < self.b.len()
                && (self.b[self.i].is_ascii_hexdigit() || self.b[self.i] == b'_')
            {
                self.i += 1;
            }
        } else {
            while self.i < self.b.len()
                && (self.b[self.i].is_ascii_digit() || self.b[self.i] == b'_')
            {
                self.i += 1;
            }
            if self.peek() == Some(b'.') && self.peek_at(1).is_some_and(|c| c.is_ascii_digit()) {
                self.i += 1;
                while self.i < self.b.len()
                    && (self.b[self.i].is_ascii_digit() || self.b[self.i] == b'_')
                {
                    self.i += 1;
                }
            }
            // exponent
            if matches!(self.peek(), Some(b'e' | b'E'))
                && matches!(self.peek_at(1), Some(c) if c.is_ascii_digit() || c == b'+' || c == b'-')
            {
                self.i += 2;
                while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                    self.i += 1;
                }
            }
        }
        // numeric suffix letters (u32, f64, i64, etc.), but not `1..2`
        while self.i < self.b.len() && self.b[self.i].is_ascii_alphabetic() {
            self.i += 1;
        }
        let end = self.i;
        self.push(start, end, TokenKind::Number);
    }

    /// Scans a quoted string starting at the opening quote. Returns `closed`.
    fn eat_quoted(&mut self, quote: u8) -> bool {
        let start = self.i;
        self.i += 1;
        while self.i < self.b.len() {
            let c = self.b[self.i];
            if c == b'\\' {
                // skip escaped byte/char (UTF-8 continuation bytes are >127, safe to skip one)
                self.i += 1;
                if self.i < self.b.len() {
                    let ch_len = utf8_len(self.b[self.i]);
                    self.i = (self.i + ch_len).min(self.b.len());
                }
                continue;
            }
            if c == quote {
                self.i += 1;
                self.push(start, self.i, TokenKind::String);
                return true;
            }
            if c == b'\n' {
                break;
            }
            self.i += 1;
        }
        let end = self.i;
        self.push(start, end, TokenKind::String);
        false
    }

    fn eat_line_comment(&mut self, start: usize) {
        self.i = self.b.len();
        self.push(start, self.b.len(), TokenKind::Comment);
    }
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >> 5 == 0b110 {
        2
    } else if first >> 4 == 0b1110 {
        3
    } else if first >> 3 == 0b11110 {
        4
    } else {
        1
    }
}

/// Continue a block comment (state = nesting depth) at the start of a line.
/// Returns the new state (0 when the comment closes).
fn scan_block_comment(lx: &mut Lx<'_>, mut depth: u32, nested: bool) -> u32 {
    let start = lx.i;
    while lx.i < lx.b.len() {
        if lx.at("/*") && nested {
            depth = (depth + 1).min(15);
            lx.i += 2;
        } else if lx.at("*/") {
            depth -= 1;
            lx.i += 2;
            if depth == 0 {
                lx.push(start, lx.i, TokenKind::Comment);
                return ST_NORMAL;
            }
        } else {
            lx.i += 1;
        }
    }
    lx.push(start, lx.b.len(), TokenKind::Comment);
    depth.max(1)
}

struct LangSpec {
    line_comments: &'static [&'static str],
    block_comment: bool,
    nested_comments: bool,
    quotes: &'static [u8],
    controls: &'static [&'static str],
    keywords: &'static [&'static str],
    types: &'static [&'static str],
    constants: &'static [&'static str],
    hash_comment: bool,
    macro_hash: bool,      // C preprocessor lines
    variable_idents: bool, // color ordinary identifiers
}

const RUST_CONTROLS: &[&str] = &[
    "if", "else", "match", "for", "while", "loop", "return", "break", "continue", "where", "await",
    "yield",
];
const RUST_KEYWORDS: &[&str] = &[
    "as",
    "async",
    "const",
    "crate",
    "dyn",
    "extern",
    "fn",
    "impl",
    "in",
    "let",
    "mod",
    "move",
    "mut",
    "pub",
    "ref",
    "self",
    "Self",
    "static",
    "struct",
    "super",
    "trait",
    "type",
    "unsafe",
    "use",
    "enum",
    "union",
    "macro_rules",
];
const RUST_TYPES: &[&str] = &[
    "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize", "f32",
    "f64", "bool", "char", "str",
];
const PY_CONTROLS: &[&str] = &[
    "if", "elif", "else", "for", "while", "return", "break", "continue", "pass", "raise", "try",
    "except", "finally", "with", "as", "assert", "yield", "await", "match", "case",
];
const PY_KEYWORDS: &[&str] = &[
    "def", "class", "lambda", "import", "from", "global", "nonlocal", "del", "is", "in", "not",
    "and", "or", "async",
];
const PY_TYPES: &[&str] = &[
    "int", "float", "str", "bool", "list", "dict", "tuple", "set", "bytes", "object", "Any",
    "Optional", "List", "Dict", "Tuple", "Set",
];
const PY_CONSTANTS: &[&str] = &["True", "False", "None", "self", "cls"];
const JS_CONTROLS: &[&str] = &[
    "if", "else", "for", "while", "do", "switch", "case", "break", "continue", "return", "throw",
    "try", "catch", "finally", "await", "yield", "new",
];
const JS_KEYWORDS: &[&str] = &[
    "var",
    "let",
    "const",
    "function",
    "class",
    "extends",
    "import",
    "export",
    "from",
    "default",
    "async",
    "static",
    "get",
    "set",
    "this",
    "super",
    "typeof",
    "instanceof",
    "in",
    "of",
    "delete",
    "void",
];
const JS_TYPES: &[&str] = &[
    "string",
    "number",
    "boolean",
    "any",
    "unknown",
    "never",
    "object",
    "interface",
    "type",
    "enum",
    "implements",
    "namespace",
    "declare",
    "readonly",
    "public",
    "private",
    "protected",
];
const JS_CONSTANTS: &[&str] = &["true", "false", "null", "undefined", "NaN", "Infinity"];
const C_CONTROLS: &[&str] = &[
    "if", "else", "for", "while", "do", "switch", "case", "default", "break", "continue", "return",
    "goto", "try", "catch", "throw", "sizeof",
];
const C_KEYWORDS: &[&str] = &[
    "int",
    "char",
    "void",
    "long",
    "short",
    "float",
    "double",
    "signed",
    "unsigned",
    "const",
    "static",
    "struct",
    "union",
    "enum",
    "typedef",
    "extern",
    "inline",
    "volatile",
    "register",
    "auto",
    "class",
    "public",
    "private",
    "protected",
    "virtual",
    "template",
    "namespace",
    "using",
    "new",
    "delete",
    "this",
    "operator",
    "friend",
    "override",
    "final",
    "constexpr",
    "nullptr",
];
const C_TYPES: &[&str] = &[
    "size_t",
    "ssize_t",
    "int8_t",
    "int16_t",
    "int32_t",
    "int64_t",
    "uint8_t",
    "uint16_t",
    "uint32_t",
    "uint64_t",
    "bool",
    "string",
    "vector",
    "size_type",
];
const C_CONSTANTS: &[&str] = &["true", "false", "NULL", "nullptr", "null"];
const GO_CONTROLS: &[&str] = &[
    "if",
    "else",
    "for",
    "range",
    "switch",
    "case",
    "default",
    "break",
    "continue",
    "return",
    "goto",
    "select",
    "fallthrough",
    "defer",
    "go",
];
const GO_KEYWORDS: &[&str] = &[
    "func",
    "var",
    "const",
    "type",
    "struct",
    "interface",
    "package",
    "import",
    "map",
    "chan",
];
const GO_TYPES: &[&str] = &[
    "string", "int", "int8", "int16", "int32", "int64", "uint", "uint8", "uint16", "uint32",
    "uint64", "uintptr", "float32", "float64", "bool", "byte", "rune", "error", "any",
];
const GO_CONSTANTS: &[&str] = &["true", "false", "nil", "iota"];
const JAVA_CONTROLS: &[&str] = &[
    "if", "else", "for", "while", "do", "switch", "case", "default", "break", "continue", "return",
    "throw", "try", "catch", "finally", "new",
];
const JAVA_KEYWORDS: &[&str] = &[
    "class",
    "interface",
    "enum",
    "extends",
    "implements",
    "package",
    "import",
    "public",
    "private",
    "protected",
    "static",
    "final",
    "abstract",
    "synchronized",
    "volatile",
    "transient",
    "instanceof",
    "this",
    "super",
    "void",
];
const JAVA_TYPES: &[&str] = &[
    "int", "long", "short", "byte", "char", "float", "double", "boolean", "String", "Object",
    "List", "Map", "Set", "Integer", "Long", "Double", "Boolean",
];
const JAVA_CONSTANTS: &[&str] = &["true", "false", "null"];
const SHELL_CONTROLS: &[&str] = &[
    "if", "then", "else", "elif", "fi", "for", "in", "do", "done", "while", "until", "case",
    "esac", "select", "return", "exit", "break", "continue",
];
const SHELL_KEYWORDS: &[&str] = &[
    "function", "export", "local", "readonly", "declare", "typeset", "unset", "set", "source",
    "alias", "eval", "exec", "trap", "shift",
];
const SHELL_CONSTANTS: &[&str] = &["true", "false"];

fn spec(lang: Language) -> LangSpec {
    match lang {
        Language::Rust => LangSpec {
            line_comments: &["//"],
            block_comment: true,
            nested_comments: true,
            quotes: &[b'"'],
            controls: RUST_CONTROLS,
            keywords: RUST_KEYWORDS,
            types: RUST_TYPES,
            constants: &["true", "false"],
            hash_comment: false,
            macro_hash: false,
            variable_idents: false,
        },
        Language::Python => LangSpec {
            line_comments: &[],
            block_comment: false,
            nested_comments: false,
            quotes: &[b'"', b'\''],
            controls: PY_CONTROLS,
            keywords: PY_KEYWORDS,
            types: PY_TYPES,
            constants: PY_CONSTANTS,
            hash_comment: true,
            macro_hash: false,
            variable_idents: true,
        },
        Language::JavaScript | Language::TypeScript => LangSpec {
            line_comments: &["//"],
            block_comment: true,
            nested_comments: false,
            quotes: &[b'"', b'\''],
            controls: JS_CONTROLS,
            keywords: JS_KEYWORDS,
            types: if lang == Language::TypeScript {
                JS_TYPES
            } else {
                &[]
            },
            constants: JS_CONSTANTS,
            hash_comment: false,
            macro_hash: false,
            variable_idents: true,
        },
        Language::C => LangSpec {
            line_comments: &["//"],
            block_comment: true,
            nested_comments: false,
            quotes: &[b'"', b'\''],
            controls: C_CONTROLS,
            keywords: C_KEYWORDS,
            types: C_TYPES,
            constants: C_CONSTANTS,
            hash_comment: false,
            macro_hash: true,
            variable_idents: false,
        },
        Language::Cpp => LangSpec {
            line_comments: &["//"],
            block_comment: true,
            nested_comments: false,
            quotes: &[b'"', b'\''],
            controls: C_CONTROLS,
            keywords: C_KEYWORDS,
            types: C_TYPES,
            constants: C_CONSTANTS,
            hash_comment: false,
            macro_hash: true,
            variable_idents: false,
        },
        Language::Go => LangSpec {
            line_comments: &["//"],
            block_comment: true,
            nested_comments: false,
            quotes: &[b'"', b'\'', b'`'],
            controls: GO_CONTROLS,
            keywords: GO_KEYWORDS,
            types: GO_TYPES,
            constants: GO_CONSTANTS,
            hash_comment: false,
            macro_hash: false,
            variable_idents: false,
        },
        Language::Java => LangSpec {
            line_comments: &["//"],
            block_comment: true,
            nested_comments: false,
            quotes: &[b'"', b'\''],
            controls: JAVA_CONTROLS,
            keywords: JAVA_KEYWORDS,
            types: JAVA_TYPES,
            constants: JAVA_CONSTANTS,
            hash_comment: false,
            macro_hash: false,
            variable_idents: false,
        },
        Language::Shell => LangSpec {
            line_comments: &[],
            block_comment: false,
            nested_comments: false,
            quotes: &[b'"', b'\''],
            controls: SHELL_CONTROLS,
            keywords: SHELL_KEYWORDS,
            types: &[],
            constants: SHELL_CONSTANTS,
            hash_comment: true,
            macro_hash: false,
            variable_idents: true,
        },
        _ => LangSpec {
            line_comments: &["//"],
            block_comment: true,
            nested_comments: false,
            quotes: &[b'"', b'\''],
            controls: &[],
            keywords: &[],
            types: &[],
            constants: &["true", "false", "null"],
            hash_comment: false,
            macro_hash: false,
            variable_idents: true,
        },
    }
}

fn lex_c_like(lang: Language, mut state: u32, line: &str) -> (Vec<Token>, u32) {
    let sp = spec(lang);
    let mut lx = Lx::new(lang, line);

    if state >= ST_BLOCK_COMMENT && state <= 15 {
        state = scan_block_comment(&mut lx, state, sp.nested_comments);
        if state != ST_NORMAL {
            return (lx.out, state);
        }
    }

    while lx.i < lx.b.len() {
        let c = lx.b[lx.i];

        // whitespace
        if c.is_ascii_whitespace() {
            lx.i += 1;
            continue;
        }

        // hash comments (# ...) when the language uses them
        if sp.hash_comment && c == b'#' {
            lx.eat_line_comment(lx.i);
            break;
        }

        // C/C++ preprocessor directives
        if sp.macro_hash && c == b'#' && line[..lx.i].trim().is_empty() {
            let start = lx.i;
            // only on lines that begin with # (allowing whitespace)
            if let Some(first) = lx.peek_at(1) {
                if first.is_ascii_alphabetic() {
                    let mut j = lx.i + 1;
                    while j < lx.b.len() && Lx::is_ident_char(lx.b[j]) {
                        j += 1;
                    }
                    lx.i = j;
                    lx.push(start, lx.i, TokenKind::Macro);
                    continue;
                }
            }
        }

        // line comments
        if sp.line_comments.iter().any(|m| lx.at(m)) {
            lx.eat_line_comment(lx.i);
            break;
        }

        // block comments
        if sp.block_comment && lx.at("/*") {
            let start = lx.i;
            lx.i += 2;
            let mut depth: u32 = 1;
            let mut closed = false;
            while lx.i < lx.b.len() {
                if sp.nested_comments && lx.at("/*") {
                    depth = (depth + 1).min(15);
                    lx.i += 2;
                } else if lx.at("*/") {
                    depth -= 1;
                    lx.i += 2;
                    if depth == 0 {
                        closed = true;
                        break;
                    }
                } else {
                    lx.i += 1;
                }
            }
            lx.push(start, lx.i, TokenKind::Comment);
            if !closed {
                state = depth.max(1);
                break;
            }
            continue;
        }

        // JS template literal opened on this line
        if (lang == Language::JavaScript || lang == Language::TypeScript) && c == b'`' {
            let start = lx.i;
            lx.i += 1;
            let mut closed = false;
            while lx.i < lx.b.len() {
                if lx.b[lx.i] == b'\\' {
                    lx.i = (lx.i + 2).min(lx.b.len());
                    continue;
                }
                if lx.b[lx.i] == b'`' {
                    lx.i += 1;
                    closed = true;
                    break;
                }
                lx.i += 1;
            }
            lx.push(start, lx.i, TokenKind::String);
            if !closed {
                state = ST_JS_TEMPLATE;
                break;
            }
            continue;
        }

        // strings
        if sp.quotes.contains(&c) {
            if c == b'`' {
                // Go raw string: single line assumed
                let start = lx.i;
                lx.i += 1;
                while lx.i < lx.b.len() && lx.b[lx.i] != b'`' {
                    lx.i += 1;
                }
                if lx.i < lx.b.len() {
                    lx.i += 1;
                }
                lx.push(start, lx.i, TokenKind::String);
                continue;
            }
            if c == b'\''
                && lang != Language::Python
                && lang != Language::JavaScript
                && lang != Language::TypeScript
            {
                // Rust char literal or lifetime; C/C++/Go/Java char literal
                if lang == Language::Rust {
                    // lifetime: 'a, 'static ...
                    let next = lx.peek_at(1);
                    if next.is_some_and(Lx::is_ident_start) {
                        let after = lx.peek_at(2);
                        let looks_like_char = after == Some(b'\'');
                        if !looks_like_char {
                            let start = lx.i;
                            lx.i += 1;
                            while lx.i < lx.b.len() && Lx::is_ident_char(lx.b[lx.i]) {
                                lx.i += 1;
                            }
                            lx.push(start, lx.i, TokenKind::Keyword);
                            continue;
                        }
                    }
                }
            }
            lx.eat_quoted(c);
            continue;
        }

        // numbers
        if c.is_ascii_digit()
            && !(sp.variable_idents && lx.i > 0 && Lx::is_ident_char(lx.b[lx.i - 1]))
        {
            lx.eat_number();
            continue;
        }

        // identifiers / keywords
        if Lx::is_ident_start(c) {
            let (start, end) = lx.eat_ident();
            let word = &line[start..end];
            let prev = lx.prev_non_ws(start);
            let after_ws = lx.next_non_ws(end);

            // Python string prefixes: f"..", r'..', b".."
            if lang == Language::Python
                && word.len() == 1
                && matches!(
                    word.as_bytes()[0],
                    b'f' | b'r' | b'b' | b'u' | b'F' | b'R' | b'B' | b'U'
                )
            {
                if let Some(q @ (b'"' | b'\'')) = lx.peek() {
                    let triple = lx.b.get(lx.i + 1) == Some(&q) && lx.b.get(lx.i + 2) == Some(&q);
                    if triple {
                        // handled by triple-string path below (prefix stays separate)
                    } else {
                        let s0 = start;
                        lx.eat_quoted(q);
                        lx.out.last_mut().map(|t| t.start = s0);
                        continue;
                    }
                    let _ = q;
                }
            }

            if let Some(kind) = lx.expect.take() {
                lx.push(start, end, kind);
                continue;
            }

            if sp.constants.contains(&word) {
                lx.push(start, end, TokenKind::Constant);
                continue;
            }
            if sp.controls.contains(&word) {
                lx.push(start, end, TokenKind::Control);
                // remember the name that follows for function/type-defining keywords
                match word {
                    "fn" | "def" | "function" | "func" => lx.expect = Some(TokenKind::Function),
                    "struct" | "enum" | "trait" | "type" | "class" | "interface" | "impl"
                    | "union" => lx.expect = Some(TokenKind::Type),
                    "macro_rules" => lx.expect = Some(TokenKind::Macro),
                    _ => {}
                }
                continue;
            }
            if sp.keywords.contains(&word) {
                lx.push(start, end, TokenKind::Keyword);
                match word {
                    "fn" | "def" | "function" | "func" => lx.expect = Some(TokenKind::Function),
                    "struct" | "enum" | "trait" | "type" | "class" | "interface" | "impl"
                    | "union" => lx.expect = Some(TokenKind::Type),
                    _ => {}
                }
                continue;
            }
            if sp.types.contains(&word) {
                lx.push(start, end, TokenKind::Type);
                continue;
            }

            // Rust macro call: name!
            if lang == Language::Rust && lx.peek() == Some(b'!') {
                lx.push(start, end, TokenKind::Macro);
                continue;
            }
            // function call: name(
            if after_ws == Some(b'(') && prev != Some(b'.') {
                lx.push(start, end, TokenKind::Function);
                continue;
            }
            if prev == Some(b'.') {
                lx.push(start, end, TokenKind::Property);
                continue;
            }
            let first = word.chars().next().unwrap_or('a');
            let all_caps = word.len() > 1
                && word
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
            if all_caps {
                lx.push(start, end, TokenKind::Constant);
                continue;
            }
            if first.is_ascii_uppercase() {
                lx.push(start, end, TokenKind::Type);
                continue;
            }
            if sp.variable_idents {
                lx.push(start, end, TokenKind::Variable);
            }
            continue;
        }

        // Python decorators
        if lang == Language::Python && c == b'@' {
            let start = lx.i;
            lx.i += 1;
            while lx.i < lx.b.len() && (Lx::is_ident_char(lx.b[lx.i]) || lx.b[lx.i] == b'.') {
                lx.i += 1;
            }
            lx.push(start, lx.i, TokenKind::Function);
            continue;
        }

        // Shell variables
        if lang == Language::Shell && c == b'$' {
            let start = lx.i;
            lx.i += 1;
            if lx.peek() == Some(b'{') {
                while lx.i < lx.b.len() && lx.b[lx.i] != b'}' {
                    lx.i += 1;
                }
                if lx.i < lx.b.len() {
                    lx.i += 1;
                }
            } else {
                while lx.i < lx.b.len()
                    && (Lx::is_ident_char(lx.b[lx.i]) || lx.b[lx.i].is_ascii_digit())
                {
                    lx.i += 1;
                }
            }
            lx.push(start, lx.i, TokenKind::Variable);
            continue;
        }

        // operators and punctuation
        if b"{}[]();,.:".contains(&c) {
            let start = lx.i;
            lx.i += 1;
            lx.push(start, lx.i, TokenKind::Punctuation);
            continue;
        }
        if b"+-*/%=<>!&|^~?@#".contains(&c) {
            let start = lx.i;
            while lx.i < lx.b.len() && b"+-*/%=<>!&|^~?@#".contains(&lx.b[lx.i]) {
                lx.i += 1;
            }
            lx.push(start, lx.i, TokenKind::Operator);
            continue;
        }

        // unknown character: skip one UTF-8 char
        lx.i += utf8_len(c);
    }

    (lx.out, state)
}

// ---- JSON ----------------------------------------------------------------

fn lex_json(state: u32, line: &str) -> (Vec<Token>, u32) {
    let mut lx = Lx::new(Language::Json, line);
    // JSONC: allow // and /* */ comments
    if state >= ST_BLOCK_COMMENT && state <= 15 {
        let st = scan_block_comment(&mut lx, state, false);
        if st != ST_NORMAL {
            return (lx.out, st);
        }
    }
    while lx.i < lx.b.len() {
        let c = lx.b[lx.i];
        if c.is_ascii_whitespace() {
            lx.i += 1;
            continue;
        }
        if lx.at("//") {
            lx.eat_line_comment(lx.i);
            break;
        }
        if lx.at("/*") {
            let start = lx.i;
            lx.i += 2;
            let mut closed = false;
            while lx.i < lx.b.len() {
                if lx.at("*/") {
                    lx.i += 2;
                    closed = true;
                    break;
                }
                lx.i += 1;
            }
            lx.push(start, lx.i, TokenKind::Comment);
            if !closed {
                return (lx.out, 1);
            }
            continue;
        }
        if c == b'"' {
            let start = lx.i;
            lx.eat_quoted(b'"');
            let end = lx.i;
            let kind = if lx.next_non_ws(end) == Some(b':') {
                TokenKind::Property
            } else {
                TokenKind::String
            };
            lx.out.pop();
            lx.push(start, end, kind);
            continue;
        }
        if c == b'-' || c.is_ascii_digit() {
            let start = lx.i;
            if c == b'-' {
                lx.i += 1;
            }
            lx.eat_number();
            lx.push(start, lx.i, TokenKind::Number);
            continue;
        }
        if Lx::is_ident_start(c) {
            let (start, end) = lx.eat_ident();
            let word = &line[start..end];
            if matches!(word, "true" | "false" | "null") {
                lx.push(start, end, TokenKind::Constant);
            }
            continue;
        }
        let start = lx.i;
        lx.i += 1;
        lx.push(start, lx.i, TokenKind::Punctuation);
    }
    (lx.out, state)
}

// ---- TOML ----------------------------------------------------------------

fn lex_toml(_state: u32, line: &str) -> (Vec<Token>, u32) {
    let mut lx = Lx::new(Language::Toml, line);
    // section header [a.b]
    let trimmed = line.trim_start();
    let leading = line.len() - trimmed.len();
    if trimmed.starts_with('[') {
        let end = line.rfind(']').map(|i| i + 1).unwrap_or(line.len());
        lx.push(leading, end, TokenKind::Type);
        // trailing comment after header
        if let Some(hash) = line[end..].find('#') {
            lx.push(end + hash, line.len(), TokenKind::Comment);
        }
        return (lx.out, 0);
    }
    while lx.i < lx.b.len() {
        let c = lx.b[lx.i];
        if c.is_ascii_whitespace() {
            lx.i += 1;
            continue;
        }
        if c == b'#' {
            lx.eat_line_comment(lx.i);
            break;
        }
        // key before '='
        if Lx::is_ident_start(c) || c == b'"' || c == b'\'' {
            let start = lx.i;
            let quoted = c == b'"' || c == b'\'';
            if quoted {
                lx.eat_quoted(c);
                lx.out.pop();
            } else {
                while lx.i < lx.b.len()
                    && (Lx::is_ident_char(lx.b[lx.i]) || lx.b[lx.i] == b'-' || lx.b[lx.i] == b'.')
                {
                    lx.i += 1;
                }
            }
            let end = lx.i;
            if lx.next_non_ws(end) == Some(b'=') {
                lx.push(start, end, TokenKind::Property);
            } else if quoted {
                lx.push(start, end, TokenKind::String);
            } else {
                let word = &line[start..end];
                if matches!(word, "true" | "false") {
                    lx.push(start, end, TokenKind::Constant);
                } else if word.chars().next().is_some_and(|ch| ch.is_ascii_digit()) {
                    lx.push(start, end, TokenKind::Number);
                } else {
                    lx.push(start, end, TokenKind::Variable);
                }
            }
            continue;
        }
        if c == b'"' || c == b'\'' {
            lx.eat_quoted(c);
            continue;
        }
        if c.is_ascii_digit() {
            let start = lx.i;
            while lx.i < lx.b.len()
                && (lx.b[lx.i].is_ascii_alphanumeric()
                    || matches!(lx.b[lx.i], b'-' | b':' | b'.' | b'+' | b'_'))
            {
                lx.i += 1;
            }
            lx.push(start, lx.i, TokenKind::Number);
            continue;
        }
        let start = lx.i;
        lx.i += 1;
        lx.push(start, lx.i, TokenKind::Punctuation);
    }
    (lx.out, 0)
}

// ---- YAML ----------------------------------------------------------------

fn lex_yaml(_state: u32, line: &str) -> (Vec<Token>, u32) {
    let mut lx = Lx::new(Language::Yaml, line);
    let mut first_content = true;
    while lx.i < lx.b.len() {
        let c = lx.b[lx.i];
        if c.is_ascii_whitespace() {
            lx.i += 1;
            continue;
        }
        if c == b'#' && (lx.i == 0 || lx.b[lx.i - 1].is_ascii_whitespace()) {
            lx.eat_line_comment(lx.i);
            break;
        }
        if first_content && c == b'-' && lx.peek_at(1).is_some_and(|n| n == b' ' || n == b'-') {
            let start = lx.i;
            lx.i += 1;
            lx.push(start, lx.i, TokenKind::Operator);
            first_content = false;
            continue;
        }
        first_content = false;
        if c == b'"' || c == b'\'' {
            lx.eat_quoted(c);
            continue;
        }
        if Lx::is_ident_start(c) || c == b'.' || c == b'/' {
            let start = lx.i;
            while lx.i < lx.b.len()
                && !lx.b[lx.i].is_ascii_whitespace()
                && !matches!(lx.b[lx.i], b':' | b',' | b']' | b'}' | b'[' | b'{')
            {
                lx.i += 1;
            }
            let word = &line[start..lx.i];
            if lx.peek() == Some(b':') {
                lx.push(start, lx.i, TokenKind::Property);
            } else if matches!(word, "true" | "false" | "null" | "yes" | "no") {
                lx.push(start, lx.i, TokenKind::Constant);
            } else if word.parse::<f64>().is_ok() {
                lx.push(start, lx.i, TokenKind::Number);
            } else {
                lx.push(start, lx.i, TokenKind::String);
            }
            continue;
        }
        if c.is_ascii_digit() {
            let start = lx.i;
            while lx.i < lx.b.len() && !lx.b[lx.i].is_ascii_whitespace() && lx.b[lx.i] != b'#' {
                lx.i += 1;
            }
            lx.push(start, lx.i, TokenKind::Number);
            continue;
        }
        let start = lx.i;
        lx.i += 1;
        lx.push(start, lx.i, TokenKind::Punctuation);
    }
    (lx.out, 0)
}

// ---- Markdown ------------------------------------------------------------

fn lex_markdown(state: u32, line: &str) -> (Vec<Token>, u32) {
    let trimmed = line.trim_start();
    let is_fence = trimmed.starts_with("```") || trimmed.starts_with("~~~");
    if state == ST_MD_FENCE {
        if is_fence {
            return (
                vec![Token {
                    start: 0,
                    end: line.len(),
                    kind: TokenKind::Keyword,
                }],
                ST_NORMAL,
            );
        }
        return (
            vec![Token {
                start: 0,
                end: line.len(),
                kind: TokenKind::String,
            }],
            ST_MD_FENCE,
        );
    }
    if is_fence {
        return (
            vec![Token {
                start: 0,
                end: line.len(),
                kind: TokenKind::Keyword,
            }],
            ST_MD_FENCE,
        );
    }
    if trimmed.is_empty() {
        return (Vec::new(), ST_NORMAL);
    }
    let mut lx = Lx::new(Language::Markdown, line);
    let leading = line.len() - trimmed.len();

    // heading
    if trimmed.starts_with('#') {
        let hashes = trimmed.chars().take_while(|c| *c == '#').count();
        if trimmed.chars().nth(hashes).is_some_and(|c| c == ' ') || hashes == trimmed.len() {
            lx.push(leading, line.len(), TokenKind::Heading);
            return (lx.out, ST_NORMAL);
        }
    }
    // blockquote
    if trimmed.starts_with('>') {
        lx.push(leading, leading + 1, TokenKind::Operator);
        lx.i = leading + 1;
    }
    // list marker
    let rest = &line[lx.i..];
    let rtrim = rest.trim_start();
    let marker_len =
        if rtrim.starts_with("- ") || rtrim.starts_with("* ") || rtrim.starts_with("+ ") {
            Some(1)
        } else {
            let digits = rtrim.chars().take_while(|c| c.is_ascii_digit()).count();
            if digits > 0 && rtrim.chars().nth(digits) == Some('.') {
                Some(digits + 1)
            } else {
                None
            }
        };
    if let Some(m) = marker_len {
        let ms = line.len() - rtrim.len();
        lx.push(ms, ms + m, TokenKind::Keyword);
        lx.i = ms + m;
    }

    while lx.i < lx.b.len() {
        let c = lx.b[lx.i];
        if c == b' ' || c == b'\t' {
            lx.i += 1;
            continue;
        }
        // inline code
        if c == b'`' {
            let start = lx.i;
            lx.i += 1;
            while lx.i < lx.b.len() && lx.b[lx.i] != b'`' {
                lx.i += 1;
            }
            if lx.i < lx.b.len() {
                lx.i += 1;
            }
            lx.push(start, lx.i, TokenKind::String);
            continue;
        }
        // links and images [text](url)
        if c == b'[' || (c == b'!' && lx.peek_at(1) == Some(b'[')) {
            let start = lx.i;
            let mut j = lx.i + if c == b'!' { 2 } else { 1 };
            let mut close = None;
            while j < lx.b.len() {
                if lx.b[j] == b']' {
                    close = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(cb) = close {
                if lx.b.get(cb + 1) == Some(&b'(') {
                    let mut k = cb + 2;
                    while k < lx.b.len() && lx.b[k] != b')' {
                        k += 1;
                    }
                    if k < lx.b.len() {
                        lx.i = k + 1;
                        lx.push(start, lx.i, TokenKind::Link);
                        continue;
                    }
                }
            }
        }
        // bold **..** / __..__ and italic *..* / _.._
        if c == b'*' || c == b'_' {
            let double = lx.peek_at(1) == Some(c);
            let marker: &[u8] = if double { &[c, c] } else { &[c] };
            let start = lx.i;
            let mut j = lx.i + marker.len();
            let mut found = None;
            while j + marker.len() <= lx.b.len() {
                if &lx.b[j..j + marker.len()] == marker {
                    found = Some(j + marker.len());
                    break;
                }
                if lx.b[j] == b' ' && double {
                    // allow spaces in bold
                }
                j += 1;
            }
            if let Some(end) = found {
                lx.i = end;
                // emit markers and inner as Emphasis (the markers are part of the token; fine)
                lx.push(start, lx.i, TokenKind::Emphasis);
                continue;
            }
        }
        // bare url
        if lx.at("http://") || lx.at("https://") {
            let start = lx.i;
            while lx.i < lx.b.len() && !lx.b[lx.i].is_ascii_whitespace() && lx.b[lx.i] != b')' {
                lx.i += 1;
            }
            lx.push(start, lx.i, TokenKind::Link);
            continue;
        }
        lx.i += utf8_len(c);
    }
    (lx.out, state)
}

// ---- HTML ----------------------------------------------------------------

fn lex_html(mut state: u32, line: &str) -> (Vec<Token>, u32) {
    let mut lx = Lx::new(Language::Html, line);
    let mut tag_depth = 0usize;

    if state == ST_HTML_COMMENT {
        if let Some(pos) = line.find("-->") {
            lx.push(0, pos + 3, TokenKind::Comment);
            lx.i = pos + 3;
            state = ST_NORMAL;
        } else {
            return (
                vec![Token {
                    start: 0,
                    end: line.len(),
                    kind: TokenKind::Comment,
                }],
                ST_HTML_COMMENT,
            );
        }
    }

    while lx.i < lx.b.len() {
        let c = lx.b[lx.i];
        if lx.at("<!--") {
            if let Some(rel) = line[lx.i..].find("-->") {
                let end = lx.i + rel + 3;
                lx.push(lx.i, end, TokenKind::Comment);
                lx.i = end;
            } else {
                lx.push(lx.i, line.len(), TokenKind::Comment);
                return (lx.out, ST_HTML_COMMENT);
            }
            continue;
        }
        if c == b'<' {
            // closing tag or declaration
            let start = lx.i;
            let closing = lx.peek_at(1) == Some(b'/');
            lx.i += if closing { 2 } else { 1 };
            if lx.peek() == Some(b'!') {
                lx.i += 1;
            }
            let name_start = lx.i;
            while lx.i < lx.b.len()
                && (Lx::is_ident_char(lx.b[lx.i]) || lx.b[lx.i] == b'-' || lx.b[lx.i] == b':')
            {
                lx.i += 1;
            }
            lx.push(start, lx.i, TokenKind::Tag);
            let _ = name_start;
            // attributes until '>'
            while lx.i < lx.b.len() {
                let ch = lx.b[lx.i];
                if ch == b'>' {
                    lx.i += 1;
                    lx.push(lx.i - 1, lx.i, TokenKind::Tag);
                    break;
                }
                if ch == b'/' {
                    lx.i += 1;
                    lx.push(lx.i - 1, lx.i, TokenKind::Tag);
                    continue;
                }
                if ch.is_ascii_whitespace() {
                    lx.i += 1;
                    continue;
                }
                if ch == b'"' || ch == b'\'' {
                    lx.eat_quoted(ch);
                    continue;
                }
                if ch == b'=' {
                    let s = lx.i;
                    lx.i += 1;
                    lx.push(s, lx.i, TokenKind::Operator);
                    continue;
                }
                if Lx::is_ident_start(ch) {
                    let s = lx.i;
                    while lx.i < lx.b.len()
                        && (Lx::is_ident_char(lx.b[lx.i])
                            || lx.b[lx.i] == b'-'
                            || lx.b[lx.i] == b':')
                    {
                        lx.i += 1;
                    }
                    lx.push(s, lx.i, TokenKind::Attribute);
                    continue;
                }
                lx.i += 1;
            }
            tag_depth += 1;
            continue;
        }
        // text run
        let start = lx.i;
        while lx.i < lx.b.len() && lx.b[lx.i] != b'<' {
            lx.i += 1;
        }
        if tag_depth > 0 {
            lx.push(start, lx.i, TokenKind::Plain);
        }
        let _ = tag_depth;
    }
    (lx.out, state)
}

// ---- CSS -----------------------------------------------------------------

fn lex_css(state: u32, line: &str) -> (Vec<Token>, u32) {
    let mut lx = Lx::new(Language::Css, line);
    let mut state = state;
    if state >= ST_BLOCK_COMMENT && state <= 15 {
        state = scan_block_comment(&mut lx, state, false);
        if state != ST_NORMAL {
            return (lx.out, state);
        }
    }
    let mut in_block = false;
    while lx.i < lx.b.len() {
        let c = lx.b[lx.i];
        if c.is_ascii_whitespace() {
            lx.i += 1;
            continue;
        }
        if lx.at("/*") {
            let start = lx.i;
            lx.i += 2;
            let mut closed = false;
            while lx.i < lx.b.len() {
                if lx.at("*/") {
                    lx.i += 2;
                    closed = true;
                    break;
                }
                lx.i += 1;
            }
            lx.push(start, lx.i, TokenKind::Comment);
            if !closed {
                return (lx.out, 1);
            }
            continue;
        }
        if c == b'"' || c == b'\'' {
            lx.eat_quoted(c);
            continue;
        }
        if c == b'{' {
            in_block = true;
            let s = lx.i;
            lx.i += 1;
            lx.push(s, lx.i, TokenKind::Punctuation);
            continue;
        }
        if c == b'}' {
            in_block = false;
            let s = lx.i;
            lx.i += 1;
            lx.push(s, lx.i, TokenKind::Punctuation);
            continue;
        }
        if c == b':' && !in_block {
            // selector pseudo class: keep as selector
            let s = lx.i;
            lx.i += 1;
            while lx.i < lx.b.len() && (Lx::is_ident_char(lx.b[lx.i]) || lx.b[lx.i] == b'-') {
                lx.i += 1;
            }
            lx.push(s, lx.i, TokenKind::Tag);
            continue;
        }
        if c == b'@' {
            let s = lx.i;
            lx.i += 1;
            while lx.i < lx.b.len() && (Lx::is_ident_char(lx.b[lx.i]) || lx.b[lx.i] == b'-') {
                lx.i += 1;
            }
            lx.push(s, lx.i, TokenKind::Keyword);
            continue;
        }
        if c == b'#' || c == b'.' {
            // hex color in block, class selector outside
            let s = lx.i;
            if in_block && c == b'#' {
                lx.i += 1;
                while lx.i < lx.b.len() && lx.b[lx.i].is_ascii_hexdigit() {
                    lx.i += 1;
                }
                lx.push(s, lx.i, TokenKind::Number);
                continue;
            }
            // selector class/id
            lx.i += 1;
            while lx.i < lx.b.len()
                && (Lx::is_ident_char(lx.b[lx.i]) || lx.b[lx.i] == b'-' || lx.b[lx.i] == b'_')
            {
                lx.i += 1;
            }
            lx.push(s, lx.i, TokenKind::Tag);
            continue;
        }
        if c.is_ascii_digit() || (c == b'-' && lx.peek_at(1).is_some_and(|d| d.is_ascii_digit())) {
            let s = lx.i;
            if c == b'-' {
                lx.i += 1;
            }
            while lx.i < lx.b.len()
                && (lx.b[lx.i].is_ascii_digit()
                    || lx.b[lx.i] == b'.'
                    || lx.b[lx.i].is_ascii_alphabetic()
                    || lx.b[lx.i] == b'%')
            {
                lx.i += 1;
            }
            lx.push(s, lx.i, TokenKind::Number);
            continue;
        }
        if c == b'!' {
            let s = lx.i;
            while lx.i < lx.b.len() && Lx::is_ident_char(lx.b[lx.i]) {
                lx.i += 1;
            }
            lx.push(s, lx.i, TokenKind::Keyword);
            continue;
        }
        if Lx::is_ident_start(c) || c == b'-' {
            let s = lx.i;
            while lx.i < lx.b.len() && (Lx::is_ident_char(lx.b[lx.i]) || lx.b[lx.i] == b'-') {
                lx.i += 1;
            }
            let end = lx.i;
            let word = &line[s..end];
            if in_block {
                if lx.next_non_ws(end) == Some(b':') {
                    lx.push(s, end, TokenKind::Property);
                } else if matches!(
                    word,
                    "auto"
                        | "none"
                        | "inherit"
                        | "solid"
                        | "flex"
                        | "absolute"
                        | "relative"
                        | "hidden"
                        | "center"
                        | "bold"
                        | "normal"
                        | "important"
                ) {
                    lx.push(s, end, TokenKind::Keyword);
                } else {
                    lx.push(s, end, TokenKind::Variable);
                }
            } else {
                lx.push(s, end, TokenKind::Tag);
            }
            continue;
        }
        let s = lx.i;
        lx.i += 1;
        lx.push(s, lx.i, TokenKind::Punctuation);
    }
    (lx.out, state)
}

// ---- entry ---------------------------------------------------------------

pub fn lex_line(lang: Language, state: u32, line: &str) -> (Vec<Token>, u32) {
    match lang {
        Language::Plain => (Vec::new(), 0),
        Language::Json => lex_json(state, line),
        Language::Toml => lex_toml(state, line),
        Language::Yaml => lex_yaml(state, line),
        Language::Markdown => lex_markdown(state, line),
        Language::Html => lex_html(state, line),
        Language::Css => lex_css(state, line),
        Language::Python => lex_python(state, line),
        _ => lex_c_like(lang, state, line),
    }
}

fn lex_python(state: u32, line: &str) -> (Vec<Token>, u32) {
    let mut lx = Lx::new(Language::Python, line);
    let mut state = state;
    let triple_quote: u8 = match state {
        ST_PY_SINGLE => b'\'',
        ST_PY_DOUBLE => b'"',
        _ => 0,
    };
    if triple_quote != 0 {
        let pattern: [u8; 3] = [triple_quote, triple_quote, triple_quote];
        let start = 0;
        if let Some(pos) = line.find(std::str::from_utf8(&pattern).unwrap_or("'''")) {
            let end = pos + 3;
            lx.push(start, end, TokenKind::String);
            lx.i = end;
            return (lx.out, ST_NORMAL);
        }
        lx.push(0, line.len(), TokenKind::String);
        return (lx.out, state);
    }
    let _ = &mut state;
    while lx.i < lx.b.len() {
        let c = lx.b[lx.i];
        if c.is_ascii_whitespace() {
            lx.i += 1;
            continue;
        }
        if c == b'#' {
            lx.eat_line_comment(lx.i);
            break;
        }
        // triple-quoted strings
        if (c == b'"' || c == b'\'') && lx.peek_at(1) == Some(c) && lx.peek_at(2) == Some(c) {
            let start = lx.i;
            let pat = if c == b'"' { "\"\"\"" } else { "'''" };
            lx.i += 3;
            if let Some(rel) = line[lx.i..].find(pat) {
                lx.i += rel + 3;
                lx.push(start, lx.i, TokenKind::String);
            } else {
                lx.push(start, line.len(), TokenKind::String);
                return (
                    lx.out,
                    if c == b'"' {
                        ST_PY_DOUBLE
                    } else {
                        ST_PY_SINGLE
                    },
                );
            }
            continue;
        }
        if c == b'"' || c == b'\'' {
            // string prefixes were handled below for simple cases; check preceding prefix
            lx.eat_quoted(c);
            continue;
        }
        if c.is_ascii_digit() {
            lx.eat_number();
            continue;
        }
        if Lx::is_ident_start(c) {
            let (start, end) = lx.eat_ident();
            let word = &line[start..end];
            // prefix on a string: f"...", r'...', b"..."
            if word.len() == 1
                && matches!(word, "f" | "r" | "b" | "u" | "R" | "B" | "F" | "U")
                && matches!(lx.peek(), Some(b'"' | b'\''))
            {
                let hashes = lx.peek_at(1) == lx.peek() && lx.peek_at(2) == lx.peek();
                if !hashes {
                    let q = lx.peek().unwrap();
                    lx.eat_quoted(q);
                    if let Some(t) = lx.out.last_mut() {
                        t.start = start;
                    }
                    continue;
                }
            }
            if let Some(kind) = lx.expect.take() {
                lx.push(start, end, kind);
                continue;
            }
            if PY_CONSTANTS.contains(&word) {
                lx.push(start, end, TokenKind::Constant);
                continue;
            }
            if PY_CONTROLS.contains(&word) {
                lx.push(start, end, TokenKind::Control);
                continue;
            }
            if PY_KEYWORDS.contains(&word) {
                lx.push(start, end, TokenKind::Keyword);
                match word {
                    "def" => lx.expect = Some(TokenKind::Function),
                    "class" => lx.expect = Some(TokenKind::Type),
                    _ => {}
                }
                continue;
            }
            if PY_TYPES.contains(&word) {
                lx.push(start, end, TokenKind::Type);
                continue;
            }
            if lx.peek() == Some(b'(') && lx.prev_non_ws(start) != Some(b'.') {
                lx.push(start, end, TokenKind::Function);
                continue;
            }
            if lx.prev_non_ws(start) == Some(b'.') {
                lx.push(start, end, TokenKind::Property);
                continue;
            }
            let first = word.chars().next().unwrap_or('a');
            if first.is_ascii_uppercase() {
                lx.push(start, end, TokenKind::Type);
            } else {
                lx.push(start, end, TokenKind::Variable);
            }
            continue;
        }
        if c == b'@' {
            let start = lx.i;
            lx.i += 1;
            while lx.i < lx.b.len() && (Lx::is_ident_char(lx.b[lx.i]) || lx.b[lx.i] == b'.') {
                lx.i += 1;
            }
            lx.push(start, lx.i, TokenKind::Function);
            continue;
        }
        if b"{}[]();,.:".contains(&c) {
            let start = lx.i;
            lx.i += 1;
            lx.push(start, lx.i, TokenKind::Punctuation);
            continue;
        }
        if b"+-*/%=<>!&|^~".contains(&c) {
            let start = lx.i;
            while lx.i < lx.b.len() && b"+-*/%=<>!&|^~".contains(&lx.b[lx.i]) {
                lx.i += 1;
            }
            lx.push(start, lx.i, TokenKind::Operator);
            continue;
        }
        lx.i += utf8_len(c);
    }
    let _ = state;
    (lx.out, ST_NORMAL)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(lang: Language, line: &str) -> Vec<TokenKind> {
        let (toks, _) = lex_line(lang, 0, line);
        toks.into_iter().map(|t| t.kind).collect()
    }

    #[test]
    fn rust_lexes_keywords_strings_and_functions() {
        let (toks, _) = lex_line(Language::Rust, 0, "pub fn main() { let x = \"hi\"; }");
        let text: Vec<&str> = toks
            .iter()
            .map(|t| &"pub fn main() { let x = \"hi\"; }"[t.start..t.end])
            .collect();
        assert!(toks.iter().any(|t| t.kind == TokenKind::Keyword));
        assert!(toks.iter().any(|t| t.kind == TokenKind::Function));
        assert!(toks.iter().any(|t| t.kind == TokenKind::String));
        assert!(text.contains(&"main"));
        assert!(text.contains(&"\"hi\""));
    }

    #[test]
    fn rust_block_comment_carries_state_across_lines() {
        let (_, s) = lex_line(Language::Rust, 0, "/* start");
        assert_eq!(s, 1);
        let (toks, s2) = lex_line(Language::Rust, s, "still");
        assert_eq!(s2, 1);
        assert_eq!(toks[0].kind, TokenKind::Comment);
        let (_, s3) = lex_line(Language::Rust, s2, "end */ let x = 1;");
        assert_eq!(s3, 0);
    }

    #[test]
    fn json_keys_are_properties() {
        assert_eq!(
            kinds(Language::Json, "\"name\": \"x\","),
            vec![
                TokenKind::Property,
                TokenKind::Punctuation,
                TokenKind::String,
                TokenKind::Punctuation
            ]
        );
    }

    #[test]
    fn python_triple_string_spans_lines() {
        let (_, s) = lex_line(Language::Python, 0, "s = \"\"\"hello");
        assert_eq!(s, ST_PY_DOUBLE);
        let (toks, s2) = lex_line(Language::Python, s, "world\"\"\" + x");
        assert_eq!(s2, ST_NORMAL);
        assert_eq!(toks[0].kind, TokenKind::String);
    }

    #[test]
    fn markdown_heading() {
        assert_eq!(
            kinds(Language::Markdown, "## Title"),
            vec![TokenKind::Heading]
        );
    }

    #[test]
    fn highlighter_is_incremental_and_invalidates() {
        let lines: Vec<String> = vec![
            "let a = 1;".into(),
            "/* c".into(),
            "still */ let b = 2;".into(),
        ];
        let mut h = SyntaxHighlighter::new(Language::Rust);
        h.reset(lines.len());
        let t2 = h.tokens_for(&lines, 2).to_vec();
        assert!(!t2.is_empty());
        assert_eq!(h.states[2], 1);
        h.invalidate(1);
        assert_eq!(h.valid_states, 1);
        let _ = h.tokens_for(&lines, 0);
        assert_eq!(h.valid_states, 1);
    }
}
