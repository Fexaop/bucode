//! Extension webview panel surface.
//!
//! bucode does not embed a browser engine, so webview panels render a useful
//! HTML subset natively (headings, paragraphs, lists, code, buttons, inputs)
//! and translate button clicks into `webview.onDidReceiveMessage` events.
//! `webview.postMessage` replies are recorded on the panel and shown in a
//! small status strip; extension HTML updates re-render the surface.

use std::cell::RefCell;
use std::io::{self, Write};
use std::rc::Rc;

use blenderui::prelude::*;
use serde_json::{Value, json};

use super::Workbench;

#[derive(Clone, Debug)]
enum HtmlNode {
    Text(String),
    Element(HtmlElement),
}

#[derive(Clone, Debug)]
struct HtmlElement {
    tag: String,
    attrs: Vec<(String, String)>,
    children: Vec<HtmlNode>,
    /// Effective `data-vscode-context` map for elements that declare a valid
    /// attribute, already merged with ancestor contexts (inner wins).
    context_menu: Option<Rc<serde_json::Map<String, Value>>>,
}

impl HtmlElement {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

fn resolve_webview_entity(entity: &str) -> Option<&'static str> {
    if entity == "nbsp" {
        Some(" ")
    } else {
        quick_xml::escape::resolve_xml_entity(entity)
    }
}

fn decode_entities(text: &str) -> std::borrow::Cow<'_, str> {
    match quick_xml::escape::unescape_with(text, resolve_webview_entity) {
        Ok(decoded) => decoded,
        Err(_) => std::borrow::Cow::Owned(decode_entities_fallback(text)),
    }
}

fn decode_entity_body(body: &str) -> Option<std::borrow::Cow<'static, str>> {
    if let Some(rest) = body.strip_prefix('#') {
        let code = if let Some(hex) = rest.strip_prefix('x').or_else(|| rest.strip_prefix('X')) {
            if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            u32::from_str_radix(hex, 16).ok()?
        } else {
            if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            rest.parse::<u32>().ok()?
        };
        if matches!(code, 0 | 0xfffe | 0xffff) {
            return None;
        }
        let ch = char::from_u32(code)?;
        Some(std::borrow::Cow::Owned(ch.to_string()))
    } else {
        resolve_webview_entity(body).map(std::borrow::Cow::Borrowed)
    }
}

fn decode_entities_fallback(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(rel) = memchr::memchr(b'&', &bytes[i..]) else {
            break;
        };
        let start = i + rel;
        let mut end = start + 1;
        while end < bytes.len() {
            let b = bytes[end];
            if b == b';' || b == b'&' || b == b'<' || b.is_ascii_whitespace() {
                break;
            }
            end += 1;
        }
        if end < bytes.len() && bytes[end] == b';' && end > start + 1 {
            let body = &text[start + 1..end];
            if let Some(decoded) = decode_entity_body(body) {
                out.push_str(&text[copied..start]);
                out.push_str(&decoded);
                copied = end + 1;
                i = copied;
                continue;
            }
        }
        i = start + 1;
    }
    out.push_str(&text[copied..]);
    out
}

fn push_text(stack: &mut [HtmlElement], root: &mut HtmlElement, text: &str) {
    if text.is_empty() {
        return;
    }
    let parent = stack.last_mut().unwrap_or(root);
    if let Some(HtmlNode::Text(prev)) = parent.children.last_mut() {
        prev.push_str(text);
    } else {
        parent.children.push(HtmlNode::Text(text.to_string()));
    }
}

const MAX_WEBVIEW_DEPTH: usize = 64;
const MAX_WEBVIEW_NODES: usize = 10_000;
/// Bounds for `data-vscode-context` JSON attributes. Context is cold UI data
/// parsed once with the cached HTML tree, never per frame.
const MAX_WEBVIEW_CONTEXT_BYTES: usize = 16 * 1024;
const MAX_WEBVIEW_CONTEXT_KEYS: usize = 64;
/// Upper bound on HTML accepted from an extension and parsed/rendered.
pub(super) const MAX_WEBVIEW_HTML_BYTES: usize = 1024 * 1024;
const HTML_TRUNCATION_NOTICE: &str = "<p><em>Webview HTML truncated.</em></p>";

fn parse_webview_context_attr(raw: &str) -> Option<serde_json::Map<String, Value>> {
    if raw.len() > MAX_WEBVIEW_CONTEXT_BYTES {
        return None;
    }
    let Value::Object(map) = serde_json::from_str::<Value>(raw).ok()? else {
        return None;
    };
    if map.len() > MAX_WEBVIEW_CONTEXT_KEYS {
        return None;
    }
    Some(map)
}

/// Truncate extension-provided HTML on a UTF-8 boundary before storing it.
pub(super) fn bound_webview_html(html: String) -> String {
    if html.len() <= MAX_WEBVIEW_HTML_BYTES {
        return html;
    }
    let mut out = html;
    let mut end = MAX_WEBVIEW_HTML_BYTES.saturating_sub(HTML_TRUNCATION_NOTICE.len());
    while end > 0 && !out.is_char_boundary(end) {
        end -= 1;
    }
    out.truncate(end);
    out.push_str(HTML_TRUNCATION_NOTICE);
    out
}

