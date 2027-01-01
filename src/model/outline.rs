//! Lightweight document outline extraction.
//!
//! VS Code fills the Explorer Outline from language providers. bucode has no
//! bundled language servers, so this module supplies a bounded, line-oriented
//! fallback for the supported built-in languages. It is intentionally a
//! bucode-specific data model: no protocol or parser crate is involved, and
//! the scan is linear in the document with an early symbol cap.

use super::syntax::Language;

/// Upper bound on symbols returned for a single document.
pub const MAX_OUTLINE_SYMBOLS: usize = 2000;
/// Ignore absurdly long lines when scanning for declarations.
const MAX_OUTLINE_LINE_CHARS: usize = 4096;
/// Bound the number of lines scanned per document so outline refresh stays
/// predictable for very large files.
pub const MAX_OUTLINE_SCAN_LINES: usize = 20_000;
const MAX_DETAIL_CHARS: usize = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutlineKind {
    Module,
    Namespace,
    Package,
    Class,
    Method,
    Property,
    Field,
    Constructor,
    Enum,
    Interface,
    Function,
    Variable,
    Constant,
    Struct,
    Trait,
    Type,
    Heading,
    Key,
    Other,
}

impl OutlineKind {
    pub fn label(self) -> &'static str {
        match self {
            OutlineKind::Module => "module",
            OutlineKind::Namespace => "namespace",
            OutlineKind::Package => "package",
            OutlineKind::Class => "class",
            OutlineKind::Method => "method",
            OutlineKind::Property => "property",
            OutlineKind::Field => "field",
            OutlineKind::Constructor => "constructor",
            OutlineKind::Enum => "enum",
            OutlineKind::Interface => "interface",
            OutlineKind::Function => "function",
            OutlineKind::Variable => "variable",
            OutlineKind::Constant => "constant",
            OutlineKind::Struct => "struct",
            OutlineKind::Trait => "trait",
            OutlineKind::Type => "type",
            OutlineKind::Heading => "heading",
            OutlineKind::Key => "key",
            OutlineKind::Other => "symbol",
        }
    }

    pub fn glyph(self) -> &'static str {
        match self {
            OutlineKind::Module | OutlineKind::Namespace | OutlineKind::Package => "{}",
            OutlineKind::Class | OutlineKind::Struct | OutlineKind::Interface => "◆",
            OutlineKind::Trait => "◇",
            OutlineKind::Enum => "◈",
            OutlineKind::Function | OutlineKind::Method | OutlineKind::Constructor => "ƒ",
            OutlineKind::Variable | OutlineKind::Field | OutlineKind::Property => "▪",
            OutlineKind::Constant => "▪",
            OutlineKind::Type => "τ",
            OutlineKind::Heading => "#",
            OutlineKind::Key => "•",
            OutlineKind::Other => "•",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutlineSymbol {
    pub name: String,
    pub detail: String,
    pub kind: OutlineKind,
    pub line: usize,
    /// Character column of the symbol name (not bytes).
    pub column: usize,
    pub depth: usize,
}

/// Extract outline symbols for `text` using a language-specific line scanner.
pub fn outline_symbols(language: Language, text: &str) -> Vec<OutlineSymbol> {
    outline_symbols_from_lines(language, text.lines())
}

/// Extract outline symbols from an iterator of lines (without trailing
/// newlines). Used by the workbench to scan the active rope line-by-line
/// without materializing the whole document text.
pub fn outline_symbols_from_lines<I, S>(language: Language, lines: I) -> Vec<OutlineSymbol>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = Vec::new();
    let mut brace_depth: i32 = 0;
    let mut block_comment = false;
    let mut indent_stack = vec![0usize];
    let brace_language = matches!(
        language,
        Language::Rust
            | Language::JavaScript
            | Language::TypeScript
            | Language::C
            | Language::Cpp
            | Language::Go
            | Language::Java
            | Language::CSharp
            | Language::Swift
            | Language::Php
    );
    for (line_idx, raw_line) in lines.into_iter().enumerate() {
        if out.len() >= MAX_OUTLINE_SYMBOLS || line_idx >= MAX_OUTLINE_SCAN_LINES {
            break;
        }
        let line = truncate_line(raw_line.as_ref());
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            if brace_language && !block_comment {
                // Blank lines do not affect depth.
            }
            continue;
        }
        let indent = leading_indent_chars(&line);
        let current_brace_depth = brace_depth.max(0) as usize;
        let current_indent_depth = pending_indent_depth(&indent_stack, indent);
        let parsed = match language {
            Language::Markdown => parse_markdown(&line, trimmed),
            Language::Python => parse_python(trimmed, current_indent_depth),
            Language::Ruby => parse_ruby(trimmed, current_indent_depth),
            Language::Shell => parse_shell(trimmed, current_indent_depth),
            Language::Lua => parse_lua(trimmed, current_indent_depth),
            Language::Rust => parse_rust(trimmed, current_brace_depth),
            Language::JavaScript | Language::TypeScript => {
                parse_js_ts(trimmed, current_brace_depth)
            }
            Language::Go => parse_go(trimmed, current_brace_depth),
            Language::C | Language::Cpp => parse_c_cpp(trimmed, current_brace_depth),
            Language::Java | Language::CSharp => parse_java_csharp(trimmed, current_brace_depth),
            Language::Php => parse_php(trimmed, current_brace_depth),
            Language::Swift => parse_swift(trimmed, current_brace_depth),
            Language::Json => parse_json(trimmed, indent / 2),
            Language::Toml => parse_toml(trimmed, current_indent_depth),
            Language::Yaml => parse_yaml(trimmed, indent / 2),
            _ => None,
        };
        if let Some((name, detail, kind, name_offset_in_trimmed)) = parsed {
            if !name.is_empty() {
                let absolute_byte = line.len() - trimmed.len() + name_offset_in_trimmed;
                let column = line[..absolute_byte.min(line.len())].chars().count();
                let depth = match language {
                    Language::Markdown => detail
                        .strip_prefix("H")
                        .and_then(|rest| rest.chars().next())
                        .and_then(|c| c.to_digit(10))
                        .map(|level| level.saturating_sub(1) as usize)
                        .unwrap_or(0),
                    Language::Python | Language::Ruby | Language::Shell | Language::Lua => {
                        // Update the indentation stack only for symbol lines so
                        // comments and continuation lines do not create depth.
                        while indent_stack.len() > 1
                            && indent < *indent_stack.last().unwrap_or(&0)
                        {
                            indent_stack.pop();
                        }
                        if indent > *indent_stack.last().unwrap_or(&0) {
                            indent_stack.push(indent);
                        }
                        indent_stack.len() - 1
                    }
                    _ => {
                        let base = if matches!(
                            language,
                            Language::Rust
                                | Language::JavaScript
                                | Language::TypeScript
                                | Language::C
                                | Language::Cpp
                                | Language::Go
                                | Language::Java
                                | Language::CSharp
                                | Language::Php
                                | Language::Swift
                        ) {
                            current_brace_depth
                        } else {
                            current_indent_depth
                        };
                        base.min(64)
                    }
                };
                let detail = if language == Language::Markdown {
                    detail
                } else {
                    bound_detail(&detail)
                };
                out.push(OutlineSymbol {
                    name: bound_name(&name),
                    detail,
                    kind,
                    line: line_idx,
                    column,
                    depth: depth.min(64),
                });
            }
        }
        if brace_language {
            brace_depth = (brace_depth + brace_delta(&line, &mut block_comment)).max(0);
        }
    }
    out
}

