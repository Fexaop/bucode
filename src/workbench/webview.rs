//! Extension webview panel surface.
//!
//! bucode does not embed a browser engine, so webview panels render a useful
//! HTML subset natively (headings, paragraphs, lists, code, buttons, inputs)
//! and translate button clicks into `webview.onDidReceiveMessage` events.
//! `webview.postMessage` replies are recorded on the panel and shown in a
//! small status strip; extension HTML updates re-render the surface.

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
}

impl HtmlElement {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

fn decode_entities(text: &str) -> String {
    let mut out = text
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ");
    // Basic numeric entities.
    while let Some(start) = out.find("&#") {
        let Some(end_rel) = out[start + 2..].find(';') else {
            break;
        };
        let end = start + 2 + end_rel;
        let digits = &out[start + 2..end];
        let parsed = if let Some(hex) = digits.strip_prefix('x').or_else(|| digits.strip_prefix('X'))
        {
            u32::from_str_radix(hex, 16).ok()
        } else {
            digits.parse::<u32>().ok()
        };
        if let Some(code) = parsed.and_then(char::from_u32) {
            out.replace_range(start..=end, &code.to_string());
        } else {
            break;
        }
    }
    out
}

fn split_tag_name(content: &str) -> (&str, &str) {
    match content.find(|c: char| c.is_whitespace()) {
        Some(idx) => (&content[..idx], &content[idx..]),
        None => (content, ""),
    }
}

fn parse_attrs(rest: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let chars: Vec<char> = rest.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let start = i;
        while i < chars.len() && !chars[i].is_whitespace() && chars[i] != '=' {
            i += 1;
        }
        let name: String = chars[start..i].iter().collect::<String>().to_ascii_lowercase();
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < chars.len() && chars[i] == '=' {
            i += 1;
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            if i < chars.len() && (chars[i] == '"' || chars[i] == '\'') {
                let quote = chars[i];
                i += 1;
                let vstart = i;
                while i < chars.len() && chars[i] != quote {
                    i += 1;
                }
                value = chars[vstart..i].iter().collect();
                if i < chars.len() {
                    i += 1;
                }
            } else {
                let vstart = i;
                while i < chars.len() && !chars[i].is_whitespace() {
                    i += 1;
                }
                value = chars[vstart..i].iter().collect();
            }
        }
        if !name.is_empty() {
            attrs.push((name, decode_entities(&value)));
        }
    }
    attrs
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

fn parse_html(html: &str) -> HtmlElement {
    let mut root = HtmlElement {
        tag: "body".to_string(),
        attrs: Vec::new(),
        children: Vec::new(),
    };
    let mut stack: Vec<HtmlElement> = Vec::new();
    let bytes = html.as_bytes();
    let lower = html.to_ascii_lowercase();
    let mut i = 0usize;
    let mut text_start = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if i > text_start {
            let text = decode_entities(&html[text_start..i]);
            push_text(&mut stack, &mut root, &text);
        }
        if html[i..].starts_with("<!--") {
            if let Some(end) = html[i + 4..].find("-->") {
                i = i + 4 + end + 3;
                text_start = i;
                continue;
            }
            break;
        }
        if i + 1 < bytes.len() && (bytes[i + 1] == b'!' || bytes[i + 1] == b'?') {
            if let Some(end) = html[i..].find('>') {
                i += end + 1;
                text_start = i;
                continue;
            }
            break;
        }
        let mut j = i + 1;
        let mut quote: Option<u8> = None;
        while j < bytes.len() {
            let c = bytes[j];
            if let Some(q) = quote {
                if c == q {
                    quote = None;
                }
            } else if c == b'"' || c == b'\'' {
                quote = Some(c);
            } else if c == b'>' {
                break;
            }
            j += 1;
        }
        if j >= bytes.len() {
            break;
        }
        let inner = html[i + 1..j].trim();
        if let Some(rest) = inner.strip_prefix('/') {
            let tag = rest
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if let Some(pos) = stack.iter().rposition(|el| el.tag == tag) {
                while stack.len() > pos {
                    let el = stack.pop().unwrap();
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(HtmlNode::Element(el));
                    } else {
                        root.children.push(HtmlNode::Element(el));
                    }
                }
            }
        } else {
            let self_closing = inner.ends_with('/');
            let content = inner.trim_end_matches('/').trim();
            let (raw_tag, rest) = split_tag_name(content);
            let tag = raw_tag.to_ascii_lowercase();
            if matches!(tag.as_str(), "script" | "style" | "head") {
                let close = format!("</{tag}");
                if let Some(rel) = lower[j + 1..].find(&close) {
                    let after = j + 1 + rel;
                    if let Some(gt) = html[after..].find('>') {
                        i = after + gt + 1;
                        text_start = i;
                        continue;
                    }
                }
                break;
            }
            let el = HtmlElement {
                tag: tag.clone(),
                attrs: parse_attrs(rest),
                children: Vec::new(),
            };
            if self_closing
                || matches!(
                    tag.as_str(),
                    "br" | "img" | "input" | "hr" | "meta" | "link"
                )
            {
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(HtmlNode::Element(el));
                } else {
                    root.children.push(HtmlNode::Element(el));
                }
            } else {
                stack.push(el);
            }
        }
        i = j + 1;
        text_start = i;
    }
    if text_start < html.len() {
        let text = decode_entities(&html[text_start..]);
        push_text(&mut stack, &mut root, &text);
    }
    while let Some(el) = stack.pop() {
        if let Some(parent) = stack.last_mut() {
            parent.children.push(HtmlNode::Element(el));
        } else {
            root.children.push(HtmlNode::Element(el));
        }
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
    match node {
        HtmlNode::Text(text) => text.clone(),
        HtmlNode::Element(el) => el.children.iter().map(node_text).collect::<Vec<_>>().join(""),
    }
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
        &mut self,
        target: &WebviewTarget,
        children: &[HtmlNode],
        cx: &mut Context<Self>,
        button_counter: &mut usize,
    ) -> Vec<AnyElement> {
        children
            .iter()
            .map(|node| self.render_webview_node(target, node, cx, button_counter))
            .collect()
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
        &mut self,
        target: &WebviewTarget,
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
                    return div().class("webview-br").into_any_element();
                }
                if tag == "hr" {
                    return div().class("webview-hr").into_any_element();
                }
                if tag == "img" {
                    let alt = el.attr("alt").unwrap_or("image");
                    return span()
                        .class("webview-img-placeholder")
                        .child(format!("[image: {alt}]"))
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
                    return div()
                        .class("webview-input")
                        .child(label)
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
                    let children =
                        self.render_webview_children(target, &el.children, cx, button_counter);
                    let target_for_click = target.clone();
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
                    return button.children(children).into_any_element();
                }

                let children =
                    self.render_webview_children(target, &el.children, cx, button_counter);
                let class = match tag {
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                        format!("webview-heading webview-{tag}")
                    }
                    "p" => "webview-paragraph".to_string(),
                    "div" | "section" | "article" | "header" | "footer" | "main" | "nav"
                    | "body" | "html" => "webview-block".to_string(),
                    "ul" | "ol" => "webview-list".to_string(),
                    "li" => "webview-list-item".to_string(),
                    "pre" => "webview-pre".to_string(),
                    "code" => "webview-code".to_string(),
                    "strong" | "b" => "webview-strong".to_string(),
                    "em" | "i" => "webview-em".to_string(),
                    "a" => "webview-link".to_string(),
                    "label" => "webview-label".to_string(),
                    "span" => "webview-span".to_string(),
                    _ => "webview-block".to_string(),
                };
                if tag == "li" {
                    let mut item =
                        div().class(class).child(span().class("webview-bullet").child("•"));
                    for child in children {
                        item = item.child(child);
                    }
                    if let Some(href) = el.attr("href") {
                        item = item.title(href.to_string());
                    }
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
                            block = block.style(format!("color: {color};"));
                        }
                    }
                }
                for child in children {
                    block = block.child(child);
                }
                block.into_any_element()
            }
        }
    }

    fn render_webview_surface(
        &mut self,
        target: &WebviewTarget,
        html: &str,
        received: Option<&Value>,
        empty_text: &str,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut surface = div()
            .id(target.container_id())
            .class(target.container_class());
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
            let root = parse_html(html);
            let mut counter = 0usize;
            let children = self.render_webview_children(target, &root.children, cx, &mut counter);
            let mut body = div().class("webview-body");
            for child in children {
                body = body.child(child);
            }
            content = content.child(body);
        }
        surface = surface.child(content);
        if let Some(msg) = received {
            let preview = match msg {
                Value::String(s) => s.clone(),
                Value::Object(map) => map
                    .get("type")
                    .and_then(Value::as_str)
                    .map(|kind| format!("{kind}: {msg}"))
                    .unwrap_or_else(|| msg.to_string()),
                other => other.to_string(),
            };
            surface = surface.child(
                div()
                    .id(target.status_id())
                    .class("webview-status")
                    .child(format!("Message from extension: {preview}")),
            );
        }
        surface
    }

    pub(crate) fn render_webview_panel(
        &mut self,
        panel_id: &str,
        cx: &mut Context<Self>,
    ) -> Div {
        let Some(panel) = self.ext_webviews.get(panel_id).cloned() else {
            return div().class("webview-panel");
        };
        let target = WebviewTarget::Panel(panel_id.to_string());
        self.render_webview_surface(
            &target,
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
        let Some(view) = self.ext_webview_views.get(view_id).cloned() else {
            return div().class("webview-view");
        };
        let target = WebviewTarget::View(view_id.to_string());
        self.render_webview_surface(
            &target,
            &view.html,
            view.received_messages.last(),
            "Webview view content will appear here.",
            cx,
        )
    }
}