fn bound_html_for_parse(html: &str) -> std::borrow::Cow<'_, str> {
    if html.len() <= MAX_WEBVIEW_HTML_BYTES {
        return std::borrow::Cow::Borrowed(html);
    }
    let mut end = MAX_WEBVIEW_HTML_BYTES;
    while end > 0 && !html.is_char_boundary(end) {
        end -= 1;
    }
    std::borrow::Cow::Borrowed(&html[..end])
}

fn find_closing_raw_tag(bytes: &[u8], mut i: usize, tag: &str) -> Option<(usize, usize)> {
    let tag_bytes = tag.as_bytes();
    while i < bytes.len() {
        let Some(rel) = memchr::memchr(b'<', &bytes[i..]) else {
            return None;
        };
        let lt = i + rel;
        let name_start = lt + 2;
        let name_end = name_start + tag_bytes.len();
        if lt + 1 < bytes.len()
            && bytes[lt + 1] == b'/'
            && name_end <= bytes.len()
            && bytes[name_start..name_end].eq_ignore_ascii_case(tag_bytes)
        {
            let boundary = bytes.get(name_end).copied();
            if matches!(boundary, Some(b'>') | Some(b'/'))
                || boundary.is_some_and(|b| b.is_ascii_whitespace())
            {
                let rel_gt = bytes[name_end..].iter().position(|&b| b == b'>')?;
                return Some((lt, name_end + rel_gt));
            }
        }
        i = lt + 1;
    }
    None
}

// `tl` treats a boolean attribute (no `=`) as advancing past the whitespace
// that follows it, so a following attribute loses its first character. Give
// every valueless attribute an explicit empty value before parsing.
fn normalize_tag_attributes(tag: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'<' {
        return None;
    }
    let mut i = 1usize;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' && bytes[i] != b'/'
    {
        i += 1;
    }
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b'>' || bytes[i] == b'/' {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name_end = i;
        if name_end == name_start {
            i += 1;
            continue;
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            } else {
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
            }
        } else {
            let s = out.get_or_insert_with(|| String::with_capacity(tag.len().saturating_add(8)));
            s.push_str(&tag[copied..name_end]);
            s.push_str("=\"\"");
            copied = name_end;
        }
    }
    if let Some(mut s) = out {
        s.push_str(&tag[copied..]);
        Some(s)
    } else {
        None
    }
}

fn append_sanitized_piece(
    out: &mut Option<String>,
    html: &str,
    copied_until: &mut usize,
    start: usize,
    copied_end: usize,
    replacement: &str,
) {
    match out {
        Some(s) => s.push_str(&html[*copied_until..start]),
        None => {
            let mut s = String::with_capacity(html.len());
            s.push_str(&html[..start]);
            *out = Some(s);
        }
    }
    out.as_mut().unwrap().push_str(replacement);
    *copied_until = copied_end;
}

fn sanitize_html_for_tl(html: &str) -> std::borrow::Cow<'_, str> {
    let bytes = html.as_bytes();
    let mut out: Option<String> = None;
    let mut copied_until = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"<!--") {
            if let Some(rel) = html[i + 4..].find("-->") {
                i += 4 + rel + 3;
                continue;
            }
            break;
        }
        let Some(&next) = bytes.get(i + 1) else {
            break;
        };
        match next {
            b'!' | b'?' | b'/' => {
                if let Some(rel) = bytes[i + 1..].iter().position(|&b| b == b'>') {
                    i += 1 + rel + 1;
                } else {
                    break;
                }
                continue;
            }
            b if b.is_ascii_alphabetic() => {}
            _ => {
                i += 1;
                continue;
            }
        }
        let mut j = i + 1;
        let mut quote: Option<u8> = None;
        while j < bytes.len() {
            let b = bytes[j];
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
            } else if b == b'"' || b == b'\'' {
                quote = Some(b);
            } else if b == b'>' {
                break;
            }
            j += 1;
        }
        if j >= bytes.len() {
            break;
        }
        let gt = j;
        let content = &html[i + 1..gt];
        let name_end = content
            .bytes()
            .position(|b| b.is_ascii_whitespace() || b == b'/')
            .unwrap_or(content.len());
        let raw_name = &content[..name_end];
        let normalized = normalize_tag_attributes(&html[i..=gt]);
        let tag_text = normalized.as_deref().unwrap_or(&html[i..=gt]);
        let is_raw = raw_name.eq_ignore_ascii_case("script")
            || raw_name.eq_ignore_ascii_case("style")
            || raw_name.eq_ignore_ascii_case("head");
        if is_raw && !content.trim_end().ends_with('/') {
            if let Some((_close_start, close_end)) = find_closing_raw_tag(bytes, gt + 1, raw_name) {
                append_sanitized_piece(&mut out, html, &mut copied_until, i, gt + 1, tag_text);
                let s = out.as_mut().unwrap();
                s.push_str("</");
                s.push_str(raw_name);
                s.push('>');
                copied_until = close_end + 1;
                i = copied_until;
            } else {
                append_sanitized_piece(&mut out, html, &mut copied_until, i, bytes.len(), tag_text);
                break;
            }
            continue;
        }
        if let Some(normalized) = normalized {
            append_sanitized_piece(&mut out, html, &mut copied_until, i, gt + 1, &normalized);
        }
        i = gt + 1;
    }
    if let Some(mut s) = out {
        s.push_str(&html[copied_until..]);
        std::borrow::Cow::Owned(s)
    } else {
        std::borrow::Cow::Borrowed(html)
    }
}