fn truncate_line(line: &str) -> String {
    let line = line.trim_end_matches('\r');
    if line.chars().count() <= MAX_OUTLINE_LINE_CHARS {
        line.to_string()
    } else {
        line.chars().take(MAX_OUTLINE_LINE_CHARS).collect()
    }
}

fn leading_indent_chars(line: &str) -> usize {
    let mut indent = 0usize;
    for c in line.chars() {
        match c {
            ' ' => indent += 1,
            '\t' => indent += 4,
            _ => break,
        }
    }
    indent
}

/// Effective nesting depth for an indentation-based symbol line before its
/// level is committed to `stack`.
fn pending_indent_depth(stack: &[usize], indent: usize) -> usize {
    if indent == 0 {
        return 0;
    }
    let mut ancestors = 0usize;
    for &level in stack.iter().skip(1) {
        if level < indent {
            ancestors += 1;
        } else {
            break;
        }
    }
    ancestors + 1
}

fn bound_name(name: &str) -> String {
    name.chars().take(256).collect()
}

fn bound_detail(detail: &str) -> String {
    let detail = detail.trim();
    if detail.chars().count() <= MAX_DETAIL_CHARS {
        detail.to_string()
    } else {
        let mut out: String = detail.chars().take(MAX_DETAIL_CHARS).collect();
        out.push('…');
        out
    }
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$')
}