fn parse_html(html: &str) -> HtmlElement {
    let mut root = HtmlElement {
        tag: "body".to_string(),
        attrs: Vec::new(),
        children: Vec::new(),
        context_menu: None,
    };
    let bounded = bound_html_for_parse(html);
    let sanitized = sanitize_html_for_tl(&bounded);
    let Ok(dom) = tl::parse(&sanitized, tl::ParserOptions::default()) else {
        return root;
    };
    let parser = dom.parser();

    enum Task {
        Node(tl::NodeHandle, usize),
        Close,
    }

    let mut tasks: Vec<Task> = dom
        .children()
        .iter()
        .rev()
        .map(|handle| Task::Node(*handle, 1))
        .collect();
    let mut open: Vec<HtmlElement> = Vec::new();
    let mut context_stack: Vec<Option<Rc<serde_json::Map<String, Value>>>> = Vec::new();
    let mut node_count = 0usize;

    while let Some(task) = tasks.pop() {
        match task {
            Task::Close => {
                context_stack.pop();
                let Some(el) = open.pop() else {
                    continue;
                };
                if let Some(parent) = open.last_mut() {
                    parent.children.push(HtmlNode::Element(el));
                } else {
                    root.children.push(HtmlNode::Element(el));
                }
            }
            Task::Node(handle, depth) => {
                let Some(node) = handle.get(parser) else {
                    continue;
                };
                match node {
                    tl::Node::Raw(raw) => {
                        let raw_text = raw.as_utf8_str();
                        let text = decode_entities(raw_text.as_ref());
                        push_text(&mut open, &mut root, &text);
                    }
                    tl::Node::Comment(_) => {}
                    tl::Node::Tag(tag) => {
                        let name = tag.name().as_utf8_str().to_ascii_lowercase();
                        if matches!(name.as_str(), "script" | "style" | "head") {
                            continue;
                        }
                        if node_count >= MAX_WEBVIEW_NODES {
                            break;
                        }
                        node_count += 1;
                        if depth <= MAX_WEBVIEW_DEPTH + 1 {
                            let mut attrs: Vec<(String, String)> = tag
                                .attributes()
                                .iter()
                                .map(|(key, value)| {
                                    let value = value
                                        .map(|value| decode_entities(&value).into_owned())
                                        .unwrap_or_default();
                                    (key.to_ascii_lowercase(), value)
                                })
                                .collect();
                            let own_context = attrs
                                .iter()
                                .find(|(key, _)| key == "data-vscode-context")
                                .and_then(|(_, value)| parse_webview_context_attr(value));
                            // Keep attributes only for the renderer; context is
                            // merged now so descendants do not inherit it twice.
                            attrs.retain(|(key, _)| key != "data-vscode-context");
                            let inherited = context_stack.last().cloned().unwrap_or(None);
                            let context_menu = own_context.map(|own| {
                                let mut merged = inherited
                                    .as_deref()
                                    .cloned()
                                    .unwrap_or_default();
                                for (key, value) in own {
                                    merged.insert(key, value);
                                }
                                Rc::new(merged)
                            });
                            let effective = context_menu.clone().or(inherited);
                            let el = HtmlElement {
                                tag: name,
                                attrs,
                                children: Vec::new(),
                                context_menu,
                            };
                            open.push(el);
                            context_stack.push(effective);
                            tasks.push(Task::Close);
                            let tag_children = tag.children();
                            let children = tag_children.top();
                            for idx in (0..children.len()).rev() {
                                if let Some(child) = children.get(idx) {
                                    tasks.push(Task::Node(*child, depth + 1));
                                }
                            }
                        } else {
                            let tag_children = tag.children();
                            let children = tag_children.top();
                            for idx in (0..children.len()).rev() {
                                if let Some(child) = children.get(idx) {
                                    tasks.push(Task::Node(*child, depth + 1));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    while let Some(el) = open.pop() {
        context_stack.pop();
        if let Some(parent) = open.last_mut() {
            parent.children.push(HtmlNode::Element(el));
        } else {
            root.children.push(HtmlNode::Element(el));
        }
    }
    root
}

const MAX_WEBVIEW_PARSE_CACHE_ENTRIES: usize = 4;
const MAX_WEBVIEW_CACHED_HTML_BYTES: usize = 512 * 1024;

struct WebviewParseCacheEntry {
    html: String,
    root: Rc<HtmlElement>,
}

thread_local! {
    static WEBVIEW_PARSE_CACHE: RefCell<Vec<WebviewParseCacheEntry>> =
        const { RefCell::new(Vec::new()) };
}

/// Parse webview HTML once per content string. The cache is exact-content
/// keyed and bounded, so a redraw with unchanged markup skips the `tl` parse
/// and DOM allocation while edits always produce a fresh tree.
fn parse_html_cached(html: &str) -> Rc<HtmlElement> {
    let cached = WEBVIEW_PARSE_CACHE.with(|cache| {
        cache
            .borrow()
            .iter()
            .find(|entry| entry.html.len() == html.len() && entry.html == html)
            .map(|entry| Rc::clone(&entry.root))
    });
    if let Some(root) = cached {
        return root;
    }
    let root = Rc::new(parse_html(html));
    if html.len() <= MAX_WEBVIEW_CACHED_HTML_BYTES {
        WEBVIEW_PARSE_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            while !cache.is_empty()
                && (cache.len() >= MAX_WEBVIEW_PARSE_CACHE_ENTRIES
                    || cache.iter().map(|entry| entry.html.len()).sum::<usize>() + html.len()
                        > MAX_WEBVIEW_CACHED_HTML_BYTES)
            {
                cache.remove(0);
            }
            cache.push(WebviewParseCacheEntry {
                html: html.to_owned(),
                root: Rc::clone(&root),
            });
        });
    }
    root
}

fn collapse_ws(text: &str) -> String {
    if text.trim().is_empty() {
        return String::new();
    }
    let mut out = String::new();
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space {
                out.push(' ');
            }
            pending_space = false;
            out.push(ch);
        }
    }
    if pending_space {
        out.push(' ');
    }
    out
}

fn node_text(node: &HtmlNode) -> String {
    let mut out = String::new();
    let mut stack = vec![node];
    while let Some(node) = stack.pop() {
        match node {
            HtmlNode::Text(text) => out.push_str(text),
            HtmlNode::Element(el) => {
                for child in el.children.iter().rev() {
                    stack.push(child);
                }
            }
        }
    }
    out
}

fn webview_class_for_tag(tag: &str) -> &'static str {
    match tag {
        "h1" => "webview-heading webview-h1",
        "h2" => "webview-heading webview-h2",
        "h3" => "webview-heading webview-h3",
        "h4" => "webview-heading webview-h4",
        "h5" => "webview-heading webview-h5",
        "h6" => "webview-heading webview-h6",
        "p" => "webview-paragraph",
        "div" | "section" | "article" | "header" | "footer" | "main" | "nav" | "body" | "html" => {
            "webview-block"
        }
        "ul" | "ol" => "webview-list",
        "li" => "webview-list-item",
        "pre" => "webview-pre",
        "code" => "webview-code",
        "strong" | "b" => "webview-strong",
        "em" | "i" => "webview-em",
        "a" => "webview-link",
        "label" => "webview-label",
        "span" => "webview-span",
        _ => "webview-block",
    }
}

const WEBVIEW_STATUS_PREFIX: &str = "Message from extension: ";
const MAX_WEBVIEW_STATUS_PREVIEW_CHARS: usize = 160;

struct BoundedJsonWriter {
    buf: Vec<u8>,
    limit: usize,
    stopped: bool,
}

impl BoundedJsonWriter {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::with_capacity(limit.min(1024)),
            limit,
            stopped: false,
        }
    }
}

impl Write for BoundedJsonWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.stopped {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "preview limit"));
        }
        let remaining = self.limit.saturating_sub(self.buf.len());
        if data.len() > remaining {
            self.buf.extend_from_slice(&data[..remaining]);
            self.stopped = true;
            return Err(io::Error::new(io::ErrorKind::WriteZero, "preview limit"));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn push_bounded_preview(out: &mut String, text: &str, max_chars: usize) -> bool {
    let mut count = 0usize;
    for ch in text.chars() {
        if count == max_chars {
            out.push('…');
            return true;
        }
        out.push(ch);
        count += 1;
    }
    false
}

fn serialize_bounded_preview(out: &mut String, value: &Value, max_chars: usize) {
    if max_chars == 0 {
        out.push('…');
        return;
    }
    let mut writer = BoundedJsonWriter::new(max_chars.saturating_mul(4));
    let _ = serde_json::to_writer(&mut writer, value);
    let text = String::from_utf8_lossy(&writer.buf);
    push_bounded_preview(out, text.trim_end_matches('\u{fffd}'), max_chars);
}

fn webview_status_text(msg: &Value) -> String {
    let mut out =
        String::with_capacity(WEBVIEW_STATUS_PREFIX.len() + MAX_WEBVIEW_STATUS_PREVIEW_CHARS + 4);
    out.push_str(WEBVIEW_STATUS_PREFIX);
    match msg {
        Value::String(s) => {
            push_bounded_preview(&mut out, s, MAX_WEBVIEW_STATUS_PREVIEW_CHARS);
        }
        Value::Object(map) => {
            let mut remaining = MAX_WEBVIEW_STATUS_PREVIEW_CHARS;
            if let Some(kind) = map.get("type").and_then(Value::as_str) {
                if push_bounded_preview(&mut out, kind, remaining) {
                    return out;
                }
                remaining = remaining.saturating_sub(kind.chars().count());
                if remaining <= 2 {
                    out.push('…');
                    return out;
                }
                out.push_str(": ");
                remaining -= 2;
            }
            serialize_bounded_preview(&mut out, msg, remaining);
        }
        other => serialize_bounded_preview(&mut out, other, MAX_WEBVIEW_STATUS_PREVIEW_CHARS),
    }
    out
}

#[derive(Clone, Debug)]
enum WebviewTarget {
    Panel(String),
    View(String),
}

impl WebviewTarget {
    fn container_id(&self) -> String {
        match self {
            WebviewTarget::Panel(id) => format!("webview-panel-{id}"),
            WebviewTarget::View(id) => format!("webview-view-{id}"),
        }
    }

    fn content_id(&self) -> String {
        match self {
            WebviewTarget::Panel(id) => format!("webview-content-{id}"),
            WebviewTarget::View(id) => format!("webview-view-content-{id}"),
        }
    }

    fn button_id(&self, index: usize) -> String {
        match self {
            WebviewTarget::Panel(id) => format!("webview-button-{id}-{index}"),
            WebviewTarget::View(id) => format!("webview-view-button-{id}-{index}"),
        }
    }

    fn status_id(&self) -> String {
        match self {
            WebviewTarget::Panel(id) => format!("webview-status-{id}"),
            WebviewTarget::View(id) => format!("webview-view-status-{id}"),
        }
    }

    fn container_class(&self) -> &'static str {
        match self {
            WebviewTarget::Panel(_) => "webview-panel",
            WebviewTarget::View(_) => "webview-view",
        }
    }
}