/// Return `(identifier, byte_length)` at the start of `text`.
fn leading_ident(text: &str) -> (&str, usize) {
    let text = text.trim_start();
    let end = text
        .char_indices()
        .find(|&(_, c)| !is_ident_char(c))
        .map(|(i, _)| i)
        .unwrap_or(text.len());
    (&text[..end], end)
}

/// Parse `name` immediately after a keyword, returning name and byte offset
/// within `line` plus the remainder after the name.
fn after_keyword<'a>(
    line: &'a str,
    keyword: &str,
) -> Option<(&'a str, usize, &'a str)> {
    if !line.starts_with(keyword) {
        return None;
    }
    let rest_start = keyword.len();
    let rest = &line[rest_start..];
    let leading = rest.len() - rest.trim_start().len();
    let rest = &rest[leading..];
    let (name, len) = leading_ident(rest);
    if name.is_empty() {
        return None;
    }
    let offset = rest_start + leading;
    Some((name, offset, &rest[len..]))
}

fn detail_from_rest(rest: &str) -> String {
    let rest = rest.trim();
    // Stop at body/comment markers but keep parameter lists and return types.
    let rest = rest
        .split(['{', ';'])
        .next()
        .unwrap_or(rest)
        .trim_end_matches(':')
        .trim();
    rest.to_string()
}

fn parse_markdown(line: &str, trimmed: &str) -> Option<(String, String, OutlineKind, usize)> {
    let hashes = trimmed.chars().take_while(|&c| c == '#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    let name = rest.trim().trim_end_matches('#').trim();
    if name.is_empty() {
        return None;
    }
    let offset = line.len() - trimmed.len() + hashes;
    Some((
        name.to_string(),
        format!("H{hashes}"),
        OutlineKind::Heading,
        offset,
    ))
}

fn parse_python(trimmed: &str, depth: usize) -> Option<(String, String, OutlineKind, usize)> {
    if let Some((name, offset, rest)) = after_keyword(trimmed, "class ") {
        return Some((
            name.to_string(),
            detail_from_rest(rest),
            OutlineKind::Class,
            offset,
        ));
    }
    for prefix in ["async def ", "def "] {
        if let Some((name, offset, rest)) = after_keyword(trimmed, prefix) {
            let kind = if depth > 0 {
                OutlineKind::Method
            } else {
                OutlineKind::Function
            };
            return Some((name.to_string(), detail_from_rest(rest), kind, offset));
        }
    }
    None
}

fn parse_ruby(trimmed: &str, depth: usize) -> Option<(String, String, OutlineKind, usize)> {
    if let Some((name, offset, rest)) = after_keyword(trimmed, "class ") {
        return Some((
            name.trim_end_matches([':', '<']).to_string(),
            detail_from_rest(rest),
            OutlineKind::Class,
            offset,
        ));
    }
    if let Some((name, offset, rest)) = after_keyword(trimmed, "module ") {
        return Some((
            name.to_string(),
            detail_from_rest(rest),
            OutlineKind::Module,
            offset,
        ));
    }
    if let Some((name, offset, rest)) = after_keyword(trimmed, "def ") {
        let kind = if depth > 0 {
            OutlineKind::Method
        } else {
            OutlineKind::Function
        };
        // Ruby method names may end with `?`, `!`, or `=`.
        let suffix = rest
            .chars()
            .next()
            .filter(|c| matches!(c, '?' | '!' | '='))
            .map(|c| c.to_string())
            .unwrap_or_default();
        let rest_after = rest[suffix.len()..].to_string();
        return Some((
            format!("{name}{suffix}"),
            detail_from_rest(&rest_after),
            kind,
            offset,
        ));
    }
    None
}

fn parse_shell(trimmed: &str, _depth: usize) -> Option<(String, String, OutlineKind, usize)> {
    if let Some((name, offset, rest)) = after_keyword(trimmed, "function ") {
        let name = name.trim_end_matches("()");
        return Some((
            name.to_string(),
            detail_from_rest(rest),
            OutlineKind::Function,
            offset,
        ));
    }
    // `name() {` or `name () {`
    let bytes = trimmed.as_bytes();
    let mut end = 0;
    for (i, c) in trimmed.char_indices() {
        if is_ident_char(c) {
            end = i + c.len_utf8();
        } else {
            break;
        }
    }
    if end > 0 && trimmed[end..].trim_start().starts_with("()") {
        let name = &trimmed[..end];
        if !matches!(name, "if" | "for" | "while" | "case" | "function") {
            return Some((
                name.to_string(),
                String::new(),
                OutlineKind::Function,
                0,
            ));
        }
    }
    let _ = bytes;
    None
}

fn parse_lua(trimmed: &str, depth: usize) -> Option<(String, String, OutlineKind, usize)> {
    for prefix in ["local function ", "function "] {
        if !trimmed.starts_with(prefix) {
            continue;
        }
        let rest_start = prefix.len();
        let rest = &trimmed[rest_start..];
        let end = rest
            .char_indices()
            .find(|&(_, c)| !(is_ident_char(c) || c == '.' || c == ':'))
            .map(|(i, _)| i)
            .unwrap_or(rest.len());
        if end == 0 {
            continue;
        }
        let kind = if depth > 0 {
            OutlineKind::Method
        } else {
            OutlineKind::Function
        };
        return Some((
            rest[..end].to_string(),
            detail_from_rest(&rest[end..]),
            kind,
            rest_start,
        ));
    }
    None
}

fn strip_rust_visibility(mut line: &str) -> &str {
    loop {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("pub") {
            let rest = rest.trim_start();
            if let Some(inner) = rest.strip_prefix('(') {
                if let Some(end) = inner.find(')') {
                    line = &inner[end + 1..];
                    continue;
                }
            }
            line = rest;
            continue;
        }
        for prefix in ["async ", "unsafe ", "const ", "extern \"C\" ", "extern "] {
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                if matches!(prefix, "const " | "async " | "unsafe ")
                    && rest.trim_start().starts_with("fn ")
                {
                    line = rest;
                    break;
                }
                if prefix.starts_with("extern") {
                    line = rest;
                    break;
                }
            }
        }
        return line.trim_start();
    }
}

fn parse_rust(trimmed: &str, depth: usize) -> Option<(String, String, OutlineKind, usize)> {
    if trimmed.starts_with("#[") || trimmed.starts_with("//") || trimmed.starts_with("/*") {
        return None;
    }
    let line = strip_rust_visibility(trimmed);
    if let Some((name, offset, rest)) = after_keyword(line, "fn ") {
        let kind = if depth > 0 {
            OutlineKind::Method
        } else {
            OutlineKind::Function
        };
        return Some((
            name.to_string(),
            detail_from_rest(rest),
            kind,
            offset + (trimmed.len() - line.len()),
        ));
    }
    for (keyword, kind) in [
        ("struct ", OutlineKind::Struct),
        ("enum ", OutlineKind::Enum),
        ("trait ", OutlineKind::Trait),
        ("type ", OutlineKind::Type),
        ("mod ", OutlineKind::Module),
        ("const ", OutlineKind::Constant),
        ("static ", OutlineKind::Constant),
        ("macro_rules! ", OutlineKind::Function),
        ("union ", OutlineKind::Struct),
    ] {
        if let Some((name, offset, rest)) = after_keyword(line, keyword) {
            return Some((
                name.to_string(),
                detail_from_rest(rest),
                kind,
                offset + (trimmed.len() - line.len()),
            ));
        }
    }
    if line.starts_with("impl") {
        let rest = line[4..].trim();
        let rest = rest
            .split(['{', ';'])
            .next()
            .unwrap_or(rest)
            .split(" where ")
            .next()
            .unwrap_or(rest)
            .trim();
        // Prefer the implemented type after `for` for trait impls.
        let target = rest.rsplit(" for ").next().unwrap_or(rest).trim();
        let target = skip_leading_generics(target);
        let target = target
            .split('<')
            .next()
            .unwrap_or(target)
            .split_whitespace()
            .next()
            .unwrap_or(target)
            .trim_matches('&')
            .trim();
        if !target.is_empty() {
            let offset = line.find(target).unwrap_or(0) + (trimmed.len() - line.len());
            return Some((
                target.to_string(),
                rest.to_string(),
                OutlineKind::Class,
                offset,
            ));
        }
    }
    None
}

/// Skip a leading balanced `<...>` generic parameter list.
fn skip_leading_generics(mut text: &str) -> &str {
    text = text.trim_start();
    if !text.starts_with('<') {
        return text;
    }
    let mut depth = 0usize;
    for (i, c) in text.char_indices() {
        match c {
            '<' => depth += 1,
            '>' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return text[i + 1..].trim_start();
                }
            }
            _ => {}
        }
    }
    text
}