impl Workbench {
    fn render_webview_children(
        target: &Rc<WebviewTarget>,
        webview_id: &Rc<str>,
        children: &[HtmlNode],
        cx: &mut Context<Self>,
        button_counter: &mut usize,
    ) -> Vec<AnyElement> {
        children
            .iter()
            .map(|node| Self::render_webview_node(target, webview_id, node, cx, button_counter))
            .collect()
    }

    fn attach_webview_context_menu(
        element: Div,
        context_menu: Option<&Rc<serde_json::Map<String, Value>>>,
        webview_id: &Rc<str>,
        cx: &mut Context<Self>,
    ) -> Div {
        let Some(context) = context_menu else {
            return element;
        };
        let context = Rc::clone(context);
        let webview_id = Rc::clone(webview_id);
        element.on_context_menu(cx.listener(move |this, e: &ContextMenuEvent, _, cx| {
            cx.stop_propagation();
            let _ = this.open_webview_context_menu(
                &webview_id,
                Some(context.as_ref()),
                e.position.x.0,
                e.position.y.0,
                cx,
            );
        }))
    }

    fn send_webview_target_message(
        &mut self,
        target: &WebviewTarget,
        message: Value,
        cx: &mut Context<Self>,
    ) {
        match target {
            WebviewTarget::Panel(id) => self.send_webview_message(id, message, cx),
            WebviewTarget::View(id) => self.send_webview_view_message(id, message, cx),
        }
    }