fn strip_js_modifiers(mut line: &str) -> &str {
    loop {
        let trimmed = line.trim_start();
        let mut changed = false;
        for prefix in [
            "export ",
            "default ",
            "declare ",
            "abstract ",
            "public ",
            "private ",
            "protected ",
            "static ",
            "async ",
            "readonly ",
            "override ",
            "const ",
        ] {
            // `const` is meaningful for variable declarations, handled by caller.
            if prefix == "const " {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                line = rest;
                changed = true;
                break;
            }
        }
        if !changed {
            return trimmed;
        }
    }
}

fn parse_js_ts(trimmed: &str, depth: usize) -> Option<(String, String, OutlineKind, usize)> {
    if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
        return None;
    }
    let line = strip_js_modifiers(trimmed);
    let shift = trimmed.len() - line.len();
    if let Some((name, offset, rest)) = after_keyword(line, "function ")
        .or_else(|| after_keyword(line, "function* "))
    {
        return Some((
            name.to_string(),
            detail_from_rest(rest),
            OutlineKind::Function,
            offset + shift,
        ));
    }
    for (keyword, kind) in [
        ("class ", OutlineKind::Class),
        ("interface ", OutlineKind::Interface),
        ("enum ", OutlineKind::Enum),
        ("namespace ", OutlineKind::Namespace),
        ("module ", OutlineKind::Namespace),
    ] {
        if let Some((name, offset, rest)) = after_keyword(line, keyword) {
            return Some((
                name.to_string(),
                detail_from_rest(rest),
                kind,
                offset + shift,
            ));
        }
    }
    if let Some((name, offset, rest)) = after_keyword(line, "type ") {
        if rest.contains('=') {
            return Some((
                name.to_string(),
                detail_from_rest(rest),
                OutlineKind::Type,
                offset + shift,
            ));
        }
    }
    for (keyword, kind) in [
        ("const ", OutlineKind::Variable),
        ("let ", OutlineKind::Variable),
        ("var ", OutlineKind::Variable),
    ] {
        if let Some((name, offset, rest)) = after_keyword(line, keyword) {
            let kind = if rest.contains("=>") || rest.contains("function") {
                OutlineKind::Function
            } else {
                kind
            };
            return Some((
                name.to_string(),
                detail_from_rest(rest),
                kind,
                offset + shift,
            ));
        }
    }
    // Class/object methods: `name(args) {` at non-zero depth.
    if depth > 0 && line.contains('(') && line.trim_end().ends_with('{') {
        let (name, _) = leading_ident(line);
        let after = line[name.len()..].trim_start();
        if !name.is_empty()
            && after.starts_with('(')
            && !matches!(
                name,
                "if" | "for" | "while" | "switch" | "catch" | "with" | "function" | "return"
                    | "else" | "do" | "try" | "new"
            )
        {
            let kind = if name == "constructor" {
                OutlineKind::Constructor
            } else {
                OutlineKind::Method
            };
            return Some((
                name.to_string(),
                detail_from_rest(after),
                kind,
                shift,
            ));
        }
    }
    None
}

fn parse_go(trimmed: &str, depth: usize) -> Option<(String, String, OutlineKind, usize)> {
    if trimmed.starts_with("//") || trimmed.starts_with("/*") {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("func ") {
        let rest_trimmed = rest.trim_start();
        let (name, offset_in_rest, detail) = if rest_trimmed.starts_with('(') {
            // Method with receiver: `func (r *T) Name(...)`.
            let close = rest_trimmed.find(')')?;
            let after = rest_trimmed[close + 1..].trim_start();
            let leading = rest_trimmed[close + 1..].len() - after.len();
            let (name, len) = leading_ident(after);
            if name.is_empty() {
                return None;
            }
            (
                name,
                close + 1 + leading,
                detail_from_rest(&after[len..]),
            )
        } else {
            let (name, len) = leading_ident(rest_trimmed);
            if name.is_empty() {
                return None;
            }
            let leading = rest.len() - rest_trimmed.len();
            (
                name,
                leading,
                detail_from_rest(&rest_trimmed[len..]),
            )
        };
        let kind = if rest_trimmed.starts_with('(') {
            OutlineKind::Method
        } else if depth > 0 {
            OutlineKind::Function
        } else {
            OutlineKind::Function
        };
        let keyword_shift = trimmed.len() - rest.len();
        return Some((name.to_string(), detail, kind, keyword_shift + offset_in_rest));
    }
    for (keyword, default_kind) in [
        ("type ", OutlineKind::Type),
        ("var ", OutlineKind::Variable),
        ("const ", OutlineKind::Constant),
    ] {
        if let Some((name, offset, rest)) = after_keyword(trimmed, keyword) {
            let kind = if keyword == "type " {
                if rest.trim_start().starts_with("struct") {
                    OutlineKind::Struct
                } else if rest.trim_start().starts_with("interface") {
                    OutlineKind::Interface
                } else {
                    default_kind
                }
            } else {
                default_kind
            };
            return Some((
                name.to_string(),
                detail_from_rest(rest),
                kind,
                offset,
            ));
        }
    }
    None
}

fn is_control_keyword(name: &str) -> bool {
    matches!(
        name,
        "if" | "for" | "while" | "switch" | "catch" | "return" | "sizeof" | "else" | "do"
            | "try" | "defined" | "static_assert" | "alignas" | "decltype" | "new" | "delete"
            | "throw" | "case" | "default" | "typeof" | "requires" | "when" | "match"
    )
}

fn strip_c_modifiers(mut line: &str) -> &str {
    loop {
        let trimmed = line.trim_start();
        let mut changed = false;
        for prefix in [
            "template<",
            "template <",
            "inline ",
            "static ",
            "virtual ",
            "explicit ",
            "constexpr ",
            "consteval ",
            "friend ",
            "extern ",
            "public ",
            "private ",
            "protected ",
            "internal ",
            "abstract ",
            "final ",
            "sealed ",
            "partial ",
            "readonly ",
            "override ",
            "synchronized ",
            "native ",
            "unsafe ",
            "export ",
            "default ",
            "declare ",
            "async ",
        ] {
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                line = rest;
                changed = true;
                break;
            }
        }
        if !changed {
            return trimmed;
        }
    }
}

fn parse_function_line(
    line: &str,
    depth: usize,
    shift: usize,
) -> Option<(String, String, OutlineKind, usize)> {
    // Only recognize definitions that open a body on the same line. This
    // avoids treating calls (`foo(bar);`) as declarations.
    if !line.contains('{') || !line.contains('(') {
        return None;
    }
    let open = line.find('(')?;
    let close = line[open..].find(')')? + open;
    let before = line[..open].trim_end();
    let (name, offset_in_before) = before
        .char_indices()
        .rev()
        .take_while(|&(_, c)| is_ident_char(c))
        .last()
        .map(|(i, _)| (&before[i..], i))?;
    if name.is_empty() || is_control_keyword(name) {
        return None;
    }
    // Require a return type/modifier before the name unless it is a
    // constructor (Java/C# class name method) or destructor.
    if offset_in_before == 0 && depth == 0 && !name.starts_with('~') {
        // Go-style or top-level bare call; still require a type token for C-like
        // languages unless the name is a class constructor handled by callers.
        if !before.is_empty() {
            return None;
        }
    }
    let detail = line[open..=close].trim();
    Some((
        name.to_string(),
        detail.to_string(),
        if depth > 0 {
            OutlineKind::Method
        } else {
            OutlineKind::Function
        },
        offset_in_before + shift,
    ))
}

fn parse_c_cpp(trimmed: &str, depth: usize) -> Option<(String, String, OutlineKind, usize)> {
    if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("#define ") {
        let (name, len) = leading_ident(rest);
        if !name.is_empty() {
            return Some((
                name.to_string(),
                detail_from_rest(&rest[len..]),
                OutlineKind::Constant,
                trimmed.len() - rest.len(),
            ));
        }
    }
    let line = strip_c_modifiers(trimmed);
    let shift = trimmed.len() - line.len();
    for (keyword, kind) in [
        ("namespace ", OutlineKind::Namespace),
        ("class ", OutlineKind::Class),
        ("struct ", OutlineKind::Struct),
        ("enum ", OutlineKind::Enum),
        ("union ", OutlineKind::Struct),
        ("typedef ", OutlineKind::Type),
    ] {
        if let Some((name, offset, rest)) = after_keyword(line, keyword) {
            return Some((
                name.to_string(),
                detail_from_rest(rest),
                kind,
                offset + shift,
            ));
        }
    }
    if let Some(sym) = parse_function_line(line, depth, shift) {
        return Some(sym);
    }
    None
}