    fn render_webview_node(
        target: &Rc<WebviewTarget>,
        webview_id: &Rc<str>,
        node: &HtmlNode,
        cx: &mut Context<Self>,
        button_counter: &mut usize,
    ) -> AnyElement {
        match node {
            HtmlNode::Text(text) => {
                let text = collapse_ws(text);
                if text.is_empty() {
                    span().into_any_element()
                } else {
                    span().child(text).into_any_element()
                }
            }
            HtmlNode::Element(el) => {
                let tag = el.tag.as_str();
                if tag == "br" {
                    let element = div().class("webview-br");
                    return Self::attach_webview_context_menu(
                        element,
                        el.context_menu.as_ref(),
                        webview_id,
                        cx,
                    )
                    .into_any_element();
                }
                if tag == "hr" {
                    let element = div().class("webview-hr");
                    return Self::attach_webview_context_menu(
                        element,
                        el.context_menu.as_ref(),
                        webview_id,
                        cx,
                    )
                    .into_any_element();
                }
                if tag == "img" {
                    let alt = el.attr("alt").unwrap_or("image");
                    let element = span()
                        .class("webview-img-placeholder")
                        .child(format!("[image: {alt}]"));
                    return Self::attach_webview_context_menu(
                        element,
                        el.context_menu.as_ref(),
                        webview_id,
                        cx,
                    )
                    .into_any_element();
                }
                if tag == "input" || tag == "textarea" {
                    let placeholder = el
                        .attr("placeholder")
                        .or_else(|| el.attr("value"))
                        .unwrap_or("");
                    let label = if placeholder.is_empty() {
                        if tag == "textarea" {
                            node_text(node)
                        } else {
                            String::new()
                        }
                    } else {
                        placeholder.to_string()
                    };
                    let element = div().class("webview-input").child(label);
                    return Self::attach_webview_context_menu(
                        element,
                        el.context_menu.as_ref(),
                        webview_id,
                        cx,
                    )
                    .into_any_element();
                }
                if tag == "button" {
                    let index = *button_counter;
                    *button_counter += 1;
                    let id_attr = el
                        .attr("id")
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("button-{index}"));
                    let data_message = el.attr("data-message").unwrap_or("").to_string();
                    let text = node_text(node);
                    let message = json!({
                        "type": "click",
                        "id": id_attr,
                        "data": data_message,
                        "text": text,
                    });
                    let children = Self::render_webview_children(
                        target,
                        webview_id,
                        &el.children,
                        cx,
                        button_counter,
                    );
                    let target_for_click = Rc::clone(target);
                    let button_id = target.button_id(index);
                    let mut button = div()
                        .id(button_id)
                        .class("webview-button")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.send_webview_target_message(
                                &target_for_click,
                                message.clone(),
                                cx,
                            );
                        }));
                    if let Some(attr_id) = el.attr("id") {
                        button = button.title(attr_id.to_string());
                    }
                    let button = Self::attach_webview_context_menu(
                        button,
                        el.context_menu.as_ref(),
                        webview_id,
                        cx,
                    );
                    return button.children(children).into_any_element();
                }

                let children = Self::render_webview_children(
                    target,
                    webview_id,
                    &el.children,
                    cx,
                    button_counter,
                );
                let class = webview_class_for_tag(tag);
                if tag == "li" {
                    let mut item =
                        div().class(class).child(span().class("webview-bullet").child("•"));
                    for child in children {
                        item = item.child(child);
                    }
                    if let Some(href) = el.attr("href") {
                        item = item.title(href.to_string());
                    }
                    let item = Self::attach_webview_context_menu(
                        item,
                        el.context_menu.as_ref(),
                        webview_id,
                        cx,
                    );
                    return item.into_any_element();
                }
                if matches!(
                    tag,
                    "code" | "strong" | "b" | "em" | "i" | "a" | "span" | "label"
                ) {
                    let mut span_el = span().class(class);
                    for child in children {
                        span_el = span_el.child(child);
                    }
                    if let Some(href) = el.attr("href") {
                        span_el = span_el.title(href.to_string());
                    }
                    let span_el = Self::attach_webview_context_menu(
                        span_el,
                        el.context_menu.as_ref(),
                        webview_id,
                        cx,
                    );
                    return span_el.into_any_element();
                }
                let mut block = div().class(class);
                if let Some(style) = el.attr("style") {
                    if let Some(color) = style
                        .split(';')
                        .find_map(|part| part.trim().strip_prefix("color:"))
                    {
                        let color = color.trim();
                        if color.starts_with('#') || color.starts_with("rgb") {
                            if let Some(rgba) = parse_color(color) {
                                block = block.text_color(rgba);
                            }
                        }
                    }
                }
                for child in children {
                    block = block.child(child);
                }
                let block = Self::attach_webview_context_menu(
                    block,
                    el.context_menu.as_ref(),
                    webview_id,
                    cx,
                );
                block.into_any_element()
            }
        }
    }

    fn render_webview_surface(
        &self,
        target: &WebviewTarget,
        webview_id: &str,
        html: &str,
        received: Option<&Value>,
        empty_text: &str,
        cx: &mut Context<Self>,
    ) -> Div {
        let menu_webview_id: Rc<str> = Rc::from(webview_id);
        let surface_webview_id = Rc::clone(&menu_webview_id);
        let mut surface = div()
            .id(target.container_id())
            .class(target.container_class())
            .on_context_menu(cx.listener(move |this, e: &ContextMenuEvent, _, cx| {
                cx.stop_propagation();
                let _ = this.open_webview_context_menu(
                    &surface_webview_id,
                    None,
                    e.position.x.0,
                    e.position.y.0,
                    cx,
                );
            }));
        let target = Rc::new(target.clone());
        let mut content = div()
            .id(target.content_id())
            .class("webview-content");
        if html.trim().is_empty() {
            content = content.child(
                div()
                    .class("webview-empty")
                    .child(empty_text.to_string()),
            );
        } else {
            let root = parse_html_cached(html);
            let mut counter = 0usize;
            let children = Self::render_webview_children(
                &target,
                &menu_webview_id,
                &root.children,
                cx,
                &mut counter,
            );
            let mut body = div().class("webview-body");
            for child in children {
                body = body.child(child);
            }
            content = content.child(body);
        }
        surface = surface.child(content);
        if let Some(msg) = received {
            surface = surface.child(
                div()
                    .id(target.status_id())
                    .class("webview-status")
                    .child(webview_status_text(msg)),
            );
        }
        surface
    }

    pub(crate) fn render_webview_panel(
        &mut self,
        panel_id: &str,
        cx: &mut Context<Self>,
    ) -> Div {
        let Some(panel) = self.ext_webviews.get(panel_id) else {
            return div().class("webview-panel");
        };
        let target = WebviewTarget::Panel(panel_id.to_string());
        self.render_webview_surface(
            &target,
            &panel.view_type,
            &panel.html,
            panel.received_messages.last(),
            "Webview content will appear here.",
            cx,
        )
    }

    pub(crate) fn render_webview_view(
        &mut self,
        view_id: &str,
        cx: &mut Context<Self>,
    ) -> Div {
        let Some(view) = self.ext_webview_views.get(view_id) else {
            return div().class("webview-view");
        };
        let target = WebviewTarget::View(view_id.to_string());
        let mut surface = self.render_webview_surface(
            &target,
            view_id,
            &view.html,
            view.received_messages.last(),
            "Webview view content will appear here.",
            cx,
        );
        let focus_view = view_id.to_string();
        surface = surface.on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _, cx| {
                this.focus_webview_view(&focus_view, cx);
            }),
        );
        surface
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn max_depth(root: &HtmlElement) -> usize {
        let mut stack = vec![(root, 0usize)];
        let mut max = 0usize;
        while let Some((el, depth)) = stack.pop() {
            max = max.max(depth);
            for child in &el.children {
                if let HtmlNode::Element(child) = child {
                    stack.push((child, depth + 1));
                }
            }
        }
        max
    }

    fn element_count(root: &HtmlElement) -> usize {
        let mut stack = vec![root];
        let mut count = 0usize;
        while let Some(el) = stack.pop() {
            for child in &el.children {
                if let HtmlNode::Element(child) = child {
                    count += 1;
                    stack.push(child);
                }
            }
        }
        count
    }

    #[test]
    fn deep_nesting_is_capped_without_stack_overflow() {
        let html = format!("{}x{}", "<div>".repeat(2000), "</div>".repeat(2000));
        let root = parse_html(&html);
        assert!(
            max_depth(&root) <= MAX_WEBVIEW_DEPTH + 1,
            "depth {} exceeded cap",
            max_depth(&root)
        );
        assert!(node_text(&HtmlNode::Element(root)).contains('x'));
    }

    #[test]
    fn node_count_is_capped() {
        let html = "<span></span>".repeat(MAX_WEBVIEW_NODES + 500);
        let root = parse_html(&html);
        assert!(element_count(&root) <= MAX_WEBVIEW_NODES);
    }

    #[test]
    fn node_text_preserves_order_iteratively() {
        let root = parse_html("<button>a<b>b</b>c</button>");
        let Some(HtmlNode::Element(button)) = root.children.first() else {
            panic!("expected button element");
        };
        assert_eq!(node_text(&HtmlNode::Element(button.clone())), "abc");
    }

    #[test]
    fn entities_decode_named_numeric_and_preserve_unknown() {
        let root = parse_html(
            "<p>&amp; &lt; &gt; &quot; &apos; &nbsp; &#65; &#x42; &#X43; &unknown; &amp;lt; &incomplete</p>",
        );
        assert_eq!(
            node_text(&HtmlNode::Element(root)),
            "& < > \" '   A B C &unknown; &lt; &incomplete"
        );
    }

    #[test]
    fn attributes_lowercase_decode_and_keep_boolean_values() {
        let root = parse_html(
            r#"<BUTTON DATA-Key="a&amp;b" disabled CLASS="primary &#x26; wide">Go</BUTTON>"#,
        );
        let Some(HtmlNode::Element(button)) = root.children.first() else {
            panic!("expected button element");
        };
        assert_eq!(button.tag, "button");
        assert_eq!(button.attr("data-key"), Some("a&b"));
        assert_eq!(button.attr("disabled"), Some(""));
        assert_eq!(button.attr("class"), Some("primary & wide"));
    }

    #[test]
    fn malformed_html_keeps_recoverable_content() {
        let root = parse_html("<div><p>hello <b>world</div> trailing &amp; tail");
        let text = node_text(&HtmlNode::Element(root.clone()));
        assert!(text.contains("hello"), "missing hello in {text:?}");
        assert!(text.contains("world"), "missing world in {text:?}");
        assert!(text.contains("trailing"), "missing trailing in {text:?}");
        assert!(text.contains('&'), "missing entity decode in {text:?}");

        let unterminated = parse_html("<div>unterminated <span");
        let text = node_text(&HtmlNode::Element(unterminated));
        assert!(text.contains("unterminated"), "missing text in {text:?}");
    }

    #[test]
    fn script_style_head_and_comments_are_skipped() {
        let html = r#"
            <!-- <script>commented()</script> -->
            <div>visible</div>
            <SCRIPT type="text/javascript">if (a < b && c > d) { fake("<b>no</b>"); }</SCRIPT>
            <style>
                .x::before { content: "<p>not text</p>"; }
            </style>
            <head><title>hidden title</title><meta name="x"></head>
            <p>after</p>
        "#;
        let root = parse_html(html);
        let text = node_text(&HtmlNode::Element(root.clone()));
        assert!(text.contains("visible"), "text: {text:?}");
        assert!(text.contains("after"), "text: {text:?}");
        for hidden in ["commented", "fake", "not text", "hidden title"] {
            assert!(!text.contains(hidden), "leaked {hidden:?} in {text:?}");
        }
        fn has_tag(el: &HtmlElement, tag: &str) -> bool {
            el.children.iter().any(|child| match child {
                HtmlNode::Element(child) => child.tag == tag || has_tag(child, tag),
                _ => false,
            })
        }
        assert!(!has_tag(&root, "script"));
        assert!(!has_tag(&root, "style"));
        assert!(!has_tag(&root, "head"));
    }

    #[test]
    fn nesting_beyond_cap_flattens_text_under_retained_parent() {
        let depth = MAX_WEBVIEW_DEPTH + 25;
        let html = format!("{}leaf{}", "<div>".repeat(depth), "</div>".repeat(depth));
        let root = parse_html(&html);
        assert!(max_depth(&root) <= MAX_WEBVIEW_DEPTH + 1);
        assert!(node_text(&HtmlNode::Element(root)).contains("leaf"));
    }

    #[test]
    fn parse_cache_reuses_identical_html_and_reparses_changes() {
        let html = "<div>cache probe unique A</div>";
        let first = parse_html_cached(html);
        let second = parse_html_cached(html);
        assert!(Rc::ptr_eq(&first, &second));
        let changed = parse_html_cached("<div>cache probe unique B</div>");
        assert!(!Rc::ptr_eq(&first, &changed));
        let too_large = format!(
            "{}cache probe oversized",
            "x".repeat(MAX_WEBVIEW_CACHED_HTML_BYTES)
        );
        let oversized_first = parse_html_cached(&too_large);
        let oversized_second = parse_html_cached(&too_large);
        assert!(!Rc::ptr_eq(&oversized_first, &oversized_second));
    }

    #[test]
    fn status_preview_is_bounded_and_preserves_object_type_prefix() {
        let huge_text = "🔥".repeat(10_000);
        let status = webview_status_text(&Value::String(huge_text));
        assert!(status.starts_with(WEBVIEW_STATUS_PREFIX));
        assert!(status.chars().count() <= WEBVIEW_STATUS_PREFIX.len() + MAX_WEBVIEW_STATUS_PREVIEW_CHARS + 1);
        assert!(status.ends_with('…'));

        let huge_object = json!({
            "type": "pong",
            "data": "x".repeat(100_000),
        });
        let status = webview_status_text(&huge_object);
        assert!(status.starts_with("Message from extension: pong: {"));
        assert!(status.chars().count() <= WEBVIEW_STATUS_PREFIX.len() + MAX_WEBVIEW_STATUS_PREVIEW_CHARS + 1);

        let small = json!({ "type": "ready", "value": 3 });
        let status = webview_status_text(&small);
        assert!(status.contains("ready: "));
        assert!(status.contains("\"value\":3"));
    }

    #[test]
    fn oversized_html_is_truncated_for_storage_and_parsing() {
        let huge = "x".repeat(MAX_WEBVIEW_HTML_BYTES + 4096);
        let stored = bound_webview_html(huge.clone());
        assert!(stored.len() <= MAX_WEBVIEW_HTML_BYTES + HTML_TRUNCATION_NOTICE.len());
        assert!(stored.ends_with(HTML_TRUNCATION_NOTICE));

        let root = parse_html(&format!("<div>{huge}</div>"));
        let text = node_text(&HtmlNode::Element(root));
        assert!(text.len() <= MAX_WEBVIEW_HTML_BYTES);
    }

    fn collect_elements<'a>(el: &'a HtmlElement, out: &mut Vec<&'a HtmlElement>) {
        for child in &el.children {
            if let HtmlNode::Element(child) = child {
                out.push(child);
                collect_elements(child, out);
            }
        }
    }

    #[test]
    fn data_vscode_context_parses_merges_and_bounds() {
        let root = parse_html(
            r#"<div id="outer" data-vscode-context='{"outerKey":"outer","webviewItem":"outer"}'><span><button id="inner" data-vscode-context='{"webviewItem":"gitlens:branch+ahead","listMultiSelection":true}'>x</button></span></div><div id="bad" data-vscode-context='not json'>bad</div><div id="array" data-vscode-context='[1,2]'>arr</div>"#,
        );
        let mut elements = Vec::new();
        collect_elements(&root, &mut elements);
        let by_id = |id: &str| {
            elements
                .iter()
                .copied()
                .find(|el| el.attr("id") == Some(id))
                .unwrap_or_else(|| panic!("missing element {id}"))
        };
        let outer = by_id("outer").context_menu.as_ref().expect("outer context");
        assert_eq!(outer.get("outerKey"), Some(&json!("outer")));
        assert_eq!(outer.get("webviewItem"), Some(&json!("outer")));
        let inner = by_id("inner").context_menu.as_ref().expect("inner context");
        assert_eq!(inner.get("outerKey"), Some(&json!("outer")));
        assert_eq!(inner.get("webviewItem"), Some(&json!("gitlens:branch+ahead")));
        assert_eq!(inner.get("listMultiSelection"), Some(&json!(true)));
        assert!(by_id("bad").context_menu.is_none());
        assert!(by_id("array").context_menu.is_none());

        let too_many_keys = (0..=MAX_WEBVIEW_CONTEXT_KEYS)
            .map(|idx| format!("\"k{idx}\":true"))
            .collect::<Vec<_>>()
            .join(",");
        let html = format!(
            r#"<div id="many" data-vscode-context='{{{too_many_keys}}}'>many</div>"#
        );
        let root = parse_html(&html);
        let mut elements = Vec::new();
        collect_elements(&root, &mut elements);
        assert!(elements
            .iter()
            .find(|el| el.attr("id") == Some("many"))
            .expect("many element")
            .context_menu
            .is_none());

        let huge_value = "x".repeat(MAX_WEBVIEW_CONTEXT_BYTES + 1);
        let html = format!(
            r#"<div id="huge" data-vscode-context='{{"a":"{huge_value}"}}'>huge</div>"#
        );
        let root = parse_html(&html);
        let mut elements = Vec::new();
        collect_elements(&root, &mut elements);
        assert!(elements
            .iter()
            .find(|el| el.attr("id") == Some("huge"))
            .expect("huge element")
            .context_menu
            .is_none());
    }

    #[test]
    fn data_vscode_context_on_body_inherits_into_children() {
        let root = parse_html(
            r#"<html><body data-vscode-context='{"webview":"test.view","count":1}'><div data-vscode-context='{"inner":true}'><section><button id="btn">Go</button></section></div></body></html>"#,
        );
        let mut elements = Vec::new();
        collect_elements(&root, &mut elements);
        let body = elements
            .iter()
            .copied()
            .find(|el| el.tag == "body")
            .expect("body element");
        let body_ctx = body.context_menu.as_ref().expect("body context");
        assert_eq!(body_ctx.get("webview"), Some(&json!("test.view")));
        assert_eq!(body_ctx.get("count"), Some(&json!(1)));
        let context_div = elements
            .iter()
            .copied()
            .find(|el| el.tag == "div")
            .expect("context div");
        let div_ctx = context_div
            .context_menu
            .as_ref()
            .expect("div context");
        assert_eq!(div_ctx.get("webview"), Some(&json!("test.view")));
        assert_eq!(div_ctx.get("count"), Some(&json!(1)));
        assert_eq!(div_ctx.get("inner"), Some(&json!(true)));
        let section = elements
            .iter()
            .copied()
            .find(|el| el.tag == "section")
            .expect("section");
        // Elements without their own attribute do not attach a handler; the
        // right-click bubbles to the context-bearing ancestor.
        assert!(section.context_menu.is_none());
        let btn = elements
            .iter()
            .copied()
            .find(|el| el.attr("id") == Some("btn"))
            .expect("button");
        assert!(btn.context_menu.is_none());
    }

    #[test]
    fn tag_classes_use_static_variants() {
        assert_eq!(webview_class_for_tag("h1"), "webview-heading webview-h1");
        assert_eq!(webview_class_for_tag("h6"), "webview-heading webview-h6");
        assert_eq!(webview_class_for_tag("p"), "webview-paragraph");
        assert_eq!(webview_class_for_tag("unknown"), "webview-block");
    }
}