fn parse_java_csharp(
    trimmed: &str,
    depth: usize,
) -> Option<(String, String, OutlineKind, usize)> {
    if trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
        || trimmed.starts_with('@')
    {
        return None;
    }
    let line = strip_c_modifiers(trimmed);
    let shift = trimmed.len() - line.len();
    for (keyword, kind) in [
        ("namespace ", OutlineKind::Namespace),
        ("package ", OutlineKind::Package),
        ("class ", OutlineKind::Class),
        ("interface ", OutlineKind::Interface),
        ("enum ", OutlineKind::Enum),
        ("record ", OutlineKind::Struct),
        ("struct ", OutlineKind::Struct),
    ] {
        if let Some((name, offset, rest)) = after_keyword(line, keyword) {
            return Some((
                name.to_string(),
                detail_from_rest(rest),
                kind,
                offset + shift,
            ));
        }
    }
    if let Some(sym) = parse_function_line(line, depth, shift) {
        return Some(sym);
    }
    None
}

fn parse_php(trimmed: &str, depth: usize) -> Option<(String, String, OutlineKind, usize)> {
    if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('#') {
        return None;
    }
    let line = strip_c_modifiers(trimmed);
    let shift = trimmed.len() - line.len();
    for (keyword, kind) in [
        ("namespace ", OutlineKind::Namespace),
        ("class ", OutlineKind::Class),
        ("interface ", OutlineKind::Interface),
        ("trait ", OutlineKind::Trait),
        ("function ", OutlineKind::Function),
        ("const ", OutlineKind::Constant),
    ] {
        if let Some((name, offset, rest)) = after_keyword(line, keyword) {
            let kind = if keyword == "function " && depth > 0 {
                OutlineKind::Method
            } else {
                kind
            };
            return Some((
                name.to_string(),
                detail_from_rest(rest),
                kind,
                offset + shift,
            ));
        }
    }
    None
}

fn parse_swift(trimmed: &str, depth: usize) -> Option<(String, String, OutlineKind, usize)> {
    if trimmed.starts_with("//") || trimmed.starts_with("/*") {
        return None;
    }
    let line = strip_c_modifiers(trimmed);
    let shift = trimmed.len() - line.len();
    for (keyword, kind) in [
        ("func ", OutlineKind::Function),
        ("class ", OutlineKind::Class),
        ("struct ", OutlineKind::Struct),
        ("enum ", OutlineKind::Enum),
        ("protocol ", OutlineKind::Interface),
        ("extension ", OutlineKind::Class),
        ("typealias ", OutlineKind::Type),
        ("let ", OutlineKind::Constant),
        ("var ", OutlineKind::Variable),
    ] {
        if let Some((name, offset, rest)) = after_keyword(line, keyword) {
            let kind = if keyword == "func " && depth > 0 {
                OutlineKind::Method
            } else {
                kind
            };
            return Some((
                name.to_string(),
                detail_from_rest(rest),
                kind,
                offset + shift,
            ));
        }
    }
    None
}

fn parse_json(trimmed: &str, depth: usize) -> Option<(String, String, OutlineKind, usize)> {
    let rest = trimmed.strip_prefix('"')?;
    let end = rest.find('"')?;
    let after = rest[end + 1..].trim_start();
    if !after.starts_with(':') {
        return None;
    }
    let name = &rest[..end];
    if name.is_empty() {
        return None;
    }
    Some((
        name.to_string(),
        String::new(),
        OutlineKind::Key,
        1 + depth.min(64) * 0,
    ))
}

fn parse_toml(trimmed: &str, _depth: usize) -> Option<(String, String, OutlineKind, usize)> {
    if trimmed.starts_with('#') {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let end = rest.find(']')?;
        let name = rest[..end].trim().trim_matches('[').trim_matches(']');
        if !name.is_empty() {
            return Some((
                name.to_string(),
                String::new(),
                OutlineKind::Namespace,
                1,
            ));
        }
        return None;
    }
    let eq = trimmed.find('=')?;
    let name = trimmed[..eq].trim();
    if name.is_empty() || !name.chars().all(is_ident_char) {
        return None;
    }
    Some((name.to_string(), String::new(), OutlineKind::Key, 0))
}

fn parse_yaml(trimmed: &str, _depth: usize) -> Option<(String, String, OutlineKind, usize)> {
    if trimmed.starts_with('#') || trimmed.starts_with('-') {
        return None;
    }
    let colon = trimmed.find(':')?;
    let name = trimmed[..colon].trim();
    if name.is_empty() || !name.chars().all(is_ident_char) {
        return None;
    }
    Some((name.to_string(), String::new(), OutlineKind::Key, 0))
}

/// Track `{` / `}` balance across lines while skipping strings and comments.
fn brace_delta(line: &str, block_comment: &mut bool) -> i32 {
    let chars: Vec<char> = line.chars().collect();
    let mut delta = 0i32;
    let mut i = 0usize;
    let mut quote: Option<char> = None;
    while i < chars.len() {
        let c = chars[i];
        if *block_comment {
            if c == '*' && chars.get(i + 1) == Some(&'/') {
                *block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(q) = quote {
            if c == '\\' {
                i += 2;
                continue;
            }
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match c {
            '/' if chars.get(i + 1) == Some(&'/') => break,
            '/' if chars.get(i + 1) == Some(&'*') => {
                *block_comment = true;
                i += 2;
            }
            '"' | '`' => {
                quote = Some(c);
                i += 1;
            }
            '\'' => {
                // Treat a single quote as a lifetime marker in Rust-like code
                // when followed by an identifier, otherwise as a char literal.
                let next = chars.get(i + 1).copied();
                if next.is_some_and(|n| n.is_alphabetic() || n == '_') {
                    i += 1;
                } else {
                    quote = Some(c);
                    i += 1;
                }
            }
            '{' => {
                delta += 1;
                i += 1;
            }
            '}' => {
                delta -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    delta
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_python_classes_and_methods_with_depth() {
        let text = "class Widget:\n    def render(self):\n        pass\n\n    async def load(self, path):\n        pass\n\ndef top():\n    pass\n";
        let symbols = outline_symbols(Language::Python, text);
        let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["Widget", "render", "load", "top"]);
        assert_eq!(symbols[0].kind, OutlineKind::Class);
        assert_eq!(symbols[0].depth, 0);
        assert_eq!(symbols[1].kind, OutlineKind::Method);
        assert_eq!(symbols[1].depth, 1);
        assert_eq!(symbols[1].line, 1);
        assert_eq!(symbols[3].kind, OutlineKind::Function);
        assert_eq!(symbols[3].depth, 0);
    }

    #[test]
    fn extracts_rust_markdown_and_js_symbols() {
        let rust = "pub struct Alpha<T> {\n    value: T,\n}\nimpl<T> Alpha<T> {\n    pub async fn run(&self) {}\n}\npub fn top() {}\n";
        let symbols = outline_symbols(Language::Rust, rust);
        let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["Alpha", "Alpha", "run", "top"]);
        assert_eq!(symbols[0].kind, OutlineKind::Struct);
        assert_eq!(symbols[2].kind, OutlineKind::Method);
        assert_eq!(symbols[2].depth, 1);
        assert_eq!(symbols[3].kind, OutlineKind::Function);

        let md = "# Title\n\ntext\n\n## Section\n### Nested\n";
        let headings = outline_symbols(Language::Markdown, md);
        assert_eq!(headings.len(), 3);
        assert_eq!(headings[0].depth, 0);
        assert_eq!(headings[1].depth, 1);
        assert_eq!(headings[2].depth, 2);
        assert_eq!(headings[1].detail, "H2");

        let js = "export class View {\n  render(ctx) {\n  }\n}\nconst helper = (x) => x + 1;\nfunction top() {}\n";
        let symbols = outline_symbols(Language::TypeScript, js);
        let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["View", "render", "helper", "top"]);
        assert_eq!(symbols[2].kind, OutlineKind::Function);
    }

    #[test]
    fn extracts_json_toml_yaml_keys_and_bounds_output() {
        let json = "{\n  \"alpha\": 1,\n  \"nested\": {\n    \"beta\": true\n  }\n}\n";
        let symbols = outline_symbols(Language::Json, json);
        assert_eq!(symbols.len(), 3);
        assert_eq!(symbols[0].name, "alpha");
        assert_eq!(symbols[0].kind, OutlineKind::Key);

        let toml = "[package]\nname = \"bucode\"\n[profile.release]\nlto = true\n";
        let symbols = outline_symbols(Language::Toml, toml);
        assert_eq!(symbols[0].name, "package");
        assert_eq!(symbols[0].kind, OutlineKind::Namespace);
        assert_eq!(symbols[1].name, "name");
        assert_eq!(symbols[2].name, "profile.release");

        let yaml = "name: test\nsteps:\n  - run: echo\n";
        let symbols = outline_symbols(Language::Yaml, yaml);
        assert_eq!(symbols.len(), 2);
        assert_eq!(symbols[0].name, "name");
        assert_eq!(symbols[1].name, "steps");

        let mut huge = String::new();
        for i in 0..(MAX_OUTLINE_SYMBOLS + 50) {
            huge.push_str(&format!("def f{i}():\n    pass\n"));
        }
        assert_eq!(
            outline_symbols(Language::Python, &huge).len(),
            MAX_OUTLINE_SYMBOLS
        );
    }
}
