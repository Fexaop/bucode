//! Chat panel: extension-contributed chat participants, their streaming
//! responses, follow-up suggestions, and the input row.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use blenderui::prelude::*;
use pulldown_cmark::{
    Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd,
};

use crate::services::exthost::{
    ExtChatFollowup, ExtChatPart, ExtChatPreviousRequest, ExtFileOperation, ExtPosition,
    ExtWorkspaceTextEdit, MAX_CHAT_PART_EDITS, MAX_CHAT_PART_EDIT_TEXT_BYTES,
    MAX_CHAT_PART_EDIT_URI_BYTES, MAX_CHAT_PART_FILE_OPS, MAX_CHAT_PART_PATH_BYTES,
};

use super::extensions::{ChatEditScope, canonical_path_key};
use super::icons;
use super::{FocusArea, InlineChatState, Workbench, delete_word_backward, delete_word_forward};

const MAX_CHAT_MESSAGES: usize = 200;
pub(super) const MAX_CHAT_PARTS: usize = 256;
pub(super) const MAX_CHAT_FOLLOWUPS: usize = 16;
pub(super) const MAX_CHAT_PART_TEXT_BYTES: usize = 256 * 1024;
pub(super) const MAX_CHAT_FIELD_BYTES: usize = 4 * 1024;
const MAX_CHAT_ARGS: usize = 64;
const MAX_CHAT_ARGS_BYTES: usize = 16 * 1024;
pub(super) const MAX_CHAT_INPUT_BYTES: usize = 64 * 1024;
pub(super) const MAX_CHAT_ERROR_BYTES: usize = 4 * 1024;
const MAX_CHAT_SESSIONS: usize = 40;
const MAX_CHAT_CONTEXT: usize = 8;
const MAX_CHAT_TITLE_CHARS: usize = 48;
const MAX_HISTORY_QUERY_BYTES: usize = 512;
const MAX_CHAT_PREVIOUS_REQUESTS: usize = 100;

pub const CHAT_MODELS: &[&str] = &[
    "Auto",
    "Claude Sonnet 4",
    "GPT-4.1",
    "Gemini 2.5 Pro",
    "o3-mini",
];

/// Upper bounds for markdown parsing so untrusted, deeply nested or
/// adversarially large extension output renders as plain text instead of
/// building an unbounded AST.
const MAX_MARKDOWN_EVENTS: usize = 8192;
const MAX_MARKDOWN_DEPTH: usize = 24;

const ICON_COMMENT: &str = "\u{eac7}";
const ICON_SPARKLE: &str = "\u{ec10}";
const ICON_COPILOT: &str = "\u{ec1e}";
const ICON_LINK_EXTERNAL: &str = "\u{eb14}";
const ICON_LIST_UNORDERED: &str = "\u{eb17}";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MdAlignment {
    None,
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MdInline {
    Text(String),
    Code(String),
    Strong(Vec<MdInline>),
    Emphasis(Vec<MdInline>),
    Strike(Vec<MdInline>),
    Link {
        href: String,
        title: String,
        children: Vec<MdInline>,
    },
    Image {
        src: String,
        title: String,
        alt: String,
    },
    SoftBreak,
    HardBreak,
    TaskMarker(bool),
    Html(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MdBlock {
    Paragraph(Vec<MdInline>),
    Heading {
        level: u8,
        inlines: Vec<MdInline>,
    },
    CodeBlock {
        language: String,
        code: String,
    },
    Quote(Vec<MdBlock>),
    List {
        ordered: bool,
        start: u64,
        items: Vec<Vec<MdBlock>>,
    },
    Table {
        alignments: Vec<MdAlignment>,
        head: Vec<Vec<MdInline>>,
        rows: Vec<Vec<Vec<MdInline>>>,
    },
    Rule,
    Html(String),
    Plain(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct MarkdownDoc {
    blocks: Vec<MdBlock>,
}

impl MarkdownDoc {
    fn plain(text: &str) -> Self {
        MarkdownDoc {
            blocks: vec![MdBlock::Plain(text.to_string())],
        }
    }
}

fn heading_level_number(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn map_alignment(alignment: Alignment) -> MdAlignment {
    match alignment {
        Alignment::None => MdAlignment::None,
        Alignment::Left => MdAlignment::Left,
        Alignment::Center => MdAlignment::Center,
        Alignment::Right => MdAlignment::Right,
    }
}

fn is_block_start(event: &Event<'_>) -> bool {
    match event {
        Event::Start(tag) => matches!(
            tag,
            Tag::Paragraph
                | Tag::Heading { .. }
                | Tag::BlockQuote(_)
                | Tag::CodeBlock(_)
                | Tag::HtmlBlock
                | Tag::List(_)
                | Tag::Item
                | Tag::FootnoteDefinition(_)
                | Tag::DefinitionList
                | Tag::DefinitionListTitle
                | Tag::DefinitionListDefinition
                | Tag::Table(_)
                | Tag::TableHead
                | Tag::TableRow
                | Tag::TableCell
                | Tag::MetadataBlock(_)
        ),
        Event::Rule | Event::Html(_) => true,
        _ => false,
    }
}

fn is_inline_event(event: &Event<'_>) -> bool {
    matches!(
        event,
        Event::Text(_)
            | Event::Code(_)
            | Event::InlineMath(_)
            | Event::DisplayMath(_)
            | Event::InlineHtml(_)
            | Event::FootnoteReference(_)
            | Event::SoftBreak
            | Event::HardBreak
            | Event::TaskListMarker(_)
            | Event::Start(
                Tag::Emphasis
                    | Tag::Strong
                    | Tag::Strikethrough
                    | Tag::Superscript
                    | Tag::Subscript
                    | Tag::Link { .. }
                    | Tag::Image { .. }
            )
    )
}

fn push_md_text(out: &mut Vec<MdInline>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(MdInline::Text(previous)) = out.last_mut() {
        previous.push_str(text);
    } else {
        out.push(MdInline::Text(text.to_string()));
    }
}

fn plain_inlines_text(inlines: &[MdInline]) -> String {
    let mut out = String::new();
    for inline in inlines {
        match inline {
            MdInline::Text(text) | MdInline::Code(text) | MdInline::Html(text) => {
                out.push_str(text)
            }
            MdInline::Strong(children)
            | MdInline::Emphasis(children)
            | MdInline::Strike(children) => out.push_str(&plain_inlines_text(children)),
            MdInline::Link { children, .. } => out.push_str(&plain_inlines_text(children)),
            MdInline::Image { alt, .. } => out.push_str(alt),
            MdInline::SoftBreak | MdInline::HardBreak => out.push('\n'),
            MdInline::TaskMarker(checked) => out.push_str(if *checked { "[x] " } else { "[ ] " }),
        }
    }
    out
}

struct MdParser<'e, 'a> {
    events: &'e [Event<'a>],
    pos: usize,
}

type MdResult<T> = Result<T, ()>;

impl<'e, 'a> MdParser<'e, 'a> {
    fn parse_blocks_until(
        &mut self,
        end: Option<TagEnd>,
        depth: usize,
    ) -> MdResult<Vec<MdBlock>> {
        if depth > MAX_MARKDOWN_DEPTH {
            return Err(());
        }
        let mut blocks = Vec::new();
        loop {
            if self.pos >= self.events.len() {
                if end.is_some() {
                    return Err(());
                }
                return Ok(blocks);
            }
            if let Event::End(tag_end) = &self.events[self.pos] {
                let tag_end = *tag_end;
                match end {
                    Some(wanted) if tag_end == wanted => {
                        self.pos += 1;
                        return Ok(blocks);
                    }
                    _ => return Err(()),
                }
            }
            let event = self.events[self.pos].clone();
            match event {
                Event::Start(Tag::Paragraph) => {
                    self.pos += 1;
                    let inlines =
                        self.parse_inlines(Some(TagEnd::Paragraph), false, depth + 1)?;
                    if !inlines.is_empty() {
                        blocks.push(MdBlock::Paragraph(inlines));
                    }
                }
                Event::Start(Tag::Heading { level, .. }) => {
                    self.pos += 1;
                    let inlines =
                        self.parse_inlines(Some(TagEnd::Heading(level)), false, depth + 1)?;
                    blocks.push(MdBlock::Heading {
                        level: heading_level_number(level),
                        inlines,
                    });
                }
                Event::Start(Tag::CodeBlock(kind)) => {
                    self.pos += 1;
                    let language = match kind {
                        CodeBlockKind::Indented => String::new(),
                        CodeBlockKind::Fenced(info) => {
                            bound_chat_field(info.as_ref().trim())
                        }
                    };
                    let mut code = String::new();
                    loop {
                        if self.pos >= self.events.len() {
                            return Err(());
                        }
                        match self.events[self.pos].clone() {
                            Event::End(TagEnd::CodeBlock) => {
                                self.pos += 1;
                                break;
                            }
                            Event::Text(text) => {
                                self.pos += 1;
                                code.push_str(text.as_ref());
                            }
                            _ => return Err(()),
                        }
                    }
                    blocks.push(MdBlock::CodeBlock { language, code });
                }
                Event::Start(Tag::BlockQuote(kind)) => {
                    self.pos += 1;
                    let children =
                        self.parse_blocks_until(Some(TagEnd::BlockQuote(kind)), depth + 1)?;
                    blocks.push(MdBlock::Quote(children));
                }
                Event::Start(Tag::HtmlBlock) => {
                    self.pos += 1;
                    let mut html = String::new();
                    loop {
                        if self.pos >= self.events.len() {
                            return Err(());
                        }
                        match self.events[self.pos].clone() {
                            Event::End(TagEnd::HtmlBlock) => {
                                self.pos += 1;
                                break;
                            }
                            Event::Html(text) | Event::Text(text) => {
                                self.pos += 1;
                                html.push_str(text.as_ref());
                            }
                            _ => return Err(()),
                        }
                    }
                    blocks.push(MdBlock::Html(html));
                }
                Event::Start(Tag::List(start)) => {
                    self.pos += 1;
                    let ordered = start.is_some();
                    let start_number = start.unwrap_or(1);
                    let mut items = Vec::new();
                    loop {
                        if self.pos >= self.events.len() {
                            return Err(());
                        }
                        match self.events[self.pos].clone() {
                            Event::End(TagEnd::List(end_ordered)) => {
                                self.pos += 1;
                                if end_ordered != ordered {
                                    return Err(());
                                }
                                break;
                            }
                            Event::Start(Tag::Item) => {
                                self.pos += 1;
                                let item =
                                    self.parse_blocks_until(Some(TagEnd::Item), depth + 1)?;
                                items.push(item);
                            }
                            _ => return Err(()),
                        }
                    }
                    blocks.push(MdBlock::List {
                        ordered,
                        start: start_number,
                        items,
                    });
                }
                Event::Start(Tag::Table(alignments)) => {
                    self.pos += 1;
                    let alignments = alignments.into_iter().map(map_alignment).collect();
                    let mut head = Vec::new();
                    let mut rows = Vec::new();
                    loop {
                        if self.pos >= self.events.len() {
                            return Err(());
                        }
                        match self.events[self.pos].clone() {
                            Event::End(TagEnd::Table) => {
                                self.pos += 1;
                                break;
                            }
                            Event::Start(Tag::TableHead) => {
                                self.pos += 1;
                                head = self.parse_table_cells(TagEnd::TableHead, depth + 1)?;
                            }
                            Event::Start(Tag::TableRow) => {
                                self.pos += 1;
                                rows.push(self.parse_table_cells(TagEnd::TableRow, depth + 1)?);
                            }
                            _ => return Err(()),
                        }
                    }
                    blocks.push(MdBlock::Table {
                        alignments,
                        head,
                        rows,
                    });
                }
                Event::Rule => {
                    self.pos += 1;
                    blocks.push(MdBlock::Rule);
                }
                Event::Html(html) => {
                    self.pos += 1;
                    blocks.push(MdBlock::Html(html.into_string()));
                }
                other if is_inline_event(&other) => {
                    let start = self.pos;
                    let inlines = self.parse_inlines(None, true, depth + 1)?;
                    if self.pos == start {
                        return Err(());
                    }
                    if !inlines.is_empty() {
                        blocks.push(MdBlock::Paragraph(inlines));
                    }
                }
                _ => return Err(()),
            }
        }
    }

    fn parse_table_cells(&mut self, end: TagEnd, depth: usize) -> MdResult<Vec<Vec<MdInline>>> {
        if depth > MAX_MARKDOWN_DEPTH {
            return Err(());
        }
        let mut cells = Vec::new();
        loop {
            if self.pos >= self.events.len() {
                return Err(());
            }
            match self.events[self.pos].clone() {
                Event::End(tag_end) if tag_end == end => {
                    self.pos += 1;
                    return Ok(cells);
                }
                Event::Start(Tag::TableCell) => {
                    self.pos += 1;
                    let inlines =
                        self.parse_inlines(Some(TagEnd::TableCell), false, depth + 1)?;
                    cells.push(inlines);
                }
                // Defensive: older pulldown-cmark tables wrap header cells in
                // a TableRow inside TableHead.
                Event::Start(Tag::TableRow) if end == TagEnd::TableHead => {
                    self.pos += 1;
                    let row = self.parse_table_cells(TagEnd::TableRow, depth + 1)?;
                    cells.extend(row);
                }
                _ => return Err(()),
            }
        }
    }

    fn parse_inlines(
        &mut self,
        expected_end: Option<TagEnd>,
        stop_at_block: bool,
        depth: usize,
    ) -> MdResult<Vec<MdInline>> {
        if depth > MAX_MARKDOWN_DEPTH {
            return Err(());
        }
        let mut inlines = Vec::new();
        loop {
            if self.pos >= self.events.len() {
                return if expected_end.is_none() {
                    Ok(inlines)
                } else {
                    Err(())
                };
            }
            if let Event::End(tag_end) = &self.events[self.pos] {
                let tag_end = *tag_end;
                return match expected_end {
                    Some(wanted) if tag_end == wanted => {
                        self.pos += 1;
                        Ok(inlines)
                    }
                    Some(_) => Err(()),
                    None => Ok(inlines),
                };
            }
            if stop_at_block && is_block_start(&self.events[self.pos]) {
                return Ok(inlines);
            }
            let event = self.events[self.pos].clone();
            match event {
                Event::Text(text) => {
                    self.pos += 1;
                    push_md_text(&mut inlines, text.as_ref());
                }
                Event::Code(code) => {
                    self.pos += 1;
                    inlines.push(MdInline::Code(code.into_string()));
                }
                Event::InlineMath(text) | Event::DisplayMath(text) => {
                    self.pos += 1;
                    push_md_text(&mut inlines, text.as_ref());
                }
                Event::Html(html) | Event::InlineHtml(html) => {
                    self.pos += 1;
                    inlines.push(MdInline::Html(html.into_string()));
                }
                Event::FootnoteReference(reference) => {
                    self.pos += 1;
                    push_md_text(&mut inlines, &format!("[^{reference}]"));
                }
                Event::SoftBreak => {
                    self.pos += 1;
                    inlines.push(MdInline::SoftBreak);
                }
                Event::HardBreak => {
                    self.pos += 1;
                    inlines.push(MdInline::HardBreak);
                }
                Event::TaskListMarker(checked) => {
                    self.pos += 1;
                    inlines.push(MdInline::TaskMarker(checked));
                }
                Event::Start(Tag::Emphasis) => {
                    self.pos += 1;
                    let children =
                        self.parse_inlines(Some(TagEnd::Emphasis), false, depth + 1)?;
                    inlines.push(MdInline::Emphasis(children));
                }
                Event::Start(Tag::Strong) => {
                    self.pos += 1;
                    let children =
                        self.parse_inlines(Some(TagEnd::Strong), false, depth + 1)?;
                    inlines.push(MdInline::Strong(children));
                }
                Event::Start(Tag::Strikethrough) => {
                    self.pos += 1;
                    let children =
                        self.parse_inlines(Some(TagEnd::Strikethrough), false, depth + 1)?;
                    inlines.push(MdInline::Strike(children));
                }
                Event::Start(Tag::Superscript) => {
                    self.pos += 1;
                    let children =
                        self.parse_inlines(Some(TagEnd::Superscript), false, depth + 1)?;
                    inlines.push(MdInline::Strong(children));
                }
                Event::Start(Tag::Subscript) => {
                    self.pos += 1;
                    let children =
                        self.parse_inlines(Some(TagEnd::Subscript), false, depth + 1)?;
                    inlines.push(MdInline::Emphasis(children));
                }
                Event::Start(Tag::Link {
                    dest_url, title, ..
                }) => {
                    self.pos += 1;
                    let children = self.parse_inlines(Some(TagEnd::Link), false, depth + 1)?;
                    inlines.push(MdInline::Link {
                        href: bound_chat_field(dest_url.as_ref()),
                        title: bound_chat_field(title.as_ref()),
                        children,
                    });
                }
                Event::Start(Tag::Image {
                    dest_url, title, ..
                }) => {
                    self.pos += 1;
                    let alt_inlines =
                        self.parse_inlines(Some(TagEnd::Image), false, depth + 1)?;
                    inlines.push(MdInline::Image {
                        src: bound_chat_field(dest_url.as_ref()),
                        title: bound_chat_field(title.as_ref()),
                        alt: bound_chat_field(&plain_inlines_text(&alt_inlines)),
                    });
                }
                _ => return Err(()),
            }
        }
    }
}

fn parse_markdown(text: &str) -> MarkdownDoc {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut events = Vec::new();
    for event in Parser::new_ext(text, options) {
        if events.len() >= MAX_MARKDOWN_EVENTS {
            return MarkdownDoc::plain(text);
        }
        events.push(event);
    }
    let mut parser = MdParser {
        events: &events,
        pos: 0,
    };
    match parser.parse_blocks_until(None, 0) {
        Ok(blocks) if parser.pos == events.len() => MarkdownDoc { blocks },
        _ => MarkdownDoc::plain(text),
    }
}

pub(super) fn bound_chat_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    const MARKER: &str = "… [truncated]";
    let mut end = max_bytes.saturating_sub(MARKER.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + MARKER.len());
    out.push_str(&text[..end]);
    out.push_str(MARKER);
    out
}

fn bound_chat_text(text: &str) -> String {
    bound_chat_bytes(text, MAX_CHAT_PART_TEXT_BYTES)
}

fn bound_chat_field(text: &str) -> String {
    bound_chat_bytes(text, MAX_CHAT_FIELD_BYTES)
}

fn bound_chat_field_opt(text: Option<String>) -> Option<String> {
    text.map(|value| bound_chat_field(&value))
}

fn bound_chat_args(args: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    let mut kept = Vec::new();
    let mut bytes = 0usize;
    for arg in args.into_iter().take(MAX_CHAT_ARGS) {
        let len = serde_json::to_string(&arg)
            .map(|text| text.len())
            .unwrap_or(usize::MAX);
        if bytes.saturating_add(len) > MAX_CHAT_ARGS_BYTES {
            break;
        }
        bytes = bytes.saturating_add(len);
        kept.push(arg);
    }
    kept
}

pub(super) fn push_bounded_chat_input(input: &mut String, text: &str) {
    if text.is_empty() {
        return;
    }
    if input.len() >= MAX_CHAT_INPUT_BYTES {
        return;
    }
    let mut room = (MAX_CHAT_INPUT_BYTES - input.len()).min(text.len());
    while room > 0 && !text.is_char_boundary(room) {
        room -= 1;
    }
    input.push_str(&text[..room]);
}

fn append_bounded_chat_text(target: &mut String, text: &str) {
    if target.len() >= MAX_CHAT_PART_TEXT_BYTES {
        return;
    }
    if target.len() + text.len() <= MAX_CHAT_PART_TEXT_BYTES {
        target.push_str(text);
        return;
    }
    const MARKER: &str = "… [truncated]";
    let mut end = (MAX_CHAT_PART_TEXT_BYTES - target.len()).min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    // Leave room for the marker by trimming the existing tail if necessary.
    target.push_str(&text[..end]);
    if target.len() + MARKER.len() > MAX_CHAT_PART_TEXT_BYTES {
        let mut keep = MAX_CHAT_PART_TEXT_BYTES.saturating_sub(MARKER.len());
        while keep > 0 && !target.is_char_boundary(keep) {
            keep -= 1;
        }
        target.truncate(keep);
    }
    target.push_str(MARKER);
}

fn push_bounded_history_query(target: &mut String, text: &str) {
    if target.len() + text.len() > MAX_HISTORY_QUERY_BYTES {
        return;
    }
    target.push_str(text);
}

fn push_chat_message(queue: &mut Vec<ChatMessage>, msg: ChatMessage) {
    if queue.len() >= MAX_CHAT_MESSAGES {
        let drop = queue.len() + 1 - MAX_CHAT_MESSAGES;
        queue.drain(..drop);
    }
    queue.push(msg);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatRole {
    User,
    Assistant,
}

/// Lifecycle of a typed `textEdit` / `workspaceEdit` chat part. Only
/// `Pending` cards can be applied or rejected; a chat-level cancel or error
/// moves still-pending parts to `Cancelled` / `Failed` without overwriting a
/// decision the user already made.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChatEditStatus {
    #[default]
    Pending,
    Applied,
    Rejected,
    Failed,
    Cancelled,
}

impl ChatEditStatus {
    pub fn label(self) -> &'static str {
        match self {
            ChatEditStatus::Pending => "Pending",
            ChatEditStatus::Applied => "Applied",
            ChatEditStatus::Rejected => "Rejected",
            ChatEditStatus::Failed => "Failed",
            ChatEditStatus::Cancelled => "Cancelled",
        }
    }

    fn css_class(self) -> &'static str {
        match self {
            ChatEditStatus::Pending => "pending",
            ChatEditStatus::Applied => "applied",
            ChatEditStatus::Rejected => "rejected",
            ChatEditStatus::Failed => "failed",
            ChatEditStatus::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Default)]
pub struct ChatPart {
    pub kind: String,
    pub text: String,
    pub uri: Option<String>,
    pub language: Option<String>,
    pub command: Option<String>,
    pub args: Vec<serde_json::Value>,
    pub is_done: bool,
    pub edits: Vec<ExtWorkspaceTextEdit>,
    pub file_operations: Vec<ExtFileOperation>,
    pub edit_status: ChatEditStatus,
    pub edit_error: Option<String>,
    /// Open-document versions captured when an edit part is received, so a
    /// later Apply can detect stale edits before mutating anything.
    pub base_versions: Vec<(PathBuf, u64)>,
    /// Open-document instance identities captured alongside `base_versions`,
    /// distinguishing a closed-and-reopened document with the same version.
    pub(super) base_instances: Vec<(PathBuf, u64)>,
    /// Workbench-scoped id used to find this part across active/non-active
    /// sessions and inline chat without depending on a request id.
    pub(super) edit_id: Option<u64>,
    markdown: Option<Arc<MarkdownDoc>>,
}

impl std::fmt::Debug for ChatPart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatPart")
            .field("kind", &self.kind)
            .field("text", &self.text)
            .field("uri", &self.uri)
            .field("language", &self.language)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("is_done", &self.is_done)
            .field("edits", &self.edits)
            .field("file_operations", &self.file_operations)
            .field("edit_status", &self.edit_status)
            .field("edit_error", &self.edit_error)
            .field("base_versions", &self.base_versions)
            .field("base_instances", &self.base_instances)
            .field("edit_id", &self.edit_id)
            .field("markdown_cached", &self.markdown.is_some())
            .finish()
    }
}

impl ChatPart {
    /// Construct a part outside this module without exposing the markdown
    /// cache. Used by the `--state chat` demo and tests.
    pub(crate) fn from_text(kind: &str, text: &str) -> Self {
        ChatPart {
            kind: bound_chat_field(kind),
            text: bound_chat_text(text),
            ..Default::default()
        }
    }

    /// Append streaming markdown text within the part bound and invalidate
    /// the cached AST only when the text actually grew.
    pub(super) fn append_markdown(&mut self, text: &str) {
        let before = self.text.len();
        append_bounded_chat_text(&mut self.text, text);
        if self.text.len() != before {
            self.markdown = None;
        }
    }

    /// Parse markdown lazily once per part and reuse the AST across frames.
    /// Mutating the part invalidates the cached AST.
    fn markdown_doc(&mut self) -> Arc<MarkdownDoc> {
        if self.markdown.is_none() {
            self.markdown = Some(Arc::new(parse_markdown(&self.text)));
        }
        self.markdown
            .as_ref()
            .expect("markdown cache populated")
            .clone()
    }
}

impl From<ExtChatPart> for ChatPart {
    fn from(part: ExtChatPart) -> Self {
        ChatPart {
            kind: bound_chat_field(&part.kind),
            text: bound_chat_text(&part.text),
            uri: bound_chat_field_opt(part.uri),
            language: bound_chat_field_opt(part.language),
            command: bound_chat_field_opt(part.command),
            args: bound_chat_args(part.args),
            is_done: part.is_done,
            edits: part.edits,
            file_operations: part.file_operations,
            edit_status: ChatEditStatus::Pending,
            edit_error: None,
            base_versions: Vec::new(),
            base_instances: Vec::new(),
            edit_id: None,
            markdown: None,
        }
    }
}

pub(super) fn is_chat_edit_kind(kind: &str) -> bool {
    matches!(kind, "textEdit" | "workspaceEdit")
}

/// Mirrors the wire parser's file-target policy so a part delivered directly
/// to the workbench cannot smuggle a virtual/remote/relative textEdit URI.
fn chat_edit_uri_within_bounds(uri: &str) -> bool {
    if uri.is_empty() || uri.len() > MAX_CHAT_PART_EDIT_URI_BYTES || uri.contains('\0') {
        return false;
    }
    if let Some(colon) = uri.find(':') {
        let scheme = &uri[..colon];
        let looks_like_scheme = !scheme.is_empty()
            && scheme.as_bytes()[0].is_ascii_alphabetic()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        if looks_like_scheme {
            if !scheme.eq_ignore_ascii_case("file") {
                return false;
            }
            let rest = &uri[colon + 1..];
            return (rest.starts_with("//") || rest.starts_with('/'))
                && !rest.trim_start_matches('/').is_empty();
        }
    }
    Path::new(uri).is_absolute()
}

fn chat_edit_path_within_bounds(path: &Path) -> bool {
    let text = path.to_string_lossy();
    !text.is_empty()
        && text.len() <= MAX_CHAT_PART_PATH_BYTES
        && !text.contains('\0')
        && path.is_absolute()
}

fn chat_edit_range_within_bounds(start: ExtPosition, end: ExtPosition) -> bool {
    (start.line, start.character) <= (end.line, end.character)
}

/// Workbench-side boundary validation for received chat parts. Oversized,
/// malformed, or payload-carrying non-edit parts are dropped whole; edits are
/// never truncated. Valid edit parts with no payload (including `isDone`
/// markers) are skipped so they cannot produce an empty edit card.
pub(super) fn validated_chat_part(part: ExtChatPart) -> Option<ChatPart> {
    if part.edits.len() > MAX_CHAT_PART_EDITS
        || part.file_operations.len() > MAX_CHAT_PART_FILE_OPS
    {
        return None;
    }
    let is_edit_kind = is_chat_edit_kind(&part.kind);
    if !is_edit_kind {
        if !part.edits.is_empty() || !part.file_operations.is_empty() {
            return None;
        }
    } else {
        // Any present edit URI must be a bounded file target. textEdit also
        // requires one; workspaceEdit may omit it, but must never silently
        // truncate or accept a non-file URI.
        match part.uri.as_deref() {
            Some(uri) => {
                if !chat_edit_uri_within_bounds(uri) {
                    return None;
                }
            }
            None if part.kind == "textEdit" => return None,
            None => {}
        }
        let mut text_bytes = 0usize;
        for edit in &part.edits {
            if !chat_edit_path_within_bounds(&edit.path)
                || !chat_edit_range_within_bounds(edit.start, edit.end)
            {
                return None;
            }
            text_bytes = text_bytes.saturating_add(edit.text.len());
            if text_bytes > MAX_CHAT_PART_EDIT_TEXT_BYTES {
                return None;
            }
        }
        for operation in &part.file_operations {
            let valid = match operation {
                ExtFileOperation::Create { path, .. }
                | ExtFileOperation::Delete { path, .. } => {
                    chat_edit_path_within_bounds(path)
                }
                ExtFileOperation::Rename {
                    old_path, new_path, ..
                } => {
                    chat_edit_path_within_bounds(old_path)
                        && chat_edit_path_within_bounds(new_path)
                }
            };
            if !valid {
                return None;
            }
        }
        if part.edits.is_empty() && part.file_operations.is_empty() {
            return None;
        }
    }
    Some(ChatPart::from(part))
}

pub(super) fn transition_pending_chat_edits(
    parts: &mut [ChatPart],
    target: ChatEditStatus,
    error: Option<&str>,
) {
    for part in parts {
        if !is_chat_edit_kind(&part.kind) || part.edit_status != ChatEditStatus::Pending {
            continue;
        }
        part.edit_status = target;
        match target {
            ChatEditStatus::Failed => {
                if let Some(error) = error {
                    part.edit_error = Some(bound_chat_bytes(error, MAX_CHAT_ERROR_BYTES));
                }
            }
            ChatEditStatus::Cancelled => {
                part.edit_error = None;
            }
            _ => {}
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ChatFollowup {
    pub prompt: String,
    pub title: String,
    pub participant: Option<String>,
    pub command: Option<String>,
}

impl From<ExtChatFollowup> for ChatFollowup {
    fn from(item: ExtChatFollowup) -> Self {
        ChatFollowup {
            prompt: bound_chat_text(&item.prompt),
            title: bound_chat_field(&item.title),
            participant: bound_chat_field_opt(item.participant),
            command: bound_chat_field_opt(item.command),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub participant: Option<String>,
    pub command: Option<String>,
    pub parts: Vec<ChatPart>,
    pub pending: bool,
    pub request_id: Option<i64>,
    pub error: Option<String>,
    pub followups: Vec<ChatFollowup>,
}

impl ChatMessage {
    fn user(prompt: &str, command: Option<String>) -> ChatMessage {
        ChatMessage {
            role: ChatRole::User,
            participant: None,
            command: bound_chat_field_opt(command),
            parts: vec![ChatPart {
                kind: "markdown".to_string(),
                text: bound_chat_text(prompt),
                ..Default::default()
            }],
            pending: false,
            request_id: None,
            error: None,
            followups: Vec::new(),
        }
    }

    fn assistant(participant: String, command: Option<String>, request_id: i64) -> ChatMessage {
        ChatMessage {
            role: ChatRole::Assistant,
            participant: Some(bound_chat_field(&participant)),
            command: bound_chat_field_opt(command),
            parts: Vec::new(),
            pending: true,
            request_id: Some(request_id),
            error: None,
            followups: Vec::new(),
        }
    }
}

/// One selectable chat participant contributed by an enabled extension.
#[derive(Clone, Debug)]
pub struct ChatParticipantEntry {
    pub id: String,
    pub name: String,
    pub full_name: String,
    pub description: String,
    pub extension: Option<String>,
    pub extension_name: String,
    pub commands: Vec<String>,
    pub is_default: bool,
    pub locations: Vec<String>,
    pub modes: Vec<String>,
}

impl ChatParticipantEntry {
    /// VS Code defaults a participant with no `locations` to the chat panel;
    /// unknown raw locations also map to the panel.
    pub fn supports_location(&self, location: &str) -> bool {
        if self.locations.is_empty() {
            return location.eq_ignore_ascii_case("panel");
        }
        self.locations.iter().any(|raw| {
            let normalized = match raw.trim().to_ascii_lowercase().as_str() {
                "editor" => "editor",
                "terminal" => "terminal",
                "notebook" => "notebook",
                _ => "panel",
            };
            normalized.eq_ignore_ascii_case(location)
        })
    }

    /// Explicit `modes` restrict the participant to those chat modes.
    /// Without `modes`, default participants answer in Ask mode while other
    /// participants are available in every mode.
    pub fn supports_mode(&self, mode: ChatMode) -> bool {
        if self.modes.is_empty() {
            return !self.is_default || mode == ChatMode::Ask;
        }
        self.modes.iter().any(|raw| {
            let raw = raw.trim();
            raw.eq_ignore_ascii_case(mode.key())
                || (mode == ChatMode::Edit && raw.eq_ignore_ascii_case("editing"))
        })
    }
}

fn chat_participant_dedupe_key(participant: &ChatParticipantEntry) -> (String, String) {
    (
        participant
            .extension
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase(),
        participant.name.to_ascii_lowercase(),
    )
}

fn chat_participant_group_key(participant: &ChatParticipantEntry) -> String {
    if let Some(extension) = participant
        .extension
        .as_deref()
        .filter(|extension| !extension.is_empty())
    {
        extension.to_ascii_lowercase()
    } else {
        participant.extension_name.to_ascii_lowercase()
    }
}

fn chat_participant_group_name(participant: &ChatParticipantEntry) -> String {
    if !participant.extension_name.is_empty() {
        participant.extension_name.clone()
    } else if let Some(extension) = participant.extension.as_deref() {
        extension.to_string()
    } else {
        "Extensions".to_string()
    }
}

fn chat_participant_variant(participant: &ChatParticipantEntry) -> String {
    if let Some(extension) = participant
        .extension
        .as_deref()
        .filter(|extension| !extension.is_empty())
    {
        let prefix = format!("{extension}.");
        if let Some(rest) = participant.id.strip_prefix(&prefix) {
            if !rest.is_empty() {
                return rest.to_string();
            }
        }
    }
    participant.id.clone()
}

fn chat_participant_is_copilot(participant: &ChatParticipantEntry) -> bool {
    let lower = |value: &str| value.to_ascii_lowercase().contains("copilot");
    lower(&participant.id)
        || lower(&participant.name)
        || lower(&participant.extension_name)
        || participant
            .extension
            .as_deref()
            .is_some_and(lower)
}

/// Pick the default participant: prefer GitHub Copilot's primary
/// `github.copilot.default` contribution, then other copilot entries, then
/// the first available participant.
fn chat_default_participant_id(participants: &[ChatParticipantEntry]) -> String {
    let Some(first) = participants.first() else {
        return String::new();
    };
    if let Some(participant) = participants
        .iter()
        .find(|participant| participant.id.eq_ignore_ascii_case("github.copilot.default"))
    {
        return participant.id.clone();
    }
    if let Some(participant) = participants
        .iter()
        .find(|participant| participant.is_default && participant.supports_mode(ChatMode::Ask))
    {
        return participant.id.clone();
    }
    if let Some(participant) = participants.iter().find(|participant| {
        chat_participant_is_copilot(participant)
            && participant.id.to_ascii_lowercase().ends_with(".default")
    }) {
        return participant.id.clone();
    }
    if let Some(participant) = participants.iter().find(|participant| {
        chat_participant_is_copilot(participant)
            && participant.name.eq_ignore_ascii_case("copilot")
    }) {
        return participant.id.clone();
    }
    if let Some(participant) = participants
        .iter()
        .find(|participant| participant.id.to_ascii_lowercase().ends_with(".copilot"))
    {
        return participant.id.clone();
    }
    if let Some(participant) = participants.iter().find(|participant| {
        participant
            .extension
            .as_deref()
            .is_some_and(|extension| extension.to_ascii_lowercase().contains("copilot"))
            || participant
                .extension_name
                .to_ascii_lowercase()
                .contains("copilot")
    }) {
        return participant.id.clone();
    }
    if let Some(participant) = participants
        .iter()
        .find(|participant| chat_participant_is_copilot(participant))
    {
        return participant.id.clone();
    }
    first.id.clone()
}

/// First occurrence of each (extension, participant name) pair. Duplicate
/// variants stay selectable in the full menu but do not crowd the toolbar.
fn chat_primary_participant_indices(participants: &[ChatParticipantEntry]) -> Vec<usize> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (index, participant) in participants.iter().enumerate() {
        if seen.insert(chat_participant_dedupe_key(participant)) {
            out.push(index);
        }
    }
    out
}

/// Group participant indices by extension in first-seen order.
fn chat_participant_groups(
    participants: &[ChatParticipantEntry],
) -> Vec<(String, String, Vec<usize>)> {
    let mut groups: Vec<(String, String, Vec<usize>)> = Vec::new();
    for (index, participant) in participants.iter().enumerate() {
        let key = chat_participant_group_key(participant);
        if let Some((_, _, indices)) = groups.iter_mut().find(|(group_key, _, _)| *group_key == key)
        {
            indices.push(index);
        } else {
            groups.push((
                key,
                chat_participant_group_name(participant),
                vec![index],
            ));
        }
    }
    groups
}

fn chat_participant_glyph(participant: &ChatParticipantEntry) -> &'static str {
    if chat_participant_is_copilot(participant) {
        ICON_COPILOT
    } else {
        ICON_SPARKLE
    }
}

/// Chat interaction mode shown in the composer; maps onto Copilot's
/// Ask/Edit/Agent participants when they are installed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatMode {
    Ask,
    Edit,
    Agent,
}

impl ChatMode {
    pub const ALL: [ChatMode; 3] = [ChatMode::Ask, ChatMode::Edit, ChatMode::Agent];

    pub fn label(self) -> &'static str {
        match self {
            ChatMode::Ask => "Ask",
            ChatMode::Edit => "Edit",
            ChatMode::Agent => "Agent",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            ChatMode::Ask => "ask",
            ChatMode::Edit => "edit",
            ChatMode::Agent => "agent",
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            ChatMode::Ask => "Ask Copilot",
            ChatMode::Edit => "Describe what to edit",
            ChatMode::Agent => "Describe what to build",
        }
    }
}

/// Parked conversation in the chat history. The active conversation lives in
/// the workbench's flat chat fields; switching sessions swaps it in and out.
#[derive(Clone, Debug)]
pub struct ChatSession {
    pub id: u64,
    pub title: String,
    pub messages: Vec<ChatMessage>,
    pub participant: Option<String>,
    pub mode: ChatMode,
    pub model: String,
    pub active_request: Option<i64>,
    pub input: String,
}

/// A file or selection attached to the current chat request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatContextItem {
    pub label: String,
    pub detail: String,
}

fn chat_mode_from_participant(id: &str) -> ChatMode {
    let lower = id.to_ascii_lowercase();
    if lower.contains("editsagent") || lower.contains("agent") {
        ChatMode::Agent
    } else if lower.contains("editingsession") {
        ChatMode::Edit
    } else {
        ChatMode::Ask
    }
}

fn chat_mode_from_name(name: &str) -> Option<ChatMode> {
    match name.trim().to_ascii_lowercase().as_str() {
        "ask" => Some(ChatMode::Ask),
        "edit" | "editing" => Some(ChatMode::Edit),
        "agent" => Some(ChatMode::Agent),
        _ => None,
    }
}

fn chat_participant_for_mode(
    mode: ChatMode,
    participants: &[ChatParticipantEntry],
) -> Option<String> {
    let find = |pred: &dyn Fn(&str) -> bool| {
        participants
            .iter()
            .find(|p| pred(&p.id.to_ascii_lowercase()))
            .map(|p| p.id.clone())
    };
    let by_mode = || {
        participants
            .iter()
            .find(|participant| participant.supports_mode(mode))
            .map(|participant| participant.id.clone())
    };
    match mode {
        ChatMode::Ask => find(&|id| id == "github.copilot.default")
            .or_else(|| find(&|id| id.ends_with(".default")))
            .or_else(by_mode),
        ChatMode::Edit => find(&|id| id == "github.copilot.editingsession2")
            .or_else(|| find(&|id| id == "github.copilot.editingsession"))
            .or_else(|| find(&|id| id.contains("editingsession")))
            .or_else(by_mode),
        ChatMode::Agent => find(&|id| id == "github.copilot.editsagent")
            .or_else(|| find(&|id| id.contains("editsagent")))
            .or_else(by_mode),
    }
}

/// Mode implied by a participant's declared `modes`, falling back to the
/// Copilot participant id convention.
fn chat_mode_for_participant(participant: &ChatParticipantEntry) -> ChatMode {
    for mode in ChatMode::ALL {
        if participant
            .modes
            .iter()
            .any(|raw| raw.trim().eq_ignore_ascii_case(mode.key()))
        {
            return mode;
        }
    }
    chat_mode_from_participant(&participant.id)
}

fn chat_session_title_from_messages(messages: &[ChatMessage]) -> String {
    let Some(user) = messages.iter().find(|m| m.role == ChatRole::User) else {
        return "New Chat".to_string();
    };
    let text = user
        .parts
        .iter()
        .map(|part| part.text.as_str())
        .find(|text| !text.trim().is_empty())
        .unwrap_or("");
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return "New Chat".to_string();
    }
    let mut title = String::new();
    let mut count = 0usize;
    for ch in collapsed.chars() {
        if count >= MAX_CHAT_TITLE_CHARS {
            title.push('…');
            break;
        }
        title.push(ch);
        count += 1;
    }
    title
}

fn render_chat_toolbar(
    prefix: &str,
    participants: &[ChatParticipantEntry],
    selected_index: Option<usize>,
    selected_id: &str,
    menu_open: bool,
    cx: &mut Context<Workbench>,
) -> Div {
    let mut quick: Vec<usize> = Vec::new();
    if let Some(index) = selected_index {
        quick.push(index);
    }
    for index in chat_primary_participant_indices(participants) {
        if quick.len() >= 5 {
            break;
        }
        if !quick.contains(&index) {
            quick.push(index);
        }
    }
    if quick.is_empty() {
        if let Some(index) = chat_primary_participant_indices(participants).first().copied() {
            quick.push(index);
        }
    }

    let mut list = div().class("chat-participants-list");
    for index in quick {
        let Some(participant) = participants.get(index) else {
            continue;
        };
        let active = participant.id == selected_id;
        let label = if participant.name.is_empty() {
            participant.id.clone()
        } else {
            participant.name.clone()
        };
        let title = if participant.description.trim().is_empty() {
            participant.full_name.clone()
        } else {
            participant.description.clone()
        };
        let id = participant.id.clone();
        let mode = chat_mode_for_participant(participant);
        let glyph = chat_participant_glyph(participant);
        let class = if active {
            "chat-participant-chip active"
        } else {
            "chat-participant-chip"
        };
        let mut chip = div()
            .id(format!("{prefix}chat-participant-{index}"))
            .class(class)
            .title(title)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.chat_mode = mode;
                    this.chat_participant = Some(id.clone());
                    this.chat_participant_menu_open = false;
                    this.focus = FocusArea::Chat;
                    cx.notify();
                }),
            )
            .child(icons::icon(glyph).class("chat-chip-glyph"))
            .child(span().class("chat-chip-name").child(format!("@{label}")));
        if active {
            chip = chip.child(icons::icon(icons::CHECK).class("chat-chip-check"));
        }
        list = list.child(chip);
    }

    let all_class = if menu_open {
        "chat-participants-all open"
    } else {
        "chat-participants-all"
    };
    let all = div()
        .id(format!("{prefix}chat-participants-all"))
        .class(all_class)
        .title("Show all chat participants")
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.chat_participant_menu_open = !this.chat_participant_menu_open;
                this.focus = FocusArea::Chat;
                cx.notify();
            }),
        )
        .child(icons::icon(ICON_LIST_UNORDERED).class("chat-all-icon"))
        .child(span().class("chat-all-label").child("All"))
        .child(
            span()
                .class("chat-count")
                .child(participants.len().to_string()),
        );

    div()
        .id(format!("{prefix}chat-participants"))
        .class("chat-participants")
        .child(list)
        .child(all)
}

fn render_chat_participant_menu(
    prefix: &str,
    participants: &[ChatParticipantEntry],
    _selected_id: &str,
    selected_index: Option<usize>,
    cx: &mut Context<Workbench>,
) -> Div {
    let groups = chat_participant_groups(participants);
    let count_label = if participants.len() == 1 {
        "1 participant".to_string()
    } else {
        format!("{} participants", participants.len())
    };
    let mut inner = div()
        .class("chat-menu-inner")
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|_, _, _, cx| {
                cx.stop_propagation();
            }),
        )
        .child(
            div()
                .class("chat-menu-header")
                .child(
                    div()
                        .class("chat-menu-title-wrap")
                        .child(div().class("chat-menu-title").child("Choose a participant"))
                        .child(
                            div()
                                .class("chat-menu-subtitle")
                                .child(format!("Grouped by extension · {count_label}")),
                        ),
                )
                .child(
                    div()
                        .id(format!("{prefix}chat-menu-close"))
                        .class("chat-menu-close")
                        .title("Close")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.chat_participant_menu_open = false;
                                cx.notify();
                            }),
                        )
                        .child(icons::icon(icons::CLOSE)),
                ),
        );

    let mut groups_el = div().class("chat-menu-groups");
    for (_, group_name, indices) in groups {
        let mut name_counts: HashMap<String, usize> = HashMap::new();
        for &index in &indices {
            if let Some(participant) = participants.get(index) {
                *name_counts
                    .entry(participant.name.to_ascii_lowercase())
                    .or_insert(0) += 1;
            }
        }
        let mut group = div()
            .class("chat-menu-group")
            .child(
                div()
                    .class("chat-menu-group-header")
                    .child(span().class("chat-menu-group-name").child(group_name))
                    .child(
                        span()
                            .class("chat-menu-group-count")
                            .child(indices.len().to_string()),
                    ),
            );
        for index in indices {
            let Some(participant) = participants.get(index) else {
                continue;
            };
            let active = selected_index == Some(index);
            let class = if active {
                "chat-menu-participant active"
            } else {
                "chat-menu-participant"
            };
            let name = if participant.name.is_empty() {
                participant.id.clone()
            } else {
                participant.name.clone()
            };
            let full_name = if participant.full_name.is_empty() {
                name.clone()
            } else {
                participant.full_name.clone()
            };
            let show_variant = name_counts
                .get(&participant.name.to_ascii_lowercase())
                .copied()
                .unwrap_or(0)
                > 1;
            let variant = chat_participant_variant(participant);
            let glyph = chat_participant_glyph(participant);
            let id = participant.id.clone();
            let mode = chat_mode_for_participant(participant);

            let mut top = div()
                .class("chat-menu-row-top")
                .child(span().class("chat-menu-row-name").child(full_name.clone()))
                .child(
                    span()
                        .class("chat-menu-row-handle")
                        .child(format!("@{name}")),
                );
            if show_variant {
                top = top.child(span().class("chat-menu-row-variant").child(variant));
            }
            let mut main = div().class("chat-menu-row-main").child(top);
            if !participant.description.trim().is_empty() {
                main = main.child(
                    div()
                        .class("chat-menu-row-desc")
                        .child(participant.description.clone()),
                );
            }
            let mut row = div()
                .id(format!("{prefix}chat-menu-participant-{index}"))
                .class(class)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.chat_mode = mode;
                        this.chat_participant = Some(id.clone());
                        this.chat_participant_menu_open = false;
                        this.focus = FocusArea::Chat;
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .class("chat-menu-glyph-wrap")
                        .child(icons::icon(glyph).class("chat-menu-glyph")),
                )
                .child(main);
            if active {
                row = row.child(
                    div()
                        .class("chat-menu-check")
                        .child(icons::icon(icons::CHECK)),
                );
            }
            group = group.child(row);
        }
        groups_el = groups_el.child(group);
    }
    inner = inner
        .child(groups_el)
        .child(
            div()
                .class("chat-menu-footer")
                .child("Select a participant to chat with them · Esc closes this menu"),
        );

    div()
        .class("chat-menu-overlay")
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.chat_participant_menu_open = false;
                cx.notify();
            }),
        )
        .child(inner)
}

fn render_chat_welcome(
    prefix: &str,
    participant: &ChatParticipantEntry,
    cx: &mut Context<Workbench>,
) -> Div {
    let name = if participant.name.is_empty() {
        participant.id.clone()
    } else {
        participant.name.clone()
    };
    let full_name = if participant.full_name.is_empty() {
        name.clone()
    } else {
        participant.full_name.clone()
    };
    let glyph = chat_participant_glyph(participant);
    let kicker = if participant.extension_name.is_empty()
        || participant.extension_name == "Extensions"
    {
        "Chat participant".to_string()
    } else {
        format!("{} · Chat participant", participant.extension_name)
    };
    let description = if participant.description.trim().is_empty() {
        format!(
            "Ask @{name} about your code, explore an idea, or choose a command to get started."
        )
    } else {
        participant.description.clone()
    };

    let mut card = div()
        .class("chat-welcome")
        .child(div().class("chat-welcome-badge").child(icons::icon(glyph)))
        .child(div().class("chat-welcome-kicker").child(kicker))
        .child(
            div()
                .class("chat-welcome-title")
                .child(if prefix.is_empty() {
                    "What can I help you with?".to_string()
                } else {
                    format!("Chat with {full_name}")
                }),
        )
        .child(div().class("chat-welcome-handle").child(format!("@{name}")))
        .child(div().class("chat-welcome-desc").child(description));

    let commands: Vec<String> = participant
        .commands
        .iter()
        .map(|command| command.trim().to_string())
        .filter(|command| !command.is_empty())
        .take(8)
        .collect();
    if !commands.is_empty() {
        card = card.child(
            div()
                .class("chat-welcome-section-label")
                .child("Commands"),
        );
        let mut chips = div().class("chat-welcome-chips");
        for (index, command) in commands.into_iter().enumerate() {
            let draft = bound_chat_bytes(&format!("/{command} "), MAX_CHAT_INPUT_BYTES);
            chips = chips.child(
                div()
                    .id(format!("{prefix}chat-welcome-command-{index}"))
                    .class("chat-command-chip")
                    .title(format!("Fill the composer with /{command}"))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.chat_input = draft.clone();
                            this.chat_participant_menu_open = false;
                            this.chat_mode_menu_open = false;
                            this.chat_model_menu_open = false;
                            this.focus = FocusArea::Chat;
                            cx.notify();
                        }),
                    )
                    .child(span().class("chat-command-slash").child("/"))
                    .child(span().class("chat-command-name").child(command)),
            );
        }
        card = card.child(chips).child(
            div()
                .class("chat-welcome-hint")
                .child("Choose a command to prefill the composer — nothing is sent until you press Enter."),
        );
    } else {
        let starters = [
            "Explain the selected code",
            "Find issues in this file",
            "Write a unit test for this function",
        ];
        card = card.child(
            div()
                .class("chat-welcome-section-label")
                .child("Suggestions"),
        );
        let mut chips = div().class("chat-welcome-chips");
        for (index, starter) in starters.iter().enumerate() {
            let draft = starter.to_string();
            chips = chips.child(
                div()
                    .id(format!("{prefix}chat-welcome-starter-{index}"))
                    .class("chat-command-chip chat-starter-chip")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.chat_input = draft.clone();
                            this.chat_participant_menu_open = false;
                            this.chat_mode_menu_open = false;
                            this.chat_model_menu_open = false;
                            this.focus = FocusArea::Chat;
                            cx.notify();
                        }),
                    )
                    .child(span().class("chat-command-name").child(*starter)),
            );
        }
        card = card.child(chips).child(
            div()
                .class("chat-welcome-hint")
                .child("Choose a suggestion to prefill the composer — nothing is sent until you press Enter."),
        );
    }
    card
}

fn render_chat_no_participants() -> Div {
    div()
        .class("chat-welcome chat-welcome-empty")
        .child(
            div()
                .class("chat-welcome-badge chat-welcome-badge-muted")
                .child(icons::icon(ICON_COMMENT)),
        )
        .child(
            div()
                .class("chat-welcome-title")
                .child("No chat participants available"),
        )
        .child(
            div()
                .class("chat-welcome-desc")
                .child("Install an extension that contributes a chat participant, then enable it in the Extensions view."),
        )
        .child(
            div()
                .class("chat-welcome-hint")
                .child("Participants appear here automatically as soon as their extension is enabled."),
        )
}

fn render_chat_transcript(
    prefix: &str,
    messages: &mut [ChatMessage],
    participants: &[ChatParticipantEntry],
    selected: Option<&ChatParticipantEntry>,
    workspace_root: Option<&Path>,
    cx: &mut Context<Workbench>,
) -> Div {
    let empty = messages.is_empty();
    let thread_class = if empty {
        "chat-thread chat-thread-empty"
    } else {
        "chat-thread"
    };
    let transcript_class = if empty {
        "chat-transcript chat-transcript-empty"
    } else {
        "chat-transcript"
    };
    let mut thread = div().class(thread_class);
    if empty {
        thread = thread.child(match selected {
            Some(participant) => render_chat_welcome(prefix, participant, cx),
            None => render_chat_no_participants(),
        });
    } else {
        let skip = messages.len().saturating_sub(100);
        for (offset, msg) in messages.iter_mut().skip(skip).enumerate() {
            let i = skip + offset;
            let is_user = msg.role == ChatRole::User;
            let role_class = if is_user { "user" } else { "assistant" };

            let (author, handle, glyph) = if is_user {
                ("You".to_string(), String::new(), ICON_SPARKLE)
            } else {
                match msg
                    .participant
                    .as_deref()
                    .and_then(|id| participants.iter().find(|p| p.id == id))
                {
                    Some(participant) => {
                        let author = if !participant.full_name.is_empty() {
                            participant.full_name.clone()
                        } else if !participant.name.is_empty() {
                            participant.name.clone()
                        } else {
                            participant.id.clone()
                        };
                        let handle = if participant.name.is_empty() {
                            participant.id.clone()
                        } else {
                            participant.name.clone()
                        };
                        (author, handle, chat_participant_glyph(participant))
                    }
                    None => {
                        let id = msg.participant.clone().unwrap_or_default();
                        if id.is_empty() {
                            ("Chat".to_string(), String::new(), ICON_SPARKLE)
                        } else {
                            (id.clone(), id, ICON_SPARKLE)
                        }
                    }
                }
            };

            let show_handle = !is_user && !handle.is_empty() && handle != author;
            let mut header = div().class("chat-message-header");
            if is_user {
                header = header.child(span().class("chat-message-author").child(author));
            } else {
                header = header
                    .child(
                        div()
                            .class("chat-message-avatar")
                            .child(icons::icon(glyph)),
                    )
                    .child(span().class("chat-message-author").child(author));
                if show_handle {
                    header = header.child(
                        span()
                            .class("chat-message-handle")
                            .child(format!("@{handle}")),
                    );
                }
            }
            if let Some(command) = &msg.command {
                header = header.child(
                    span()
                        .class("chat-message-command")
                        .child(format!("/{command}")),
                );
            }
            let mut row = div()
                .id(format!("{prefix}chat-message-{i}"))
                .class(format!("chat-message chat-message-{role_class}"))
                .child(header);

            let mut content = div().class("chat-message-content");
            for (j, part) in msg.parts.iter_mut().enumerate() {
                let part_id = format!("{prefix}chat-part-{i}-{j}");
                let entry = render_chat_part(
                    part_id,
                    part,
                    "chat-markdown",
                    workspace_root,
                    cx,
                );
                content = content.child(entry);
            }

            if msg.pending {
                content = content.child(
                    div()
                        .id(format!("{prefix}chat-pending-{i}"))
                        .class("chat-pending")
                        .child(span().class("chat-pending-label").child("Thinking"))
                        .child(
                            span()
                                .class("chat-pending-dots")
                                .child(span().class("chat-pending-dot d1").child(""))
                                .child(span().class("chat-pending-dot d2").child(""))
                                .child(span().class("chat-pending-dot d3").child("")),
                        ),
                );
            }
            if let Some(error) = &msg.error {
                content = content.child(
                    div()
                        .id(format!("{prefix}chat-error-{i}"))
                        .class("chat-error")
                        .child(icons::icon(icons::ERROR).class("chat-error-icon"))
                        .child(span().class("chat-error-text").child(error.clone())),
                );
            }
            row = row.child(content);

            if !msg.followups.is_empty() {
                let mut followups = div()
                    .id(format!("{prefix}chat-followups-{i}"))
                    .class("chat-followups");
                let msg_participant = msg.participant.clone();
                let msg_command = msg.command.clone();
                for (j, followup) in msg.followups.iter().enumerate() {
                    let label = if followup.title.is_empty() {
                        followup.prompt.clone()
                    } else {
                        followup.title.clone()
                    };
                    let prompt = followup.prompt.clone();
                    let participant = followup
                        .participant
                        .clone()
                        .or_else(|| msg_participant.clone());
                    let command = followup.command.clone().or_else(|| msg_command.clone());
                    let click_prompt = prompt.clone();
                    followups = followups.child(
                        div()
                            .id(format!("{prefix}chat-followup-{i}-{j}"))
                            .class("chat-followup")
                            .title(prompt)
                            .child(span().class("chat-followup-label").child(label))
                            .child(icons::icon(icons::ARROW_RIGHT).class("chat-followup-arrow"))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.submit_chat_followup(
                                        click_prompt.clone(),
                                        participant.clone(),
                                        command.clone(),
                                        cx,
                                    );
                                }),
                            ),
                    );
                }
                row = row.child(followups);
            }
            thread = thread.child(row);
        }
    }
    div()
        .id(format!("{prefix}chat-transcript"))
        .class(transcript_class)
        .attr("data-stick", "bottom")
        .child(thread)
}

/// Render one chat part with the shared transcript styling. Used by both the
/// chat panel and the inline chat overlay so markdown, progress, link chips,
/// action buttons, file trees and unknown parts behave identically.
pub(super) fn render_chat_part(
    part_id: String,
    part: &mut ChatPart,
    markdown_class: &'static str,
    workspace_root: Option<&Path>,
    cx: &mut Context<Workbench>,
) -> Div {
    let doc = if part.kind == "markdown" {
        Some(part.markdown_doc())
    } else {
        None
    };
    match part.kind.as_str() {
        "textEdit" | "workspaceEdit" => {
            render_chat_edit_part(part_id, part, workspace_root, cx)
        }
        "markdown" => {
            let doc = doc.as_ref().expect("markdown doc cached");
            div()
                .id(part_id)
                .class(markdown_class)
                .child(render_markdown_doc(doc, cx))
        }
        "progress" => {
            let cancelled = part.text == "Cancelled";
            let class = if cancelled {
                "chat-progress chat-progress-cancelled"
            } else {
                "chat-progress"
            };
            div()
                .id(part_id)
                .class(class)
                .child(span().class("chat-progress-dot").child(""))
                .child(span().class("chat-progress-text").child(part.text.clone()))
        }
        "anchor" | "reference" => {
            let uri = part.uri.clone().unwrap_or_default();
            let label = if part.text.is_empty() {
                uri.clone()
            } else {
                part.text.clone()
            };
            let kind = part.kind.clone();
            let title = if uri.is_empty() {
                label.clone()
            } else {
                uri.clone()
            };
            let click_uri = uri.clone();
            div()
                .id(part_id)
                .class(format!("chat-link-chip chat-{kind}"))
                .title(title)
                .child(icons::icon(ICON_LINK_EXTERNAL).class("chat-link-icon"))
                .child(span().class("chat-link-label").child(label))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if let Some(path) = crate::services::lsp::path_from_uri(&click_uri) {
                            if !path.is_file() {
                                this.status_message = Some(format!(
                                    "Cannot open {}: file not found",
                                    path.display()
                                ));
                            } else if let Some(allowed) =
                                this.chat_reference_path_in_workspace(&path)
                            {
                                this.load_file(&allowed);
                                this.focus = FocusArea::Editor;
                            } else {
                                this.status_message = Some(format!(
                                    "Cannot open {}: outside the workspace",
                                    path.display()
                                ));
                            }
                        } else if !click_uri.is_empty() {
                            this.status_message = Some(format!("Reference: {click_uri}"));
                        }
                        cx.notify();
                    }),
                )
        }
        "button" => {
            let command = part.command.clone().unwrap_or_default();
            let label = if part.text.is_empty() {
                command.clone()
            } else {
                part.text.clone()
            };
            let title = if command.is_empty() {
                label.clone()
            } else {
                format!("Run {command}")
            };
            let args = part.args.clone();
            div()
                .id(part_id)
                .class("chat-button")
                .title(title)
                .child(icons::icon(icons::PLAY).class("chat-button-icon"))
                .child(span().class("chat-button-label").child(label))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if !command.is_empty() {
                            this.run_extension_command_with_args(
                                &command,
                                args.clone(),
                                cx,
                            );
                        }
                        cx.notify();
                    }),
                )
        }
        "filetree" => div()
            .id(part_id)
            .class("chat-filetree")
            .child(pre().class("chat-filetree-pre").child(part.text.clone())),
        _ => div()
            .id(part_id)
            .class("chat-markdown chat-unknown")
            .child(part.text.clone()),
    }
}

/// Render a proposed edit card from metadata only. Replacement text is never
/// shown or cloned here; filesystem access is avoided on this per-frame path.
fn render_chat_edit_part(
    part_id: String,
    part: &ChatPart,
    workspace_root: Option<&Path>,
    cx: &mut Context<Workbench>,
) -> Div {
    let status = part.edit_status;
    let mut card = div()
        .id(part_id.clone())
        .class(format!(
            "chat-edit-part chat-edit-status-{}",
            status.css_class()
        ));

    let header = div()
        .class("chat-edit-header")
        .child(span().class("chat-edit-title").child("Proposed edit"))
        .child(
            span()
                .id(format!("{part_id}-edit-status"))
                .class(format!(
                    "chat-edit-status chat-edit-status-{}",
                    status.css_class()
                ))
                .child(status.label()),
        );
    card = card.child(header);

    // Group text edits by file while preserving first-seen order.
    let mut groups: Vec<(&Path, Vec<&ExtWorkspaceTextEdit>)> = Vec::new();
    for edit in &part.edits {
        if let Some((_, list)) = groups
            .iter_mut()
            .find(|(path, _)| *path == edit.path.as_path())
        {
            list.push(edit);
        } else {
            groups.push((edit.path.as_path(), vec![edit]));
        }
    }
    for (index, (path, edits)) in groups.iter().enumerate() {
        let display = chat_edit_display_path(path, workspace_root);
        let count = if edits.len() == 1 {
            "1 edit".to_string()
        } else {
            format!("{} edits", edits.len())
        };
        let mut ranges = div().class("chat-edit-ranges");
        const MAX_SHOWN_RANGES: usize = 4;
        for edit in edits.iter().take(MAX_SHOWN_RANGES) {
            ranges = ranges.child(
                span()
                    .class("chat-edit-range")
                    .child(format!(
                        "{}:{}-{}:{}",
                        edit.start.line.saturating_add(1),
                        edit.start.character.saturating_add(1),
                        edit.end.line.saturating_add(1),
                        edit.end.character.saturating_add(1),
                    )),
            );
        }
        if edits.len() > MAX_SHOWN_RANGES {
            ranges = ranges.child(
                span()
                    .class("chat-edit-more")
                    .child(format!("+{} more", edits.len() - MAX_SHOWN_RANGES)),
            );
        }
        card = card.child(
            div()
                .id(format!("{part_id}-edit-file-{index}"))
                .class("chat-edit-file")
                .title(display.clone())
                .child(
                    div()
                        .class("chat-edit-file-head")
                        .child(span().class("chat-edit-path").child(display))
                        .child(span().class("chat-edit-count").child(count)),
                )
                .child(ranges),
        );
    }

    for (index, operation) in part.file_operations.iter().enumerate() {
        let (badge, label) = match operation {
            ExtFileOperation::Create { path, .. } => (
                "Create",
                chat_edit_display_path(path, workspace_root),
            ),
            ExtFileOperation::Delete { path, .. } => (
                "Delete",
                chat_edit_display_path(path, workspace_root),
            ),
            ExtFileOperation::Rename {
                old_path, new_path, ..
            } => (
                "Rename",
                format!(
                    "{} -> {}",
                    chat_edit_display_path(old_path, workspace_root),
                    chat_edit_display_path(new_path, workspace_root),
                ),
            ),
        };
        card = card.child(
            div()
                .id(format!("{part_id}-edit-op-{index}"))
                .class("chat-edit-op")
                .child(span().class("chat-edit-op-badge").child(badge))
                .child(span().class("chat-edit-op-label").child(label)),
        );
    }

    if let Some(error) = part.edit_error.as_ref().filter(|e| !e.is_empty()) {
        card = card.child(
            div()
                .id(format!("{part_id}-edit-error"))
                .class("chat-edit-error")
                .child(error.clone()),
        );
    }

    if status == ChatEditStatus::Pending {
        let mut actions = div().class("chat-edit-actions");
        match part.edit_id {
            Some(edit_id) => {
                actions = actions
                    .child(
                        div()
                            .id(format!("{part_id}-edit-apply"))
                            .class("chat-edit-action chat-edit-apply")
                            .child("Apply")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.apply_chat_edit(edit_id, cx);
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id(format!("{part_id}-edit-reject"))
                            .class("chat-edit-action chat-edit-reject")
                            .child("Reject")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.reject_chat_edit(edit_id, cx);
                                }),
                            ),
                    );
            }
            None => {
                actions = actions
                    .child(
                        div()
                            .id(format!("{part_id}-edit-apply"))
                            .class("chat-edit-action chat-edit-apply disabled")
                            .child("Apply"),
                    )
                    .child(
                        div()
                            .id(format!("{part_id}-edit-reject"))
                            .class("chat-edit-action chat-edit-reject disabled")
                            .child("Reject"),
                    );
            }
        }
        card = card.child(actions);
    }

    card
}

/// Lexically shorten an edit path against the workspace root and strip
/// control characters for display. No filesystem calls on the render path.
fn chat_edit_display_path(path: &Path, workspace_root: Option<&Path>) -> String {
    let shortened = workspace_root
        .and_then(|root| path.strip_prefix(root).ok())
        .unwrap_or(path);
    let raw = shortened.to_string_lossy();
    let mut clean = String::with_capacity(raw.len().min(240));
    for ch in raw.chars() {
        if clean.len() >= 240 {
            clean.push('\u{2026}');
            break;
        }
        if ch.is_control() {
            clean.push(' ');
        } else {
            clean.push(ch);
        }
    }
    clean
}

fn render_markdown_doc(doc: &MarkdownDoc, cx: &mut Context<Workbench>) -> Div {
    div()
        .class("chat-md")
        .children(render_md_blocks(&doc.blocks, cx))
}

fn render_md_blocks(blocks: &[MdBlock], cx: &mut Context<Workbench>) -> Vec<Div> {
    blocks
        .iter()
        .map(|block| render_md_block(block, cx))
        .collect()
}

fn render_md_block(block: &MdBlock, cx: &mut Context<Workbench>) -> Div {
    match block {
        MdBlock::Paragraph(inlines) => p()
            .class("md-p")
            .children(render_md_inlines(inlines, cx)),
        MdBlock::Heading { level, inlines } => {
            let heading = match level {
                1 => h1(),
                2 => h2(),
                3 => h3(),
                4 => h4(),
                5 => h5(),
                _ => h6(),
            };
            heading
                .class(format!("md-heading md-h{level}"))
                .children(render_md_inlines(inlines, cx))
        }
        MdBlock::CodeBlock { language, code: code_text } => {
            let mut wrapper = div().class("md-code-block");
            if !language.trim().is_empty() {
                wrapper = wrapper.child(
                    div()
                        .class("md-code-header")
                        .child(span().class("md-code-lang").child(language.trim().to_string())),
                );
            }
            wrapper.child(
                pre()
                    .class("md-pre")
                    .child(code().class("md-code").child(code_text.clone())),
            )
        }
        MdBlock::Quote(children) => blockquote()
            .class("md-quote")
            .children(render_md_blocks(children, cx)),
        MdBlock::List {
            ordered,
            start,
            items,
        } => {
            let class = if *ordered {
                "md-list md-list-ordered"
            } else {
                "md-list md-list-unordered"
            };
            let mut list = div().class(class);
            for (index, item) in items.iter().enumerate() {
                let is_task = item.first().is_some_and(|block| match block {
                    MdBlock::Paragraph(inlines) => {
                        matches!(inlines.first(), Some(MdInline::TaskMarker(_)))
                    }
                    _ => false,
                });
                let li_class = if is_task {
                    "md-li md-li-task"
                } else {
                    "md-li"
                };
                let mut li = div().class(li_class);
                if !is_task {
                    let marker = if *ordered {
                        format!("{}.", start.saturating_add(index as u64))
                    } else {
                        "•".to_string()
                    };
                    li = li.child(div().class("md-li-marker").child(marker));
                }
                li = li.child(
                    div()
                        .class("md-li-body")
                        .children(render_md_blocks(item, cx)),
                );
                list = list.child(li);
            }
            list
        }
        MdBlock::Table {
            alignments,
            head,
            rows,
        } => {
            let cols = head
                .len()
                .max(rows.iter().map(|row| row.len()).max().unwrap_or(0))
                .max(alignments.len());
            let align_class = |col: usize| -> &'static str {
                match alignments.get(col).copied().unwrap_or(MdAlignment::None) {
                    MdAlignment::Center => "md-align-center",
                    MdAlignment::Right => "md-align-right",
                    MdAlignment::Left | MdAlignment::None => "md-align-left",
                }
            };
            let empty: &[MdInline] = &[];
            let mut table_el = table().class("md-table");
            if cols > 0 {
                if !head.is_empty() {
                    let mut head_row = tr();
                    for col in 0..cols {
                        let cell_inlines = head.get(col).map(Vec::as_slice).unwrap_or(empty);
                        head_row = head_row.child(
                            th()
                                .class(format!("md-th {}", align_class(col)))
                                .children(render_md_inlines(cell_inlines, cx)),
                        );
                    }
                    table_el = table_el.child(thead().child(head_row));
                }
                if !rows.is_empty() {
                    let mut body_el = tbody();
                    for row in rows {
                        let mut row_el = tr();
                        for col in 0..cols {
                            let cell_inlines = row.get(col).map(Vec::as_slice).unwrap_or(empty);
                            row_el = row_el.child(
                                td()
                                    .class(format!("md-td {}", align_class(col)))
                                    .children(render_md_inlines(cell_inlines, cx)),
                            );
                        }
                        body_el = body_el.child(row_el);
                    }
                    table_el = table_el.child(body_el);
                }
            }
            div().class("md-table-wrap").child(table_el)
        }
        MdBlock::Rule => hr().class("md-rule"),
        MdBlock::Html(html) => div().class("md-html").child(html.clone()),
        MdBlock::Plain(text) => div().class("md-plain").child(text.clone()),
    }
}

fn render_md_inlines(inlines: &[MdInline], cx: &mut Context<Workbench>) -> Vec<Div> {
    inlines
        .iter()
        .map(|inline| render_md_inline(inline, cx))
        .collect()
}

fn render_md_inline(inline: &MdInline, cx: &mut Context<Workbench>) -> Div {
    match inline {
        MdInline::Text(text) => span().class("md-text").child(text.clone()),
        MdInline::Code(code_text) => code()
            .class("md-inline-code")
            .child(code_text.clone()),
        MdInline::Strong(children) => strong()
            .class("md-strong")
            .children(render_md_inlines(children, cx)),
        MdInline::Emphasis(children) => em()
            .class("md-em")
            .children(render_md_inlines(children, cx)),
        MdInline::Strike(children) => s()
            .class("md-strike")
            .children(render_md_inlines(children, cx)),
        MdInline::Link {
            href,
            title,
            children,
        } => {
            let title_text = if title.trim().is_empty() {
                href.clone()
            } else {
                title.clone()
            };
            let click_href = href.clone();
            let mut link = span().class("md-link").title(title_text);
            if children.is_empty() {
                link = link.child(href.clone());
            } else {
                link = link.children(render_md_inlines(children, cx));
            }
            link.on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.status_message = Some(format!("Link: {click_href}"));
                    cx.notify();
                }),
            )
        }
        MdInline::Image { src, title, alt } => {
            let label = if !alt.is_empty() {
                format!("[image: {alt}]")
            } else if !src.is_empty() {
                format!("[image: {src}]")
            } else {
                "[image]".to_string()
            };
            let tooltip = if !title.is_empty() {
                format!("{title} — {src}")
            } else if !src.is_empty() {
                src.clone()
            } else {
                label.clone()
            };
            span().class("md-image").title(tooltip).child(label)
        }
        MdInline::SoftBreak | MdInline::HardBreak => br().class("md-br"),
        MdInline::TaskMarker(checked) => {
            let mut box_el = span().class("md-task-box");
            if *checked {
                box_el = box_el
                    .class("checked")
                    .child(icons::icon(icons::CHECK).class("md-task-check"));
            }
            box_el
        }
        MdInline::Html(html) => span().class("md-html-inline").child(html.clone()),
    }
}

impl Workbench {
    pub fn chat_participants(&self) -> Vec<ChatParticipantEntry> {
        self.chat_participants_for_location("panel")
    }

    /// Participants that can run in editor inline chat (`locations: ["editor"]`).
    pub fn chat_inline_participants(&self) -> Vec<ChatParticipantEntry> {
        self.chat_participants_for_location("editor")
    }

    fn chat_participants_for_location(&self, location: &str) -> Vec<ChatParticipantEntry> {
        let mut out = Vec::new();
        for ext in self.extensions.iter().filter(|ext| ext.enabled) {
            let extension_name = if !ext.display_name.trim().is_empty() {
                ext.display_name.clone()
            } else if !ext.name.trim().is_empty() {
                ext.name.clone()
            } else if !ext.id.trim().is_empty() {
                ext.id.clone()
            } else {
                "Extensions".to_string()
            };
            for participant in &ext.chat_participants {
                if participant.id.is_empty() {
                    continue;
                }
                let name = if participant.name.is_empty() {
                    participant.id.clone()
                } else {
                    participant.name.clone()
                };
                let full_name = if participant.full_name.is_empty() {
                    name.clone()
                } else {
                    participant.full_name.clone()
                };
                let extension = participant
                    .extension
                    .clone()
                    .filter(|value| !value.trim().is_empty())
                    .or_else(|| {
                        (!ext.id.trim().is_empty()).then(|| ext.id.clone())
                    });
                let entry = ChatParticipantEntry {
                    id: participant.id.clone(),
                    name,
                    full_name,
                    description: participant.description.clone(),
                    extension,
                    extension_name: extension_name.clone(),
                    commands: participant
                        .commands
                        .iter()
                        .map(|command| command.name.clone())
                        .collect(),
                    is_default: participant.is_default,
                    locations: participant.locations.clone(),
                    modes: participant.modes.clone(),
                };
                if entry.supports_location(location) {
                    out.push(entry);
                }
            }
        }
        out
    }

    pub fn chat_selected_participant_id(&self) -> String {
        let available = self.chat_participants();
        if let Some(selected) = &self.chat_participant {
            if available.iter().any(|p| &p.id == selected) {
                return selected.clone();
            }
        }
        chat_default_participant_id(&available)
    }

    pub(super) fn sync_chat_participants(&mut self) {
        let available = self.chat_participants();
        let valid = self
            .chat_participant
            .as_ref()
            .is_some_and(|selected| available.iter().any(|p| &p.id == selected));
        if !valid {
            self.chat_participant = if available.is_empty() {
                None
            } else {
                Some(chat_default_participant_id(&available))
            };
        }
    }

    pub(super) fn reset_chat_state(&mut self) {
        self.chat_messages.clear();
        self.chat_input.clear();
        self.chat_active_request = None;
        self.chat_participant = None;
        self.chat_participant_menu_open = false;
        self.chat_sessions.clear();
        self.chat_active_session_id = 1;
        self.chat_session_counter = 1;
        self.chat_history_open = false;
        self.chat_history_query.clear();
        self.chat_mode = ChatMode::Ask;
        self.chat_model = "Auto".to_string();
        self.chat_mode_menu_open = false;
        self.chat_model_menu_open = false;
        self.chat_context.clear();
        self.inline_chat = InlineChatState::default();
        self.inline_chat_request_ids.clear();
        if self.focus == FocusArea::InlineChat {
            self.focus = FocusArea::Editor;
        }
    }

    pub(super) fn chat_open(&mut self, cx: &mut Context<Self>) {
        self.chat_sidebar_visible = true;
        self.focus = FocusArea::Chat;
        self.chat_participant_menu_open = false;
        self.chat_mode_menu_open = false;
        self.chat_model_menu_open = false;
        self.chat_history_open = false;
        self.chat_history_query.clear();
        cx.notify();
    }

    /// Handle `workbench.action.chat.open` / `view.chat` arguments. A string
    /// argument is a query; an object follows VS Code's
    /// `IChatViewOpenOptions` (`query`, `isPartialQuery`, `preserveInput`,
    /// `mode`, `previousRequests`).
    pub(super) fn chat_open_with_args(
        &mut self,
        arg: Option<&serde_json::Value>,
        cx: &mut Context<Self>,
    ) {
        let mut query: Option<String> = None;
        let mut is_partial_query = false;
        let mut preserve_input = false;
        let mut mode: Option<String> = None;
        let mut previous_requests: Vec<ExtChatPreviousRequest> = Vec::new();
        match arg {
            Some(serde_json::Value::String(text)) => query = Some(text.clone()),
            Some(serde_json::Value::Object(map)) => {
                if let Some(serde_json::Value::String(text)) = map.get("query") {
                    query = Some(text.clone());
                }
                is_partial_query = map
                    .get("isPartialQuery")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                preserve_input = map
                    .get("preserveInput")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                if let Some(serde_json::Value::String(text)) = map.get("mode") {
                    if !text.trim().is_empty() {
                        mode = Some(text.clone());
                    }
                }
                if let Some(serde_json::Value::Array(items)) = map.get("previousRequests") {
                    for item in items.iter().take(MAX_CHAT_PREVIOUS_REQUESTS) {
                        let Some(object) = item.as_object() else {
                            continue;
                        };
                        let request = object
                            .get("request")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let response = object
                            .get("response")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        previous_requests.push(ExtChatPreviousRequest { request, response });
                    }
                }
            }
            _ => {}
        }
        self.chat_open_with_options(
            query,
            is_partial_query,
            preserve_input,
            mode,
            previous_requests,
            cx,
        );
    }

    pub(super) fn chat_open_with_options(
        &mut self,
        query: Option<String>,
        is_partial_query: bool,
        preserve_input: bool,
        mode: Option<String>,
        previous_requests: Vec<ExtChatPreviousRequest>,
        cx: &mut Context<Self>,
    ) {
        let query = query.map(|text| bound_chat_bytes(&text, MAX_CHAT_INPUT_BYTES));
        self.chat_open(cx);
        if let Some(mode_name) = mode {
            let mode_name = mode_name.trim();
            if let Some(parsed) = chat_mode_from_name(mode_name) {
                self.chat_mode = parsed;
                let participants = self.chat_participants();
                if let Some(id) = chat_participant_for_mode(parsed, &participants) {
                    self.chat_participant = Some(id);
                }
            } else {
                let participants = self.chat_participants();
                if let Some(participant) = participants.iter().find(|participant| {
                    participant.id.eq_ignore_ascii_case(mode_name)
                        || participant.name.eq_ignore_ascii_case(mode_name)
                }) {
                    self.chat_mode = chat_mode_for_participant(participant);
                    self.chat_participant = Some(participant.id.clone());
                }
            }
        }
        if !previous_requests.is_empty() {
            let participant = self.chat_selected_participant_id();
            let bounded: Vec<ExtChatPreviousRequest> = previous_requests
                .into_iter()
                .take(MAX_CHAT_PREVIOUS_REQUESTS)
                .map(|entry| ExtChatPreviousRequest {
                    request: bound_chat_text(&entry.request),
                    response: bound_chat_text(&entry.response),
                })
                .collect();
            if let Some(host) = self.exthost.clone() {
                host.seed_chat_history(&participant, &bounded);
            }
            for entry in bounded {
                let user = ChatMessage::user(&entry.request, None);
                push_chat_message(&mut self.chat_messages, user);
                let mut assistant = ChatMessage::assistant(participant.clone(), None, 0);
                assistant.pending = false;
                assistant.request_id = None;
                if !entry.response.is_empty() {
                    assistant.parts.push(ChatPart {
                        kind: "markdown".to_string(),
                        text: entry.response,
                        ..Default::default()
                    });
                }
                push_chat_message(&mut self.chat_messages, assistant);
            }
        }
        let Some(query) = query else {
            cx.notify();
            return;
        };
        if is_partial_query {
            if !query.is_empty() {
                self.chat_input = bound_chat_bytes(&query, MAX_CHAT_INPUT_BYTES);
            }
        } else if !query.is_empty() {
            if preserve_input {
                let raw = query.trim().to_string();
                if !raw.is_empty() {
                    self.submit_chat_query(&raw, cx);
                }
            } else {
                self.chat_input = bound_chat_bytes(&query, MAX_CHAT_INPUT_BYTES);
                self.submit_chat_input(cx);
            }
        }
        cx.notify();
    }

    pub(super) fn chat_toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.chat_sidebar_visible = !self.chat_sidebar_visible;
        self.chat_participant_menu_open = false;
        self.chat_mode_menu_open = false;
        self.chat_model_menu_open = false;
        self.chat_history_open = false;
        self.chat_history_query.clear();
        if self.chat_sidebar_visible {
            self.focus = FocusArea::Chat;
        } else if self.focus == FocusArea::Chat {
            self.focus = FocusArea::Editor;
        }
        cx.notify();
    }

    fn chat_store_session_front(&mut self, session: ChatSession) {
        self.chat_sessions.retain(|existing| existing.id != session.id);
        self.chat_sessions.insert(0, session);
        if self.chat_sessions.len() > MAX_CHAT_SESSIONS {
            self.chat_sessions.truncate(MAX_CHAT_SESSIONS);
        }
    }

    /// Park the active conversation into history when it has messages.
    fn chat_park_active(&mut self) {
        if self.chat_messages.is_empty() {
            return;
        }
        let id = self.chat_active_session_id;
        let title = chat_session_title_from_messages(&self.chat_messages);
        let session = ChatSession {
            id,
            title,
            messages: std::mem::take(&mut self.chat_messages),
            participant: self.chat_participant.clone(),
            mode: self.chat_mode,
            model: self.chat_model.clone(),
            active_request: self.chat_active_request,
            input: std::mem::take(&mut self.chat_input),
        };
        self.chat_store_session_front(session);
    }

    pub(super) fn chat_new_session(&mut self) {
        self.chat_park_active();
        self.chat_input.clear();
        self.chat_active_request = None;
        self.chat_session_counter = self.chat_session_counter.saturating_add(1).max(1);
        self.chat_active_session_id = self.chat_session_counter;
        self.chat_history_open = false;
        self.chat_history_query.clear();
        self.chat_participant_menu_open = false;
        self.chat_mode_menu_open = false;
        self.chat_model_menu_open = false;
        self.chat_context.clear();
    }

    pub(super) fn chat_switch_session(&mut self, id: u64) {
        if id == self.chat_active_session_id {
            self.chat_history_open = false;
            self.chat_history_query.clear();
            return;
        }
        let Some(index) = self.chat_sessions.iter().position(|s| s.id == id) else {
            return;
        };
        let chosen = self.chat_sessions.remove(index);
        self.chat_park_active();
        self.chat_messages = chosen.messages;
        self.chat_input = chosen.input;
        if chosen.participant.is_some() {
            self.chat_participant = chosen.participant;
        }
        self.chat_mode = chosen.mode;
        self.chat_model = chosen.model;
        self.chat_active_request = chosen.active_request;
        self.chat_active_session_id = chosen.id;
        self.chat_history_open = false;
        self.chat_history_query.clear();
        self.chat_participant_menu_open = false;
        self.chat_mode_menu_open = false;
        self.chat_model_menu_open = false;
        self.chat_context.clear();
    }

    pub(super) fn chat_delete_session(&mut self, id: u64) {
        if id == self.chat_active_session_id {
            return;
        }
        self.chat_sessions.retain(|session| session.id != id);
    }

    fn chat_add_active_file_context(&mut self) {
        let Some(index) = self.active else {
            return;
        };
        let Some(open) = self.docs.get(index) else {
            return;
        };
        let label = self
            .doc_display_name(index)
            .trim()
            .to_string();
        if label.is_empty() {
            return;
        }
        let detail = open
            .doc
            .path
            .as_deref()
            .map(|path| {
                self.workspace
                    .root
                    .as_deref()
                    .and_then(|root| path.strip_prefix(root).ok())
                    .map(|rel| rel.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        let item = ChatContextItem {
            label: bound_chat_bytes(&label, MAX_CHAT_FIELD_BYTES),
            detail: bound_chat_bytes(&detail, MAX_CHAT_FIELD_BYTES),
        };
        if self.chat_context.contains(&item) {
            return;
        }
        if self.chat_context.len() >= MAX_CHAT_CONTEXT {
            return;
        }
        self.chat_context.push(item);
    }

    fn chat_participant_label(&self, id: &str) -> String {
        self.extensions
            .iter()
            .filter(|ext| ext.enabled)
            .flat_map(|ext| ext.chat_participants.iter())
            .find(|p| p.id == id)
            .map(|p| {
                if !p.full_name.is_empty() {
                    p.full_name.clone()
                } else if !p.name.is_empty() {
                    p.name.clone()
                } else {
                    id.to_string()
                }
            })
            .unwrap_or_else(|| id.to_string())
    }

    pub(super) fn submit_chat_input(&mut self, cx: &mut Context<Self>) {
        self.chat_participant_menu_open = false;
        self.chat_mode_menu_open = false;
        self.chat_model_menu_open = false;
        let raw = self.chat_input.trim().to_string();
        if raw.is_empty() {
            return;
        }
        // Reject before clearing so a busy request does not discard the user's draft.
        if self.chat_active_request.is_some() {
            self.status_message = Some("A chat request is already in progress".to_string());
            cx.notify();
            return;
        }
        self.chat_input.clear();
        self.chat_context.clear();
        self.submit_chat_query(&raw, cx);
    }

    fn submit_chat_query(&mut self, raw: &str, cx: &mut Context<Self>) {
        self.chat_participant_menu_open = false;
        self.chat_mode_menu_open = false;
        self.chat_model_menu_open = false;
        self.chat_history_open = false;
        self.chat_history_query.clear();
        let participant = self.chat_selected_participant_id();
        let mut command = None;
        let mut prompt = raw.to_string();
        if let Some(rest) = raw.strip_prefix('/') {
            let mut split = rest.splitn(2, char::is_whitespace);
            let name = split.next().unwrap_or("").trim();
            if !name.is_empty() {
                let contributed = self
                    .chat_participants()
                    .into_iter()
                    .find(|p| p.id == participant)
                    .is_some_and(|p| p.commands.iter().any(|c| c == name));
                if contributed {
                    command = Some(name.to_string());
                    prompt = split.next().unwrap_or("").trim_start().to_string();
                }
            }
        }
        self.send_chat_prompt(participant, command, prompt, cx);
    }

    pub(super) fn send_chat_prompt(
        &mut self,
        participant: String,
        command: Option<String>,
        prompt: String,
        cx: &mut Context<Self>,
    ) {
        self.chat_participant_menu_open = false;
        self.chat_mode_menu_open = false;
        self.chat_model_menu_open = false;
        self.chat_history_open = false;
        self.chat_history_query.clear();
        if self.chat_active_request.is_some() {
            self.status_message = Some("A chat request is already in progress".to_string());
            cx.notify();
            return;
        }
        self.chat_context.clear();
        push_chat_message(
            &mut self.chat_messages,
            ChatMessage::user(&prompt, command.clone()),
        );
        if participant.is_empty() {
            let mut msg = ChatMessage::assistant(String::new(), command, 0);
            msg.pending = false;
            msg.request_id = None;
            msg.error = Some(
                "No chat participants are available. Install an extension that contributes a chat participant."
                    .to_string(),
            );
            push_chat_message(&mut self.chat_messages, msg);
            self.status_message = Some("No chat participants available".to_string());
            cx.notify();
            return;
        }
        let Some(host) = self.exthost.clone() else {
            let mut msg = ChatMessage::assistant(participant, command, 0);
            msg.pending = false;
            msg.request_id = None;
            msg.error = Some("Extension host is not running".to_string());
            push_chat_message(&mut self.chat_messages, msg);
            self.status_message = Some("Extension host is not running".to_string());
            cx.notify();
            return;
        };
        self.ext_request_counter += 1;
        let request_id = self.ext_request_counter;
        push_chat_message(
            &mut self.chat_messages,
            ChatMessage::assistant(participant.clone(), command.clone(), request_id),
        );
        if host.send_chat_request(
            request_id,
            &participant,
            command.as_deref(),
            &prompt,
        ) {
            self.chat_active_request = Some(request_id);
            self.status_message = Some(format!(
                "Chat request sent to @{}",
                self.chat_participant_label(&participant)
            ));
        } else {
            if let Some(msg) = self
                .chat_messages
                .iter_mut()
                .rev()
                .find(|m| m.request_id == Some(request_id))
            {
                msg.pending = false;
                msg.error = Some("Failed to send chat request".to_string());
            }
            self.status_message = Some("Failed to send chat request".to_string());
        }
        cx.notify();
    }

    pub(super) fn submit_chat_followup(
        &mut self,
        prompt: String,
        participant: Option<String>,
        command: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if prompt.trim().is_empty() {
            return;
        }
        let participant = participant
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| self.chat_selected_participant_id());
        self.send_chat_prompt(participant, command, prompt, cx);
    }

    pub(super) fn cancel_active_chat(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.chat_active_request else {
            return;
        };
        if let Some(host) = &self.exthost {
            host.cancel_chat(id);
            self.status_message = Some("Cancelling chat request…".to_string());
        }
        cx.notify();
    }

    /// Capture open-document versions touched by an edit part, including
    /// open documents beneath directory delete/rename targets. Only open docs
    /// are recorded; unopened/outside paths are left to Apply's
    /// workspace-containment and preflight checks. This is a cold receipt-path
    /// scan of a tiny bounded touched-path list (no document text copies).
    #[cfg(test)]
    pub(super) fn capture_chat_edit_base_versions(
        &self,
        edits: &[ExtWorkspaceTextEdit],
        file_operations: &[ExtFileOperation],
    ) -> Vec<(PathBuf, u64)> {
        self.capture_chat_edit_snapshot(edits, file_operations).0
    }

    /// Capture versions and per-instance open-document identities in the
    /// payload's affected scope so Apply can reject stale, closed, reopened,
    /// changed, and newly opened documents before mutating anything.
    pub(super) fn capture_chat_edit_snapshot(
        &self,
        edits: &[ExtWorkspaceTextEdit],
        file_operations: &[ExtFileOperation],
    ) -> (Vec<(PathBuf, u64)>, Vec<(PathBuf, u64)>) {
        let scope = ChatEditScope::from_payload(
            edits,
            file_operations,
            self.workspace.root.as_deref(),
        );
        let mut seen: HashSet<PathBuf> = HashSet::new();
        let mut base_versions = Vec::new();
        let mut base_instances = Vec::new();
        for open in &self.docs {
            let Some(path) = open.doc.path.as_ref() else {
                continue;
            };
            let key = canonical_path_key(path);
            if !scope.contains(&key) || !seen.insert(key.clone()) {
                continue;
            }
            base_versions.push((key.clone(), open.doc.version));
            base_instances.push((key, open.instance_id));
        }
        (base_versions, base_instances)
    }

    fn chat_edit_part_mut(&mut self, edit_id: u64) -> Option<&mut ChatPart> {
        for msg in self.chat_messages.iter_mut().rev() {
            if let Some(part) = msg.parts.iter_mut().find(|part| part.edit_id == Some(edit_id)) {
                return Some(part);
            }
        }
        for session in self.chat_sessions.iter_mut() {
            for msg in session.messages.iter_mut().rev() {
                if let Some(part) =
                    msg.parts.iter_mut().find(|part| part.edit_id == Some(edit_id))
                {
                    return Some(part);
                }
            }
        }
        self.inline_chat
            .parts
            .iter_mut()
            .find(|part| part.edit_id == Some(edit_id))
    }

    /// Apply a pending chat edit card. Only the explicit Apply click clones
    /// the bounded payload; success/failure stays local to the card and never
    /// touches the global status bar.
    pub fn apply_chat_edit(&mut self, edit_id: u64, cx: &mut Context<Self>) {
        let payload = self.chat_edit_part_mut(edit_id).and_then(|part| {
            if part.edit_status != ChatEditStatus::Pending {
                return None;
            }
            Some((
                part.edits.clone(),
                part.file_operations.clone(),
                part.base_versions.clone(),
                part.base_instances.clone(),
            ))
        });
        let Some((edits, file_operations, base_versions, base_instances)) = payload else {
            cx.notify();
            return;
        };
        let result = self.apply_chat_edit_payload_with_snapshot(
            &edits,
            &file_operations,
            &base_versions,
            &base_instances,
        );
        if let Some(part) = self.chat_edit_part_mut(edit_id) {
            if part.edit_status == ChatEditStatus::Pending {
                match result {
                    Ok(()) => {
                        part.edit_status = ChatEditStatus::Applied;
                        part.edit_error = None;
                    }
                    Err(error) => {
                        part.edit_status = ChatEditStatus::Failed;
                        part.edit_error =
                            Some(bound_chat_bytes(&error, MAX_CHAT_ERROR_BYTES));
                    }
                }
            }
        }
        cx.notify();
    }

    /// Reject a pending chat edit card without touching documents or disk.
    pub fn reject_chat_edit(&mut self, edit_id: u64, cx: &mut Context<Self>) {
        if let Some(part) = self.chat_edit_part_mut(edit_id) {
            if part.edit_status == ChatEditStatus::Pending {
                part.edit_status = ChatEditStatus::Rejected;
                part.edit_error = None;
            }
        }
        cx.notify();
    }

    fn chat_message_mut_by_request(&mut self, request_id: i64) -> Option<&mut ChatMessage> {
        if let Some(msg) = self
            .chat_messages
            .iter_mut()
            .rev()
            .find(|m| m.role == ChatRole::Assistant && m.request_id == Some(request_id))
        {
            return Some(msg);
        }
        for session in self.chat_sessions.iter_mut() {
            if let Some(msg) = session
                .messages
                .iter_mut()
                .rev()
                .find(|m| m.role == ChatRole::Assistant && m.request_id == Some(request_id))
            {
                return Some(msg);
            }
        }
        None
    }

    pub(super) fn on_chat_part(&mut self, request_id: i64, part: ExtChatPart) {
        if self.chat_message_mut_by_request(request_id).is_none() {
            return;
        }
        let Some(mut part) = validated_chat_part(part) else {
            return;
        };
        if is_chat_edit_kind(&part.kind) {
            if self
                .chat_message_mut_by_request(request_id)
                .map_or(true, |msg| msg.parts.len() >= MAX_CHAT_PARTS)
            {
                return;
            }
            let (base_versions, base_instances) = self.capture_chat_edit_snapshot(
                &part.edits,
                &part.file_operations,
            );
            part.base_versions = base_versions;
            part.base_instances = base_instances;
            self.chat_edit_counter = self.chat_edit_counter.saturating_add(1);
            part.edit_id = Some(self.chat_edit_counter);
            part.edit_status = ChatEditStatus::Pending;
            part.edit_error = None;
        }
        let Some(msg) = self.chat_message_mut_by_request(request_id) else {
            return;
        };
        match part.kind.as_str() {
            "markdown" => {
                if let Some(last) = msg.parts.last_mut().filter(|p| p.kind == "markdown") {
                    let before = last.text.len();
                    append_bounded_chat_text(&mut last.text, &part.text);
                    if last.text.len() != before {
                        last.markdown = None;
                    }
                } else if msg.parts.len() < MAX_CHAT_PARTS {
                    msg.parts.push(part);
                }
            }
            "progress" => {
                if let Some(last) = msg.parts.last_mut().filter(|p| p.kind == "progress") {
                    if last.text != part.text {
                        last.text = part.text;
                    }
                } else if msg.parts.len() < MAX_CHAT_PARTS {
                    msg.parts.push(part);
                }
            }
            _ => {
                if msg.parts.len() < MAX_CHAT_PARTS {
                    msg.parts.push(part);
                }
            }
        }
    }

    pub(super) fn on_chat_followups(&mut self, request_id: i64, items: Vec<ExtChatFollowup>) {
        if let Some(msg) = self.chat_message_mut_by_request(request_id) {
            msg.followups = items
                .into_iter()
                .take(MAX_CHAT_FOLLOWUPS)
                .map(ChatFollowup::from)
                .collect();
        }
    }

    pub(super) fn on_chat_done(
        &mut self,
        request_id: i64,
        ok: bool,
        error: Option<String>,
        cancelled: bool,
    ) {
        let mut matched_panel_request = false;
        if let Some(msg) = self.chat_message_mut_by_request(request_id) {
            matched_panel_request = true;
            msg.pending = false;
            if cancelled {
                transition_pending_chat_edits(
                    &mut msg.parts,
                    ChatEditStatus::Cancelled,
                    None,
                );
                if !msg
                    .parts
                    .last()
                    .is_some_and(|p| p.kind == "progress" && p.text == "Cancelled")
                    && msg.parts.len() < MAX_CHAT_PARTS
                {
                    msg.parts.push(ChatPart {
                        kind: "progress".to_string(),
                        text: "Cancelled".to_string(),
                        ..Default::default()
                    });
                }
                msg.followups.clear();
            } else if !ok {
                let error = error.unwrap_or_else(|| "Chat request failed".to_string());
                let bounded = bound_chat_bytes(&error, MAX_CHAT_ERROR_BYTES);
                transition_pending_chat_edits(
                    &mut msg.parts,
                    ChatEditStatus::Failed,
                    Some(&bounded),
                );
                msg.error = Some(bounded);
                msg.followups.clear();
            }
        }
        let active_matched = self.chat_active_request == Some(request_id);
        if active_matched {
            self.chat_active_request = None;
        }
        let mut parked_active_matched = false;
        for session in self.chat_sessions.iter_mut() {
            if session.active_request == Some(request_id) {
                session.active_request = None;
                parked_active_matched = true;
            }
        }
        // Late events for an evicted inline request id must not touch the
        // panel's status message when they match no panel request.
        if cancelled && (matched_panel_request || active_matched || parked_active_matched) {
            self.status_message = Some("Chat request cancelled".to_string());
        }
    }

    pub(super) fn chat_key(
        &mut self,
        e: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = e.keystroke.key.as_str();
        let mods = &e.keystroke.modifiers;
        if self.chat_history_open && key != "Escape" {
            match key {
                "Return" | "KP_Enter" => {
                    let query = self.chat_history_query.trim().to_ascii_lowercase();
                    let target = self
                        .chat_sessions
                        .iter()
                        .find(|session| {
                            query.is_empty()
                                || session.title.to_ascii_lowercase().contains(&query)
                        })
                        .map(|session| session.id);
                    if let Some(id) = target {
                        self.chat_switch_session(id);
                    }
                }
                "BackSpace" => {
                    if mods.control || mods.alt {
                        delete_word_backward(&mut self.chat_history_query);
                    } else {
                        self.chat_history_query.pop();
                    }
                }
                "Delete" if mods.control => {
                    delete_word_forward(&mut self.chat_history_query);
                }
                "space" => {
                    if !mods.control && !mods.alt {
                        push_bounded_history_query(&mut self.chat_history_query, " ");
                    }
                }
                _ => {
                    if !mods.control && !mods.alt {
                        if let Some(ch) = e.keystroke.key_char.as_deref() {
                            if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                                push_bounded_history_query(&mut self.chat_history_query, ch);
                            }
                        }
                    }
                }
            }
            cx.notify();
            return;
        }
        match key {
            "Escape" => {
                if self.chat_participant_menu_open {
                    self.chat_participant_menu_open = false;
                } else if self.chat_mode_menu_open {
                    self.chat_mode_menu_open = false;
                } else if self.chat_model_menu_open {
                    self.chat_model_menu_open = false;
                } else if self.chat_history_open {
                    self.chat_history_open = false;
                    self.chat_history_query.clear();
                } else {
                    self.focus = FocusArea::Editor;
                }
            }
            "Return" | "KP_Enter" => {
                if mods.shift {
                    push_bounded_chat_input(&mut self.chat_input, "\n");
                } else {
                    self.submit_chat_input(cx);
                }
            }
            "BackSpace" => {
                if mods.control || mods.alt {
                    delete_word_backward(&mut self.chat_input);
                } else {
                    self.chat_input.pop();
                }
            }
            "Delete" if mods.control => {
                delete_word_forward(&mut self.chat_input);
            }
            "space" => {
                if !mods.control && !mods.alt {
                    push_bounded_chat_input(&mut self.chat_input, " ");
                }
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            push_bounded_chat_input(&mut self.chat_input, ch);
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    pub(super) fn render_chat_body(&mut self, cx: &mut Context<Self>) -> Div {
        self.render_chat_main("panel-", "panel-body", "panel-body panel-chat", true, cx)
    }

    fn render_chat_header(&mut self, cx: &mut Context<Self>) -> Div {
        let title = if self.chat_history_open {
            "Chat History"
        } else {
            "Chat"
        };
        let history_class = if self.chat_history_open {
            "chat-view-action active"
        } else {
            "chat-view-action"
        };
        div()
            .class("chat-view-header")
            .child(span().class("chat-view-title").child(title))
            .child(
                div()
                    .class("chat-view-actions")
                    .child(
                        div()
                            .id("chat-new")
                            .class("chat-view-action")
                            .title("New Chat")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.chat_new_session();
                                    this.focus = FocusArea::Chat;
                                    cx.notify();
                                }),
                            )
                            .child(icons::icon(icons::ADD)),
                    )
                    .child(
                        div()
                            .id("chat-history-toggle")
                            .class(history_class)
                            .title("Chat History")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.chat_history_open = !this.chat_history_open;
                                    if !this.chat_history_open {
                                        this.chat_history_query.clear();
                                    }
                                    this.chat_participant_menu_open = false;
                                    this.chat_mode_menu_open = false;
                                    this.chat_model_menu_open = false;
                                    this.focus = FocusArea::Chat;
                                    cx.notify();
                                }),
                            )
                            .child(icons::icon(icons::HISTORY)),
                    )
                    .child(
                        div()
                            .id("chat-more")
                            .class("chat-view-action")
                            .title("More actions")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.chat_participant_menu_open =
                                        !this.chat_participant_menu_open;
                                    this.chat_mode_menu_open = false;
                                    this.chat_model_menu_open = false;
                                    this.focus = FocusArea::Chat;
                                    cx.notify();
                                }),
                            )
                            .child(icons::icon(icons::ELLIPSIS)),
                    ),
            )
    }

    pub(super) fn render_chat_sidebar(&mut self, cx: &mut Context<Self>) -> Div {
        let secondary_containers: Vec<_> = self
            .ext_view_containers
            .iter()
            .filter(|container| container.location == "secondarySidebar")
            .cloned()
            .collect();
        if secondary_containers.is_empty() {
            self.ext_secondary_container = None;
            let header = self.render_chat_header(cx);
            return div()
                .id("chat-sidebar")
                .class("chat-sidebar")
                .w(px(self.chat_sidebar_w))
                .child(header)
                .child(self.render_chat_main("", "chat-sidebar-body", "chat-main", false, cx));
        }
        if let Some(active) = self.ext_secondary_container.clone() {
            if !secondary_containers
                .iter()
                .any(|container| container.id == active)
            {
                self.ext_secondary_container = None;
            }
        }
        let active_id = self.ext_secondary_container.clone();
        let header = if let Some(active) = active_id.as_deref() {
            let active_container = secondary_containers
                .iter()
                .find(|container| container.id == active);
            let title = active_container
                .map(|container| container.title.clone())
                .unwrap_or_else(|| "Extension".to_string());
            let mut title_row = div().class("ext-secondary-title");
            if let Some(container) = active_container {
                if let Some(icon) = self.extension_icon_el(
                    container.icon.as_deref(),
                    container.icon_name.as_deref(),
                    container.extension.as_deref(),
                    "ext-tab-mask",
                ) {
                    title_row = title_row.child(div().class("ext-tab-icon").child(icon));
                }
            }
            title_row = title_row.child(span().class("chat-view-title").child(title));
            div()
                .class("chat-view-header ext-secondary-header")
                .child(title_row)
                .child(
                    div().class("chat-view-actions").child(
                        div()
                            .id("chat-ext-back")
                            .class("chat-view-action")
                            .title("Back to Chat")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.ext_secondary_container = None;
                                    this.focus = FocusArea::Chat;
                                    cx.notify();
                                }),
                            )
                            .child(icons::icon(icons::ARROW_LEFT)),
                    ),
                )
        } else {
            self.render_chat_header(cx)
        };
        let mut switcher = div().class("ext-secondary-switch");
        let chat_active = active_id.is_none();
        switcher = switcher.child(
            div()
                .id("chat-secondary-switch-chat")
                .class(if chat_active {
                    "ext-secondary-tab active"
                } else {
                    "ext-secondary-tab"
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.ext_secondary_container = None;
                        cx.notify();
                    }),
                )
                .child("Chat"),
        );
        for container in secondary_containers {
            let container_id = container.id.clone();
            let active = active_id.as_deref() == Some(container_id.as_str());
            let mut tab_label = div().class("ext-tab-label");
            if let Some(icon) = self.extension_icon_el(
                container.icon.as_deref(),
                container.icon_name.as_deref(),
                container.extension.as_deref(),
                "ext-tab-mask",
            ) {
                tab_label = tab_label.child(div().class("ext-tab-icon").child(icon));
            }
            tab_label = tab_label.child(span().child(container.title.clone()));
            let cid_click = container_id.clone();
            switcher = switcher.child(
                div()
                    .id(format!("chat-secondary-switch-{container_id}"))
                    .class(if active {
                        "ext-secondary-tab active"
                    } else {
                        "ext-secondary-tab"
                    })
                    .title(container.title.clone())
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.ext_secondary_container = Some(cid_click.clone());
                            cx.notify();
                        }),
                    )
                    .child(tab_label),
            );
        }
        let body = if let Some(active) = active_id {
            div()
                .id("chat-ext-secondary-body")
                .class("chat-sidebar-body ext-secondary-body")
                .child(self.render_ext_container_views(&active, cx))
        } else {
            self.render_chat_main("", "chat-sidebar-body", "chat-main", false, cx)
        };
        div()
            .id("chat-sidebar")
            .class("chat-sidebar")
            .w(px(self.chat_sidebar_w))
            .child(header)
            .child(switcher)
            .child(body)
    }

    fn render_chat_main(
        &mut self,
        prefix: &str,
        root_id: &'static str,
        root_class: &'static str,
        show_toolbar: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let participants = self.chat_participants();
        let selected_id = self.chat_selected_participant_id();
        let selected_index = participants.iter().position(|p| p.id == selected_id);
        let selected_participant = selected_index.map(|index| &participants[index]);
        let menu_open = self.chat_participant_menu_open && !participants.is_empty();
        let active_request = self.chat_active_request;
        let focused = self.focus == FocusArea::Chat;
        let history_open = self.chat_history_open;
        let mode_menu_open = self.chat_mode_menu_open;
        let model_menu_open = self.chat_model_menu_open;

        let mut messages = std::mem::take(&mut self.chat_messages);
        let mut body = div().id(root_id).class(root_class);
        if show_toolbar && !participants.is_empty() {
            body = body.child(render_chat_toolbar(
                prefix,
                &participants,
                selected_index,
                &selected_id,
                menu_open,
                cx,
            ));
        }
        if menu_open {
            body = body.child(render_chat_participant_menu(
                prefix,
                &participants,
                &selected_id,
                selected_index,
                cx,
            ));
        }
        if history_open {
            let history = self.render_chat_history(prefix, cx);
            body = body.child(history);
        } else {
            body = body.child(render_chat_transcript(
                prefix,
                &mut messages,
                &participants,
                selected_participant,
                self.workspace.root.as_deref(),
                cx,
            ));
            let composer = self.render_chat_composer(
                prefix,
                selected_participant,
                focused,
                active_request,
                mode_menu_open,
                model_menu_open,
                cx,
            );
            body = body.child(composer);
        }
        self.chat_messages = messages;
        body
    }

    fn render_chat_history(&mut self, prefix: &str, cx: &mut Context<Self>) -> Div {
        let query = self.chat_history_query.trim().to_ascii_lowercase();
        let focused = self.focus == FocusArea::Chat;
        let mut entries: Vec<(u64, String, bool)> = Vec::new();
        if !self.chat_messages.is_empty() {
            let title = chat_session_title_from_messages(&self.chat_messages);
            if query.is_empty() || title.to_ascii_lowercase().contains(&query) {
                entries.push((self.chat_active_session_id, title, true));
            }
        }
        for session in &self.chat_sessions {
            if query.is_empty() || session.title.to_ascii_lowercase().contains(&query) {
                entries.push((session.id, session.title.clone(), false));
            }
        }

        let search_class = if focused {
            "chat-history-search focus"
        } else {
            "chat-history-search"
        };
        let mut search = div()
            .id(format!("{prefix}chat-history-search"))
            .class(search_class)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.focus = FocusArea::Chat;
                    cx.notify();
                }),
            );
        if self.chat_history_query.is_empty() {
            search = search.child(span().class("placeholder").child("Search chats…"));
        } else {
            search = search.child(
                span()
                    .class("chat-history-query")
                    .child(self.chat_history_query.clone()),
            );
        }
        if focused {
            search = search.child(span().class("caret").child(""));
        }

        let mut list = div().class("chat-history-list");
        if entries.is_empty() {
            list = list.child(div().class("chat-history-empty").child("No chats found"));
        } else {
            for (id, title, current) in entries {
                let active = id == self.chat_active_session_id;
                let row_class = if active {
                    "chat-history-row active"
                } else {
                    "chat-history-row"
                };
                let mut row = div()
                    .id(format!("{prefix}chat-history-row-{id}"))
                    .class(row_class)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.chat_switch_session(id);
                            this.focus = FocusArea::Chat;
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(icons::HISTORY).class("chat-history-icon"))
                    .child(span().class("chat-history-title").child(title));
                if current {
                    row = row.child(span().class("chat-history-current").child("Current"));
                } else {
                    row = row.child(
                        div()
                            .id(format!("{prefix}chat-history-delete-{id}"))
                            .class("chat-history-delete")
                            .title("Delete chat")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.chat_delete_session(id);
                                    cx.notify();
                                }),
                            )
                            .child(icons::icon(icons::TRASH)),
                    );
                }
                list = list.child(row);
            }
        }

        div().class("chat-history").child(search).child(list)
    }

    fn render_chat_composer(
        &mut self,
        prefix: &str,
        selected: Option<&ChatParticipantEntry>,
        focused: bool,
        active_request: Option<i64>,
        mode_menu_open: bool,
        model_menu_open: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let selected_label = selected
            .map(|participant| {
                if participant.name.is_empty() {
                    participant.id.clone()
                } else {
                    participant.name.clone()
                }
            })
            .unwrap_or_default();
        let selected_glyph = selected
            .map(chat_participant_glyph)
            .unwrap_or(ICON_SPARKLE);

        let mut input = span().class("chat-input");
        if self.chat_input.is_empty() {
            let placeholder = if selected_label.is_empty() {
                "Ask a question…".to_string()
            } else {
                self.chat_mode.placeholder().to_string()
            };
            input = input.child(span().class("placeholder").child(placeholder));
        } else {
            input = input.child(self.chat_input.clone());
        }
        if focused {
            input = input.child(span().class("caret").child(""));
        }
        let input_area = div().class("chat-input-area").child(input);

        let context_items: Vec<(usize, ChatContextItem)> = self
            .chat_context
            .iter()
            .cloned()
            .enumerate()
            .collect();

        let has_text = !self.chat_input.trim().is_empty();
        let mut bar = div().class("chat-composer-bar");
        bar = bar.child(
            div()
                .id(format!("{prefix}chat-attach"))
                .class("chat-composer-btn")
                .title("Add context")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.chat_add_active_file_context();
                        this.chat_participant_menu_open = false;
                        this.chat_mode_menu_open = false;
                        this.chat_model_menu_open = false;
                        this.focus = FocusArea::Chat;
                        cx.notify();
                    }),
                )
                .child(icons::icon(icons::ATTACH)),
        );
        if !selected_label.is_empty() {
            let target_class = if self.chat_participant_menu_open {
                "chat-input-target open"
            } else {
                "chat-input-target"
            };
            bar = bar.child(
                div()
                    .id(format!("{prefix}chat-input-target"))
                    .class(target_class)
                    .title("Change chat participant")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.chat_participant_menu_open = !this.chat_participant_menu_open;
                            this.chat_mode_menu_open = false;
                            this.chat_model_menu_open = false;
                            this.focus = FocusArea::Chat;
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(selected_glyph).class("chat-target-glyph"))
                    .child(
                        span()
                            .class("chat-target-name")
                            .child(format!("@{selected_label}")),
                    )
                    .child(icons::icon(icons::CHEVRON_DOWN).class("chat-target-chevron")),
            );
        }

        let mode_class = if mode_menu_open {
            "chat-mode-chip open"
        } else {
            "chat-mode-chip"
        };
        let mode_glyph = match self.chat_mode {
            ChatMode::Ask => ICON_COMMENT,
            ChatMode::Edit => icons::EDIT,
            ChatMode::Agent => icons::PLAY,
        };
        bar = bar.child(
            div()
                .id(format!("{prefix}chat-mode"))
                .class(mode_class)
                .title("Chat mode")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.chat_mode_menu_open = !this.chat_mode_menu_open;
                        this.chat_participant_menu_open = false;
                        this.chat_model_menu_open = false;
                        this.focus = FocusArea::Chat;
                        cx.notify();
                    }),
                )
                .child(icons::icon(mode_glyph).class("chat-target-glyph"))
                .child(
                    span()
                        .class("chat-chip-label")
                        .child(self.chat_mode.label()),
                )
                .child(icons::icon(icons::CHEVRON_DOWN).class("chat-target-chevron")),
        );

        let model_class = if model_menu_open {
            "chat-model-chip open"
        } else {
            "chat-model-chip"
        };
        bar = bar.child(
            div()
                .id(format!("{prefix}chat-model"))
                .class(model_class)
                .title("Chat model")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.chat_model_menu_open = !this.chat_model_menu_open;
                        this.chat_participant_menu_open = false;
                        this.chat_mode_menu_open = false;
                        this.focus = FocusArea::Chat;
                        cx.notify();
                    }),
                )
                .child(
                    span()
                        .class("chat-chip-label")
                        .child(self.chat_model.clone()),
                )
                .child(icons::icon(icons::CHEVRON_DOWN).class("chat-target-chevron")),
        );

        bar = bar.child(
            div()
                .class("chat-composer-hint")
                .child("Enter to send · Shift+Enter for newline"),
        );

        let mut actions = div().class("chat-composer-actions");
        if active_request.is_some() {
            actions = actions.child(
                div()
                    .id(format!("{prefix}chat-stop"))
                    .class("chat-send chat-stop")
                    .title("Stop generating")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.cancel_active_chat(cx);
                        }),
                    )
                    .child(icons::icon(icons::DEBUG_STOP)),
            );
        }
        let send_class = if has_text && active_request.is_none() {
            "chat-send has-text"
        } else {
            "chat-send"
        };
        actions = actions.child(
            div()
                .id(format!("{prefix}chat-send"))
                .class(send_class)
                .title("Send message")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.submit_chat_input(cx);
                    }),
                )
                .child(icons::icon(icons::SEND)),
        );
        bar = bar.child(actions);

        let row_class = if focused {
            "chat-input-row focus"
        } else {
            "chat-input-row"
        };
        let mut card = div()
            .id(format!("{prefix}chat-input-row"))
            .class(row_class)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.focus = FocusArea::Chat;
                    cx.notify();
                }),
            );
        if !context_items.is_empty() {
            let mut context_row = div().class("chat-context-row");
            for (index, item) in context_items {
                let title = if item.detail.is_empty() {
                    item.label.clone()
                } else {
                    format!("{} · {}", item.label, item.detail)
                };
                context_row = context_row.child(
                    div()
                        .class("chat-context-chip")
                        .title(title)
                        .child(icons::icon(icons::ATTACH).class("chat-context-icon"))
                        .child(span().class("chat-context-label").child(item.label))
                        .child(
                            div()
                                .id(format!("{prefix}chat-context-remove-{index}"))
                                .class("chat-context-remove")
                                .title("Remove context")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        if index < this.chat_context.len() {
                                            this.chat_context.remove(index);
                                        }
                                        cx.notify();
                                    }),
                                )
                                .child(icons::icon(icons::CLOSE)),
                        ),
                );
            }
            card = card.child(context_row);
        }
        card = card.child(input_area).child(bar);
        if mode_menu_open {
            let dropdown = self.render_chat_mode_dropdown(prefix, cx);
            card = card.child(dropdown);
        }
        if model_menu_open {
            let dropdown = self.render_chat_model_dropdown(prefix, cx);
            card = card.child(dropdown);
        }
        div().class("chat-composer-wrap").child(card)
    }

    fn render_chat_mode_dropdown(&self, prefix: &str, cx: &mut Context<Self>) -> Div {
        let mut menu = div()
            .class("chat-dropdown chat-mode-dropdown")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _, _, cx| {
                    cx.stop_propagation();
                }),
            );
        for mode in ChatMode::ALL {
            let active = mode == self.chat_mode;
            let class = if active {
                "chat-dropdown-row active"
            } else {
                "chat-dropdown-row"
            };
            let glyph = match mode {
                ChatMode::Ask => ICON_COMMENT,
                ChatMode::Edit => icons::EDIT,
                ChatMode::Agent => icons::PLAY,
            };
            let mut row = div()
                .id(format!("{prefix}chat-mode-{}", mode.key()))
                .class(class)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.chat_mode = mode;
                        this.chat_mode_menu_open = false;
                        this.chat_model_menu_open = false;
                        let available = this.chat_participants();
                        if let Some(id) = chat_participant_for_mode(mode, &available) {
                            this.chat_participant = Some(id);
                        }
                        this.focus = FocusArea::Chat;
                        cx.notify();
                    }),
                )
                .child(icons::icon(glyph).class("chat-dropdown-icon"))
                .child(span().class("chat-dropdown-label").child(mode.label()));
            if active {
                row = row.child(icons::icon(icons::CHECK).class("chat-dropdown-check"));
            }
            menu = menu.child(row);
        }
        menu
    }

    fn render_chat_model_dropdown(&self, prefix: &str, cx: &mut Context<Self>) -> Div {
        let mut menu = div()
            .class("chat-dropdown chat-model-dropdown")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _, _, cx| {
                    cx.stop_propagation();
                }),
            );
        for (index, model) in CHAT_MODELS.iter().enumerate() {
            let label = (*model).to_string();
            let click_label = label.clone();
            let active = self.chat_model == label;
            let class = if active {
                "chat-dropdown-row active"
            } else {
                "chat-dropdown-row"
            };
            let mut row = div()
                .id(format!("{prefix}chat-model-{index}"))
                .class(class)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.chat_model = click_label.clone();
                        this.chat_model_menu_open = false;
                        this.chat_mode_menu_open = false;
                        this.focus = FocusArea::Chat;
                        cx.notify();
                    }),
                )
                .child(span().class("chat-dropdown-label").child(label));
            if active {
                row = row.child(icons::icon(icons::CHECK).class("chat-dropdown-check"));
            }
            menu = menu.child(row);
        }
        menu
    }

    /// Resolve an extension-provided chat reference and only allow opening
    /// regular files whose canonical path stays inside the workspace root.
    fn chat_reference_path_in_workspace(&self, path: &std::path::Path) -> Option<std::path::PathBuf> {
        let root = self.workspace.root.as_deref()?;
        let root_canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let path_canon = path.canonicalize().ok()?;
        (path_canon == root_canon || path_canon.starts_with(&root_canon)).then_some(path_canon)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_config(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bucode-chat-unit-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn chat_bounds_untrusted_parts_followups_and_input() {
        let huge = "x".repeat(MAX_CHAT_PART_TEXT_BYTES * 2);
        let huge_field = "f".repeat(MAX_CHAT_FIELD_BYTES * 2);
        let huge_arg = "a".repeat(MAX_CHAT_ARGS_BYTES * 2);
        let part = ChatPart::from(ExtChatPart {
            kind: huge_field.clone(),
            text: huge.clone(),
            uri: Some(huge_field.clone()),
            language: Some(huge_field.clone()),
            command: Some(huge_field.clone()),
            args: vec![serde_json::json!(huge_arg), serde_json::json!(1)],
            ..Default::default()
        });
        assert!(part.kind.len() <= MAX_CHAT_FIELD_BYTES);
        assert!(part.text.len() <= MAX_CHAT_PART_TEXT_BYTES);
        assert!(part.uri.as_ref().unwrap().len() <= MAX_CHAT_FIELD_BYTES);
        assert!(part.language.as_ref().unwrap().len() <= MAX_CHAT_FIELD_BYTES);
        assert!(part.command.as_ref().unwrap().len() <= MAX_CHAT_FIELD_BYTES);
        assert!(part.args.is_empty());

        let followup = ChatFollowup::from(ExtChatFollowup {
            prompt: huge.clone(),
            title: huge_field.clone(),
            participant: Some(huge_field.clone()),
            command: Some(huge_field.clone()),
        });
        assert!(followup.prompt.len() <= MAX_CHAT_PART_TEXT_BYTES);
        assert!(followup.title.len() <= MAX_CHAT_FIELD_BYTES);
        assert!(followup.participant.as_ref().unwrap().len() <= MAX_CHAT_FIELD_BYTES);
        assert!(followup.command.as_ref().unwrap().len() <= MAX_CHAT_FIELD_BYTES);

        let user = ChatMessage::user(&huge, Some(huge_field.clone()));
        assert!(user.parts[0].text.len() <= MAX_CHAT_PART_TEXT_BYTES);
        assert!(user.command.as_ref().unwrap().len() <= MAX_CHAT_FIELD_BYTES);
        let assistant = ChatMessage::assistant(huge_field.clone(), None, 1);
        assert!(assistant.participant.as_ref().unwrap().len() <= MAX_CHAT_FIELD_BYTES);

        let mut input = String::new();
        push_bounded_chat_input(&mut input, &huge);
        assert_eq!(input.len(), MAX_CHAT_INPUT_BYTES);
        // A multi-byte boundary is never split.
        let mut input = "a".repeat(MAX_CHAT_INPUT_BYTES - 1);
        push_bounded_chat_input(&mut input, "é");
        assert_eq!(input.len(), MAX_CHAT_INPUT_BYTES - 1);
        assert!("a".repeat(MAX_CHAT_INPUT_BYTES - 1) == input);
    }

    #[test]
    fn chat_open_options_prefill_previous_requests_and_preserve_input() {
        let cfg = temp_config("open-options");
        Application::headless().run(|cx| {
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(800.0), px(600.0)),
                })),
                ..Default::default()
            };
            let h = cx
                .open_window(opts, |_, cx| {
                    cx.new(|_| Workbench::new_with_config(None, Some(cfg.clone())))
                })
                .unwrap();
            h.root().update(cx, |wb, cx| {
                // Partial query with mode and previousRequests, like Copilot's
                // continue-in-chat action.
                wb.chat_open_with_args(
                    Some(&serde_json::json!({
                        "query": "Explain your comment.",
                        "isPartialQuery": true,
                        "mode": "agent",
                        "previousRequests": [{
                            "request": "Review my code.",
                            "response": "In file `a.rs` at line 1:  note"
                        }]
                    })),
                    cx,
                );
                assert!(wb.chat_sidebar_visible);
                assert_eq!(wb.focus, FocusArea::Chat);
                assert_eq!(wb.chat_input, "Explain your comment.");
                assert_eq!(wb.chat_mode, ChatMode::Agent);
                assert_eq!(wb.chat_messages.len(), 2);
                assert_eq!(wb.chat_messages[0].role, ChatRole::User);
                assert_eq!(wb.chat_messages[0].parts[0].text, "Review my code.");
                assert_eq!(wb.chat_messages[1].role, ChatRole::Assistant);
                assert_eq!(
                    wb.chat_messages[1].parts[0].text,
                    "In file `a.rs` at line 1:  note"
                );
                assert!(!wb.chat_messages[1].pending);
                assert!(wb.chat_active_request.is_none());

                // preserveInput submits the query without replacing the draft.
                wb.chat_input = "draft stays".to_string();
                wb.chat_open_with_args(
                    Some(&serde_json::json!({
                        "query": "/explain selected code",
                        "preserveInput": true
                    })),
                    cx,
                );
                assert_eq!(wb.chat_input, "draft stays");
                assert_eq!(wb.chat_messages.len(), 4);
                assert_eq!(wb.chat_messages[2].role, ChatRole::User);
                assert_eq!(
                    wb.chat_messages[2].parts[0].text,
                    "/explain selected code"
                );
            });
        });
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn busy_submit_preserves_draft_and_transcript() {
        let cfg = temp_config("busy");
        Application::headless().run(|cx| {
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(800.0), px(600.0)),
                })),
                ..Default::default()
            };
            let h = cx
                .open_window(opts, |_, cx| {
                    cx.new(|_| Workbench::new_with_config(None, Some(cfg.clone())))
                })
                .unwrap();
            h.root()
                .update(cx, |wb, cx| {
                    wb.chat_active_request = Some(41);
                    wb.chat_input = "keep this draft".to_string();
                    wb.submit_chat_input(cx);
                    assert_eq!(wb.chat_input, "keep this draft");
                    assert!(wb.chat_messages.is_empty());
                    assert_eq!(wb.chat_active_request, Some(41));
                    assert_eq!(
                        wb.status_message.as_deref(),
                        Some("A chat request is already in progress")
                    );
                });
        });
        let _ = std::fs::remove_dir_all(&cfg);
    }

    fn test_participant(
        id: &str,
        name: &str,
        full_name: &str,
        extension: Option<&str>,
        extension_name: &str,
    ) -> ChatParticipantEntry {
        ChatParticipantEntry {
            id: id.to_string(),
            name: name.to_string(),
            full_name: full_name.to_string(),
            description: String::new(),
            extension: extension.map(str::to_string),
            extension_name: extension_name.to_string(),
            commands: Vec::new(),
            is_default: false,
            locations: Vec::new(),
            modes: Vec::new(),
        }
    }

    #[test]
    fn chat_default_participant_prefers_copilot_primary() {
        let reviewer = test_participant(
            "acme.git-tools.reviewer",
            "reviewer",
            "Git Reviewer",
            Some("acme.git-tools"),
            "Acme Git Tools",
        );
        let editing = test_participant(
            "github.copilot.editingSession",
            "copilot",
            "GitHub Copilot",
            Some("github.copilot"),
            "GitHub Copilot Chat",
        );
        let default = test_participant(
            "github.copilot.default",
            "copilot",
            "GitHub Copilot",
            Some("github.copilot"),
            "GitHub Copilot Chat",
        );
        let list = vec![reviewer.clone(), editing.clone(), default.clone()];
        assert_eq!(
            chat_default_participant_id(&list),
            "github.copilot.default"
        );

        // Without the primary participant, the copilot-named one wins.
        assert_eq!(
            chat_default_participant_id(&[reviewer.clone(), editing.clone()]),
            "github.copilot.editingSession"
        );

        // Exact id matching is case-insensitive.
        let upper = test_participant(
            "GitHub.Copilot.Default",
            "copilot",
            "GitHub Copilot",
            Some("github.copilot"),
            "GitHub Copilot Chat",
        );
        assert_eq!(
            chat_default_participant_id(&[reviewer.clone(), upper]),
            "GitHub.Copilot.Default"
        );

        // `.copilot` suffix, copilot extension, and finally first available.
        let suffix = test_participant(
            "vendor.copilot",
            "assistant",
            "Vendor Copilot",
            None,
            "Vendor",
        );
        assert_eq!(
            chat_default_participant_id(&[reviewer.clone(), suffix]),
            "vendor.copilot"
        );
        let extension_copilot = test_participant(
            "other.helper",
            "helper",
            "Helper",
            Some("vendor.copilot-suite"),
            "Copilot Suite",
        );
        assert_eq!(
            chat_default_participant_id(&[reviewer.clone(), extension_copilot]),
            "other.helper"
        );
        assert_eq!(
            chat_default_participant_id(&[reviewer.clone()]),
            "acme.git-tools.reviewer"
        );
        assert_eq!(chat_default_participant_id(&[]), "");
    }

    #[test]
    fn chat_participants_dedupe_and_group_by_extension_order() {
        let participants = vec![
            test_participant(
                "acme.git-tools.reviewer",
                "reviewer",
                "Git Reviewer",
                Some("acme.git-tools"),
                "Acme Git Tools",
            ),
            test_participant(
                "github.copilot.default",
                "copilot",
                "GitHub Copilot",
                Some("github.copilot"),
                "GitHub Copilot Chat",
            ),
            test_participant(
                "github.copilot.editingSession",
                "copilot",
                "GitHub Copilot",
                Some("github.copilot"),
                "GitHub Copilot Chat",
            ),
            test_participant(
                "github.copilot.terminal",
                "copilot",
                "GitHub Copilot",
                Some("github.copilot"),
                "GitHub Copilot Chat",
            ),
            test_participant(
                "acme.git-tools.reviewer.dup",
                "reviewer",
                "Git Reviewer",
                Some("acme.git-tools"),
                "Acme Git Tools",
            ),
        ];
        assert_eq!(chat_primary_participant_indices(&participants), vec![0, 1]);

        let groups = chat_participant_groups(&participants);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, "acme.git-tools");
        assert_eq!(groups[0].1, "Acme Git Tools");
        assert_eq!(groups[0].2, vec![0, 4]);
        assert_eq!(groups[1].0, "github.copilot");
        assert_eq!(groups[1].1, "GitHub Copilot Chat");
        assert_eq!(groups[1].2, vec![1, 2, 3]);

        assert_eq!(chat_participant_variant(&participants[0]), "reviewer");
        assert_eq!(chat_participant_variant(&participants[1]), "default");
        assert_eq!(
            chat_participant_variant(&participants[2]),
            "editingSession"
        );

        // Participants without an explicit extension fall back to the
        // extension display name as their group key.
        let fallback = vec![
            test_participant("alpha.one", "one", "One", None, "Alpha Tools"),
            test_participant("beta.two", "two", "Two", None, "Alpha Tools"),
        ];
        let groups = chat_participant_groups(&fallback);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, "alpha tools");
        assert_eq!(groups[0].1, "Alpha Tools");
        assert_eq!(groups[0].2, vec![0, 1]);
    }

    #[test]
    fn markdown_parses_common_blocks_and_inlines() {
        let text = "\
## Title

A **bold** *em* ~~del~~ `code` [link](https://example.com \"Example\") ![alt](img.png \"Pic\")  \n\
next

- one
- [x] done

1. first
2. second

```rust
fn main() {}
```

> quote

| L | C | R |
| :--- | :---: | ---: |
| a | b | c |

---
";
        let doc = parse_markdown(text);
        assert_eq!(doc.blocks.len(), 8);

        let MdBlock::Heading { level, inlines } = &doc.blocks[0] else {
            panic!("expected heading, got {:?}", doc.blocks[0]);
        };
        assert_eq!(*level, 2);
        assert_eq!(inlines, &vec![MdInline::Text("Title".to_string())]);

        let MdBlock::Paragraph(inlines) = &doc.blocks[1] else {
            panic!("expected paragraph, got {:?}", doc.blocks[1]);
        };
        assert_eq!(
            inlines[1],
            MdInline::Strong(vec![MdInline::Text("bold".to_string())])
        );
        assert!(inlines.contains(&MdInline::Emphasis(vec![MdInline::Text(
            "em".to_string()
        )])));
        assert!(inlines.contains(&MdInline::Strike(vec![MdInline::Text(
            "del".to_string()
        )])));
        assert!(inlines.contains(&MdInline::Code("code".to_string())));
        assert!(inlines.contains(&MdInline::Link {
            href: "https://example.com".to_string(),
            title: "Example".to_string(),
            children: vec![MdInline::Text("link".to_string())],
        }));
        assert!(inlines.contains(&MdInline::Image {
            src: "img.png".to_string(),
            title: "Pic".to_string(),
            alt: "alt".to_string(),
        }));
        assert!(inlines.contains(&MdInline::HardBreak));
        assert_eq!(inlines.last(), Some(&MdInline::Text("next".to_string())));

        let MdBlock::List {
            ordered: false,
            items,
            ..
        } = &doc.blocks[2]
        else {
            panic!("expected unordered list, got {:?}", doc.blocks[2]);
        };
        assert_eq!(items.len(), 2);
        assert_eq!(
            items[0],
            vec![MdBlock::Paragraph(vec![MdInline::Text(
                "one".to_string()
            )])]
        );
        assert_eq!(
            items[1],
            vec![MdBlock::Paragraph(vec![
                MdInline::TaskMarker(true),
                MdInline::Text("done".to_string()),
            ])]
        );

        let MdBlock::List {
            ordered: true,
            start,
            items,
        } = &doc.blocks[3]
        else {
            panic!("expected ordered list, got {:?}", doc.blocks[3]);
        };
        assert_eq!(*start, 1);
        assert_eq!(items.len(), 2);
        assert_eq!(
            items[0],
            vec![MdBlock::Paragraph(vec![MdInline::Text(
                "first".to_string()
            )])]
        );

        assert_eq!(
            doc.blocks[4],
            MdBlock::CodeBlock {
                language: "rust".to_string(),
                code: "fn main() {}\n".to_string(),
            }
        );

        let MdBlock::Quote(children) = &doc.blocks[5] else {
            panic!("expected quote, got {:?}", doc.blocks[5]);
        };
        assert_eq!(
            children,
            &vec![MdBlock::Paragraph(vec![MdInline::Text(
                "quote".to_string()
            )])]
        );

        let MdBlock::Table {
            alignments,
            head,
            rows,
        } = &doc.blocks[6]
        else {
            panic!("expected table, got {:?}", doc.blocks[6]);
        };
        assert_eq!(
            alignments,
            &vec![MdAlignment::Left, MdAlignment::Center, MdAlignment::Right]
        );
        assert_eq!(head.len(), 3);
        assert_eq!(head[0], vec![MdInline::Text("L".to_string())]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][2], vec![MdInline::Text("c".to_string())]);

        assert_eq!(doc.blocks[7], MdBlock::Rule);
    }

    #[test]
    fn markdown_renders_raw_html_as_literal_text() {
        let doc = parse_markdown("<script>alert(1)</script>\n\nHello <b>world</b>");
        assert!(doc.blocks.iter().any(|block| {
            matches!(block, MdBlock::Html(html) if html.contains("<script>alert(1)</script>"))
        }));
        assert!(doc.blocks.iter().any(|block| match block {
            MdBlock::Paragraph(inlines) => inlines.iter().any(|inline| {
                matches!(inline, MdInline::Html(html) if html == "<b>" || html == "</b>")
            }),
            _ => false,
        }));
    }

    #[test]
    fn markdown_bounds_fields_events_and_nesting_depth() {
        let long_url = format!(
            "https://example.com/{}",
            "a".repeat(MAX_CHAT_FIELD_BYTES * 2)
        );
        let doc = parse_markdown(&format!("[x]({long_url})"));
        let MdBlock::Paragraph(inlines) = &doc.blocks[0] else {
            panic!("expected paragraph, got {:?}", doc.blocks[0]);
        };
        let MdInline::Link { href, .. } = &inlines[0] else {
            panic!("expected link, got {:?}", inlines[0]);
        };
        assert!(href.len() <= MAX_CHAT_FIELD_BYTES);
        assert!(href.ends_with("… [truncated]"));

        let deep = format!("{}deep", "> ".repeat(MAX_MARKDOWN_DEPTH + 4));
        let doc = parse_markdown(&deep);
        assert_eq!(doc.blocks, vec![MdBlock::Plain(deep)]);

        let huge = "a\n\n".repeat(MAX_MARKDOWN_EVENTS / 2 + 10);
        let doc = parse_markdown(&huge);
        assert_eq!(doc.blocks, vec![MdBlock::Plain(huge)]);
    }

    #[test]
    fn chat_part_markdown_cache_reused_and_invalidated_on_stream() {
        let cfg = temp_config("markdown-cache");
        {
            let mut wb = Workbench::new_with_config(None, Some(cfg.clone()));
            wb.chat_messages.push(ChatMessage::assistant(
                "github.copilot.default".to_string(),
                None,
                55,
            ));
            wb.on_chat_part(
                55,
                ExtChatPart {
                    kind: "markdown".to_string(),
                    text: "Hello".to_string(),
                    ..Default::default()
                },
            );
            let first = wb.chat_messages[0].parts[0].markdown_doc();
            let again = wb.chat_messages[0].parts[0].markdown_doc();
            assert!(Arc::ptr_eq(&first, &again));
            assert_eq!(first.blocks.len(), 1);

            // Appended markdown invalidates the cache and reparses the part.
            wb.on_chat_part(
                55,
                ExtChatPart {
                    kind: "markdown".to_string(),
                    text: " world".to_string(),
                    ..Default::default()
                },
            );
            assert_eq!(wb.chat_messages[0].parts[0].text, "Hello world");
            assert!(wb.chat_messages[0].parts[0].markdown.is_none());
            let grown = wb.chat_messages[0].parts[0].markdown_doc();
            assert!(!Arc::ptr_eq(&first, &grown));
            assert_eq!(grown.blocks.len(), 1);

            // An empty append keeps the cached AST.
            wb.on_chat_part(
                55,
                ExtChatPart {
                    kind: "markdown".to_string(),
                    text: String::new(),
                    ..Default::default()
                },
            );
            let after_empty = wb.chat_messages[0].parts[0].markdown_doc();
            assert!(Arc::ptr_eq(&grown, &after_empty));

            // Progress updates replace the progress part without touching the
            // markdown cache.
            wb.on_chat_part(
                55,
                ExtChatPart {
                    kind: "progress".to_string(),
                    text: "Working".to_string(),
                    ..Default::default()
                },
            );
            wb.on_chat_part(
                55,
                ExtChatPart {
                    kind: "progress".to_string(),
                    text: "Still working".to_string(),
                    ..Default::default()
                },
            );
            assert_eq!(wb.chat_messages[0].parts.len(), 2);
            assert_eq!(wb.chat_messages[0].parts[1].text, "Still working");
            let after_progress = wb.chat_messages[0].parts[0].markdown_doc();
            assert!(Arc::ptr_eq(&grown, &after_progress));
        }
        let _ = std::fs::remove_dir_all(&cfg);
    }

    fn participant(id: &str) -> ChatParticipantEntry {
        ChatParticipantEntry {
            id: id.to_string(),
            name: id.rsplit('.').next().unwrap_or(id).to_string(),
            full_name: id.to_string(),
            description: String::new(),
            extension: Some("github.copilot-chat".to_string()),
            extension_name: "GitHub Copilot Chat".to_string(),
            commands: Vec::new(),
            is_default: false,
            locations: Vec::new(),
            modes: Vec::new(),
        }
    }

    #[test]
    fn chat_participant_locations_and_modes_filter_locations_and_modes() {
        let mut ask = participant("acme.lm.ask");
        ask.is_default = true;
        ask.locations = vec!["panel".to_string()];
        ask.modes = vec!["ask".to_string()];
        let mut edit = participant("acme.lm.edit");
        edit.is_default = true;
        edit.locations = vec!["panel".to_string()];
        edit.modes = vec!["edit".to_string()];
        let mut inline = participant("acme.lm.inline");
        inline.is_default = true;
        inline.locations = vec!["editor".to_string()];
        inline.modes = vec!["generate".to_string()];
        let mut terminal = participant("acme.lm.terminal");
        terminal.locations = vec!["terminal".to_string()];
        let mut both = participant("acme.lm.both");
        both.locations = vec!["panel".to_string(), "editor".to_string()];

        assert!(ask.supports_location("panel"));
        assert!(!ask.supports_location("editor"));
        assert!(inline.supports_location("editor"));
        assert!(!inline.supports_location("panel"));
        assert!(!terminal.supports_location("panel"));
        assert!(both.supports_location("panel"));
        assert!(both.supports_location("editor"));
        // Missing locations default to the panel; unknown raw locations map to
        // the panel like VS Code's ChatAgentLocation.fromRaw.
        let mut default_location = participant("acme.lm.default-location");
        assert!(default_location.supports_location("panel"));
        assert!(!default_location.supports_location("editor"));
        default_location.locations = vec!["unknown".to_string()];
        assert!(default_location.supports_location("panel"));

        assert!(ask.supports_mode(ChatMode::Ask));
        assert!(!ask.supports_mode(ChatMode::Edit));
        assert!(edit.supports_mode(ChatMode::Edit));
        assert!(!edit.supports_mode(ChatMode::Agent));
        let mut non_default = participant("acme.lm.non-default");
        assert!(non_default.supports_mode(ChatMode::Agent));
        non_default.is_default = true;
        assert!(non_default.supports_mode(ChatMode::Ask));
        assert!(!non_default.supports_mode(ChatMode::Agent));
        non_default.modes = vec!["agent".to_string()];
        assert!(non_default.supports_mode(ChatMode::Agent));
        assert!(!non_default.supports_mode(ChatMode::Ask));

        let participants = vec![ask, edit, inline, terminal, both];
        assert_eq!(
            chat_participant_for_mode(ChatMode::Ask, &participants).as_deref(),
            Some("acme.lm.ask")
        );
        assert_eq!(
            chat_participant_for_mode(ChatMode::Edit, &participants).as_deref(),
            Some("acme.lm.edit")
        );
        let panel_only = vec![participant("acme.lm.untyped")];
        assert_eq!(
            chat_participant_for_mode(ChatMode::Agent, &panel_only).as_deref(),
            Some("acme.lm.untyped")
        );
        let mut agent_participant = participant("acme.lm.custom");
        agent_participant.modes = vec!["agent".to_string()];
        assert_eq!(
            chat_mode_for_participant(&agent_participant),
            ChatMode::Agent
        );
    }

    #[test]
    fn chat_session_title_and_mode_mapping() {
        let user = ChatMessage::user("  Explain\n\tthe   cache  ", None);
        assert_eq!(
            chat_session_title_from_messages(&[user]),
            "Explain the cache"
        );
        assert_eq!(chat_session_title_from_messages(&[]), "New Chat");

        let long = ChatMessage::user(&"word ".repeat(30), None);
        let title = chat_session_title_from_messages(&[long]);
        assert!(title.ends_with('…'));
        assert_eq!(title.chars().count(), MAX_CHAT_TITLE_CHARS + 1);

        assert_eq!(
            chat_mode_from_participant("github.copilot.default"),
            ChatMode::Ask
        );
        assert_eq!(
            chat_mode_from_participant("github.copilot.editingSession2"),
            ChatMode::Edit
        );
        assert_eq!(
            chat_mode_from_participant("github.copilot.editsAgent"),
            ChatMode::Agent
        );

        let participants = vec![
            participant("github.copilot.editsAgent"),
            participant("github.copilot.editingSession2"),
            participant("github.copilot.default"),
        ];
        assert_eq!(
            chat_participant_for_mode(ChatMode::Ask, &participants).as_deref(),
            Some("github.copilot.default")
        );
        assert_eq!(
            chat_participant_for_mode(ChatMode::Edit, &participants).as_deref(),
            Some("github.copilot.editingSession2")
        );
        assert_eq!(
            chat_participant_for_mode(ChatMode::Agent, &participants).as_deref(),
            Some("github.copilot.editsAgent")
        );
    }

    #[test]
    fn chat_sessions_park_switch_and_delete() {
        let cfg = temp_config("sessions");
        {
            let mut wb = Workbench::new_with_config(None, Some(cfg.clone()));
            wb.chat_active_session_id = 1;
            wb.chat_session_counter = 1;
            wb.chat_messages = vec![ChatMessage::user("First question", None)];
            wb.chat_input = "draft one".to_string();
            wb.chat_participant = Some("github.copilot.default".to_string());
            wb.chat_mode = ChatMode::Agent;
            wb.chat_model = "GPT-4.1".to_string();

            wb.chat_new_session();
            assert_eq!(wb.chat_active_session_id, 2);
            assert!(wb.chat_messages.is_empty());
            assert!(wb.chat_input.is_empty());
            assert_eq!(wb.chat_sessions.len(), 1);
            assert_eq!(wb.chat_sessions[0].id, 1);
            assert_eq!(wb.chat_sessions[0].title, "First question");
            assert_eq!(wb.chat_sessions[0].mode, ChatMode::Agent);
            assert_eq!(wb.chat_sessions[0].model, "GPT-4.1");
            assert_eq!(wb.chat_sessions[0].input, "draft one");

            // Second session carries a request that completes while parked.
            wb.chat_messages = vec![
                ChatMessage::user("Second question", None),
                ChatMessage::assistant("github.copilot.default".to_string(), None, 9),
            ];
            wb.chat_active_request = Some(9);
            wb.chat_new_session();
            assert_eq!(wb.chat_sessions.len(), 2);
            assert_eq!(wb.chat_sessions[0].id, 2);
            assert_eq!(wb.chat_sessions[0].active_request, Some(9));

            wb.on_chat_part(
                9,
                ExtChatPart {
                    kind: "markdown".to_string(),
                    text: "Late reply".to_string(),
                    ..Default::default()
                },
            );
            let parked = wb.chat_sessions.iter().find(|s| s.id == 2).unwrap();
            assert_eq!(parked.messages[1].parts[0].text, "Late reply");
            assert!(wb.chat_messages.is_empty());

            wb.on_chat_done(9, true, None, false);
            assert_eq!(
                wb.chat_sessions
                    .iter()
                    .find(|s| s.id == 2)
                    .unwrap()
                    .active_request,
                None
            );

            // Switching parks the empty active session (no-op) and loads #1.
            wb.chat_switch_session(1);
            assert_eq!(wb.chat_active_session_id, 1);
            assert_eq!(wb.chat_messages[0].parts[0].text, "First question");
            assert_eq!(wb.chat_input, "draft one");
            assert_eq!(wb.chat_mode, ChatMode::Agent);
            assert_eq!(wb.chat_model, "GPT-4.1");
            assert_eq!(wb.chat_sessions.len(), 1);

            // Deleting the active session is refused; parked deletion works.
            wb.chat_delete_session(1);
            assert_eq!(wb.chat_sessions.len(), 1);
            wb.chat_delete_session(2);
            assert!(wb.chat_sessions.is_empty());
        }
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn chat_context_attaches_active_file_without_duplicates() {
        let cfg = temp_config("context");
        let file = cfg.join("demo.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let mut wb = Workbench::new_with_config(None, Some(cfg.clone()));
        wb.load_file(&file);
        wb.chat_add_active_file_context();
        wb.chat_add_active_file_context();
        assert_eq!(wb.chat_context.len(), 1);
        assert_eq!(wb.chat_context[0].label, "demo.rs");
        assert!(wb.chat_context[0].detail.ends_with("demo.rs"));
        let _ = std::fs::remove_dir_all(&cfg);
    }

    fn chat_ext_edit(path: &Path, start: (u32, u32), end: (u32, u32), text: &str) -> ExtWorkspaceTextEdit {
        ExtWorkspaceTextEdit {
            path: path.to_path_buf(),
            start: ExtPosition::new(start.0, start.1),
            end: ExtPosition::new(end.0, end.1),
            text: text.to_string(),
        }
    }

    fn chat_file_uri(path: &Path) -> String {
        format!("file://{}", path.display())
    }

    #[test]
    fn typed_chat_edit_parts_preserve_fields_and_validate_whole_parts() {
        let edit_path = PathBuf::from("/tmp/bucode-chat-edit-validate/demo.rs");
        let edit = chat_ext_edit(&edit_path, (0, 0), (0, 2), "hi");
        let op = ExtFileOperation::Create {
            path: edit_path.clone(),
            overwrite: false,
            ignore_if_exists: true,
        };
        let raw = ExtChatPart {
            kind: "workspaceEdit".to_string(),
            text: "changed demo.rs".to_string(),
            uri: Some(chat_file_uri(&edit_path)),
            is_done: true,
            edits: vec![edit.clone()],
            file_operations: vec![op.clone()],
            ..Default::default()
        };
        let part = ChatPart::from(raw.clone());
        assert_eq!(part.kind, "workspaceEdit");
        assert_eq!(part.text, "changed demo.rs");
        assert!(part.is_done);
        assert_eq!(part.edits, vec![edit.clone()]);
        assert_eq!(part.file_operations, vec![op.clone()]);
        assert_eq!(part.edit_status, ChatEditStatus::Pending);
        assert!(part.edit_error.is_none());
        assert!(validated_chat_part(raw).is_some());

        let text_raw = ExtChatPart {
            kind: "textEdit".to_string(),
            uri: Some(chat_file_uri(&edit_path)),
            edits: vec![edit.clone()],
            ..Default::default()
        };
        assert!(validated_chat_part(text_raw).is_some());

        // textEdit requires a valid file target URI.
        for uri in [
            None,
            Some("untitled:Untitled-1".to_string()),
            Some("vscode://remote/file.rs".to_string()),
            Some("relative/file.rs".to_string()),
            Some("file://".to_string()),
        ] {
            let bad = ExtChatPart {
                kind: "textEdit".to_string(),
                uri,
                edits: vec![edit.clone()],
                ..Default::default()
            };
            assert!(validated_chat_part(bad).is_none());
        }

        // workspaceEdit validates any present URI with the same file-target
        // policy: non-file and oversized URIs drop the whole part instead of
        // truncating or accepting it.
        let oversized_uri = format!("file:///{}", "a".repeat(MAX_CHAT_PART_EDIT_URI_BYTES));
        for uri in [
            "untitled:Untitled-1".to_string(),
            "vscode://remote/file.rs".to_string(),
            "relative/file.rs".to_string(),
            "file://".to_string(),
            oversized_uri,
        ] {
            let bad = ExtChatPart {
                kind: "workspaceEdit".to_string(),
                uri: Some(uri),
                edits: vec![edit.clone()],
                ..Default::default()
            };
            assert!(validated_chat_part(bad).is_none());
        }
        assert!(validated_chat_part(ExtChatPart {
            kind: "workspaceEdit".to_string(),
            uri: Some(chat_file_uri(&edit_path)),
            edits: vec![edit.clone()],
            ..Default::default()
        })
        .is_some());

        // Empty edit parts, including an isDone-only marker, are skipped.
        for kind in ["textEdit", "workspaceEdit"] {
            let empty = ExtChatPart {
                kind: kind.to_string(),
                uri: Some(chat_file_uri(&edit_path)),
                is_done: true,
                ..Default::default()
            };
            assert!(validated_chat_part(empty).is_none());
        }

        // Non-edit parts may not smuggle edit payloads.
        assert!(validated_chat_part(ExtChatPart {
            kind: "markdown".to_string(),
            text: "hi".to_string(),
            edits: vec![edit.clone()],
            ..Default::default()
        })
        .is_none());
        assert!(validated_chat_part(ExtChatPart {
            kind: "progress".to_string(),
            text: "done".to_string(),
            file_operations: vec![op.clone()],
            ..Default::default()
        })
        .is_none());

        // Whole-part limits reject rather than truncate.
        let too_many_edits = ExtChatPart {
            kind: "workspaceEdit".to_string(),
            edits: vec![edit.clone(); MAX_CHAT_PART_EDITS + 1],
            ..Default::default()
        };
        assert!(validated_chat_part(too_many_edits).is_none());
        let too_many_ops = ExtChatPart {
            kind: "workspaceEdit".to_string(),
            file_operations: vec![op.clone(); MAX_CHAT_PART_FILE_OPS + 1],
            ..Default::default()
        };
        assert!(validated_chat_part(too_many_ops).is_none());
        let huge_text = chat_ext_edit(
            &edit_path,
            (0, 0),
            (0, 1),
            &"x".repeat(MAX_CHAT_PART_EDIT_TEXT_BYTES + 1),
        );
        assert!(validated_chat_part(ExtChatPart {
            kind: "workspaceEdit".to_string(),
            edits: vec![huge_text],
            ..Default::default()
        })
        .is_none());
        let long_path = PathBuf::from(format!("/{}", "a".repeat(MAX_CHAT_PART_PATH_BYTES)));
        assert!(validated_chat_part(ExtChatPart {
            kind: "workspaceEdit".to_string(),
            edits: vec![chat_ext_edit(&long_path, (0, 0), (0, 0), "x")],
            ..Default::default()
        })
        .is_none());
        assert!(validated_chat_part(ExtChatPart {
            kind: "workspaceEdit".to_string(),
            edits: vec![chat_ext_edit(Path::new("relative.rs"), (0, 0), (0, 0), "x")],
            ..Default::default()
        })
        .is_none());
        assert!(validated_chat_part(ExtChatPart {
            kind: "workspaceEdit".to_string(),
            edits: vec![chat_ext_edit(&edit_path, (2, 0), (1, 0), "x")],
            ..Default::default()
        })
        .is_none());

        // File-op-only edits are valid cards too.
        assert!(validated_chat_part(ExtChatPart {
            kind: "workspaceEdit".to_string(),
            file_operations: vec![ExtFileOperation::Rename {
                old_path: edit_path.clone(),
                new_path: edit_path.with_file_name("moved.rs"),
                overwrite: false,
                ignore_if_exists: false,
            }],
            ..Default::default()
        })
        .is_some());
    }

    #[test]
    fn chat_edit_base_versions_capture_open_docs_only() {
        let cfg = temp_config("edit-base-versions");
        let root = cfg.join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let open_file = root.join("open.rs");
        let other_file = root.join("other.rs");
        std::fs::write(&open_file, "open\n").unwrap();
        std::fs::write(&other_file, "other\n").unwrap();
        let mut wb = Workbench::new_with_config(Some(&root), Some(cfg.join("config")));
        wb.load_file(&open_file);
        assert_eq!(wb.docs.len(), 1);
        let version = wb.docs[0].doc.version;
        let key = canonical_path_key(&open_file);
        let base = wb.capture_chat_edit_base_versions(
            &[
                chat_ext_edit(&open_file, (0, 0), (0, 0), "x"),
                chat_ext_edit(&open_file, (0, 1), (0, 1), "y"),
                chat_ext_edit(&other_file, (0, 0), (0, 0), "z"),
            ],
            &[],
        );
        assert_eq!(base, vec![(key, version)]);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn chat_edit_base_versions_capture_directory_targets() {
        let cfg = temp_config("edit-base-dir");
        let root = cfg.join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let src = root.join("src");
        let nested = src.join("nested");
        let moved = root.join("moved");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(&moved).unwrap();
        let a = nested.join("a.rs");
        let b = src.join("b.rs");
        let other = root.join("other.rs");
        let existing = moved.join("existing.rs");
        for (path, text) in [
            (&a, "a\n"),
            (&b, "b\n"),
            (&other, "other\n"),
            (&existing, "existing\n"),
        ] {
            std::fs::write(path, text).unwrap();
        }
        let mut wb = Workbench::new_with_config(Some(&root), Some(cfg.join("config")));
        wb.load_file(&a);
        wb.load_file(&b);
        wb.load_file(&other);
        wb.load_file(&existing);
        let key = |path: &Path| canonical_path_key(path);
        let version = |path: &Path| {
            wb.docs
                .iter()
                .find(|open| {
                    open.doc
                        .path
                        .as_ref()
                        .is_some_and(|open_path| canonical_path_key(open_path) == path)
                })
                .unwrap()
                .doc
                .version
        };
        let key_a = key(&a);
        let key_b = key(&b);
        let key_existing = key(&existing);

        // Directory Delete captures every open document under the target.
        let delete = wb.capture_chat_edit_base_versions(
            &[],
            &[ExtFileOperation::Delete {
                path: src.clone(),
                recursive: true,
                ignore_if_not_exists: false,
            }],
        );
        assert_eq!(
            delete,
            vec![
                (key_a.clone(), version(&key_a)),
                (key_b.clone(), version(&key_b)),
            ]
        );

        // Directory Rename covers open documents under both old and new paths.
        let rename = wb.capture_chat_edit_base_versions(
            &[],
            &[ExtFileOperation::Rename {
                old_path: src.clone(),
                new_path: moved.clone(),
                overwrite: false,
                ignore_if_exists: false,
            }],
        );
        assert_eq!(
            rename,
            vec![
                (key_a.clone(), version(&key_a)),
                (key_b.clone(), version(&key_b)),
                (key_existing.clone(), version(&key_existing)),
            ]
        );
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn chat_edit_apply_reject_stale_outside_and_parked_session() {
        let cfg = temp_config("edit-apply");
        let root = cfg.join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let file = root.join("demo.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let outside = cfg.join("outside.txt");
        std::fs::write(&outside, "outside\n").unwrap();
        let config = cfg.join("config");

        Application::headless().run(|cx| {
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(900.0), px(650.0)),
                })),
                ..Default::default()
            };
            let h = cx
                .open_window(opts, |_, cx| {
                    cx.new(|_| Workbench::new_with_config(Some(&root), Some(config.clone())))
                })
                .unwrap();
            h.root()
                .update(cx, |wb, cx| {
                    wb.load_file(&file);
                    assert_eq!(wb.docs.len(), 1);
                    wb.status_message = Some("global status stays".to_string());

                    let edit_part = |_request_id: i64, path: &Path| ExtChatPart {
                        kind: "textEdit".to_string(),
                        uri: Some(chat_file_uri(path)),
                        edits: vec![chat_ext_edit(path, (0, 0), (0, 2), "pub ")],
                        ..Default::default()
                    };

                    // Apply: mutates the open buffer once, keeps disk untouched,
                    // forms one undo step, and leaves the status bar alone.
                    wb.chat_messages.push(ChatMessage::assistant(
                        "acme.chat".to_string(),
                        None,
                        101,
                    ));
                    wb.on_chat_part(101, edit_part(101, &file));
                    let card = &wb.chat_messages[0].parts[0];
                    assert_eq!(card.edit_status, ChatEditStatus::Pending);
                    let id = card.edit_id.expect("edit id assigned");
                    assert_eq!(card.base_versions.len(), 1);
                    assert_eq!(card.base_versions[0].1, wb.docs[0].doc.version);
                    wb.apply_chat_edit(id, cx);
                    assert_eq!(
                        wb.chat_messages[0].parts[0].edit_status,
                        ChatEditStatus::Applied
                    );
                    assert!(wb.chat_messages[0].parts[0].edit_error.is_none());
                    assert_eq!(wb.docs[0].doc.text(), "pub  main() {}\n");
                    assert_eq!(std::fs::read_to_string(&file).unwrap(), "fn main() {}\n");
                    assert_eq!(
                        wb.status_message.as_deref(),
                        Some("global status stays")
                    );
                    assert!(wb.docs[0].doc.undo());
                    assert_eq!(wb.docs[0].doc.text(), "fn main() {}\n");

                    // Reject: terminal, and applying afterwards is a no-op.
                    wb.chat_messages.push(ChatMessage::assistant(
                        "acme.chat".to_string(),
                        None,
                        102,
                    ));
                    wb.on_chat_part(102, edit_part(102, &file));
                    let reject_id = wb.chat_messages[1].parts[0].edit_id.unwrap();
                    wb.reject_chat_edit(reject_id, cx);
                    assert_eq!(
                        wb.chat_messages[1].parts[0].edit_status,
                        ChatEditStatus::Rejected
                    );
                    let before = wb.docs[0].doc.text();
                    wb.apply_chat_edit(reject_id, cx);
                    assert_eq!(wb.docs[0].doc.text(), before);
                    assert_eq!(
                        wb.chat_messages[1].parts[0].edit_status,
                        ChatEditStatus::Rejected
                    );

                    // Stale open document: fails locally before any mutation.
                    wb.chat_messages.push(ChatMessage::assistant(
                        "acme.chat".to_string(),
                        None,
                        103,
                    ));
                    wb.on_chat_part(103, edit_part(103, &file));
                    let stale_id = wb.chat_messages[2].parts[0].edit_id.unwrap();
                    wb.docs[0].doc.apply_edit(
                        crate::model::document::Position::new(0, 0),
                        crate::model::document::Position::new(0, 0),
                        "// changed\n",
                    );
                    let changed = wb.docs[0].doc.text();
                    wb.apply_chat_edit(stale_id, cx);
                    let stale = &wb.chat_messages[2].parts[0];
                    assert_eq!(stale.edit_status, ChatEditStatus::Failed);
                    assert!(stale
                        .edit_error
                        .as_deref()
                        .is_some_and(|e| e.contains("stale")));
                    assert_eq!(wb.docs[0].doc.text(), changed);
                    assert_eq!(
                        wb.status_message.as_deref(),
                        Some("global status stays")
                    );

                    // Outside the workspace: rejected by containment check.
                    wb.chat_messages.push(ChatMessage::assistant(
                        "acme.chat".to_string(),
                        None,
                        104,
                    ));
                    wb.on_chat_part(104, edit_part(104, &outside));
                    let outside_id = wb.chat_messages[3].parts[0].edit_id.unwrap();
                    wb.apply_chat_edit(outside_id, cx);
                    let outside_card = &wb.chat_messages[3].parts[0];
                    assert_eq!(outside_card.edit_status, ChatEditStatus::Failed);
                    assert!(outside_card
                        .edit_error
                        .as_deref()
                        .is_some_and(|e| e.contains("escapes workspace")));
                    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside\n");
                    assert_eq!(
                        wb.status_message.as_deref(),
                        Some("global status stays")
                    );

                    // Parked session: stored edit id still finds the card and
                    // applies it after switching away.
                    wb.chat_messages.push(ChatMessage::assistant(
                        "acme.chat".to_string(),
                        None,
                        105,
                    ));
                    let parked_edit = ExtChatPart {
                        kind: "textEdit".to_string(),
                        uri: Some(chat_file_uri(&file)),
                        edits: vec![chat_ext_edit(&file, (0, 0), (0, 2), "fn ")],
                        ..Default::default()
                    };
                    // Restore the document before capturing a fresh base.
                    wb.docs[0].doc.undo();
                    wb.on_chat_part(105, parked_edit);
                    let parked_id = wb.chat_messages[4].parts[0].edit_id.unwrap();
                    wb.chat_new_session();
                    assert!(wb.chat_messages.is_empty());
                    assert!(wb.chat_sessions.iter().any(|session| session
                        .messages
                        .iter()
                        .any(|msg| msg.parts.iter().any(|part| part.edit_id
                            == Some(parked_id)))));
                    wb.apply_chat_edit(parked_id, cx);
                    let parked = wb
                        .chat_sessions
                        .iter()
                        .flat_map(|session| session.messages.iter())
                        .flat_map(|msg| msg.parts.iter())
                        .find(|part| part.edit_id == Some(parked_id))
                        .unwrap();
                    assert_eq!(parked.edit_status, ChatEditStatus::Applied);
                    assert_eq!(wb.status_message.as_deref(), Some("global status stays"));

                    // Closed document: fails stale and does not touch disk.
                    wb.chat_messages.push(ChatMessage::assistant(
                        "acme.chat".to_string(),
                        None,
                        106,
                    ));
                    wb.docs[0].doc.undo();
                    wb.on_chat_part(
                        106,
                        ExtChatPart {
                            kind: "textEdit".to_string(),
                            uri: Some(chat_file_uri(&file)),
                            edits: vec![chat_ext_edit(&file, (0, 0), (0, 2), "pub ")],
                            ..Default::default()
                        },
                    );
                    let closed_id = wb.chat_messages.last().unwrap().parts[0]
                        .edit_id
                        .unwrap();
                    wb.docs.clear();
                    wb.active = None;
                    wb.apply_chat_edit(closed_id, cx);
                    let closed = &wb.chat_messages.last().unwrap().parts[0];
                    assert_eq!(closed.edit_status, ChatEditStatus::Failed);
                    assert!(closed
                        .edit_error
                        .as_deref()
                        .is_some_and(|e| e.contains("no longer open")));
                    assert_eq!(std::fs::read_to_string(&file).unwrap(), "fn main() {}\n");
                });
        });
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn chat_edit_directory_ops_reject_changed_open_docs() {
        let cfg = temp_config("edit-dir-stale");
        let root = cfg.join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let src = root.join("src");
        let nested = src.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let file = nested.join("demo.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let moved = root.join("moved");
        let config = cfg.join("config");

        Application::headless().run(|cx| {
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(900.0), px(650.0)),
                })),
                ..Default::default()
            };
            let h = cx
                .open_window(opts, |_, cx| {
                    cx.new(|_| Workbench::new_with_config(Some(&root), Some(config.clone())))
                })
                .unwrap();
            h.root()
                .update(cx, |wb, cx| {
                    wb.load_file(&file);
                    wb.status_message = Some("global status stays".to_string());
                    let key = canonical_path_key(&file);

                    // Directory Delete captures the open doc under its target
                    // and rejects once that doc changes after receipt.
                    wb.chat_messages.push(ChatMessage::assistant(
                        "acme.chat".to_string(),
                        None,
                        201,
                    ));
                    wb.on_chat_part(
                        201,
                        ExtChatPart {
                            kind: "workspaceEdit".to_string(),
                            file_operations: vec![ExtFileOperation::Delete {
                                path: src.clone(),
                                recursive: true,
                                ignore_if_not_exists: false,
                            }],
                            ..Default::default()
                        },
                    );
                    let card = &wb.chat_messages[0].parts[0];
                    assert_eq!(
                        card.base_versions,
                        vec![(key.clone(), wb.docs[0].doc.version)]
                    );
                    assert_eq!(card.base_instances.len(), 1);
                    let delete_id = card.edit_id.unwrap();
                    wb.docs[0].doc.apply_edit(
                        crate::model::document::Position::new(0, 0),
                        crate::model::document::Position::new(0, 0),
                        "// changed\n",
                    );
                    let changed = wb.docs[0].doc.text();
                    wb.apply_chat_edit(delete_id, cx);
                    let card = &wb.chat_messages[0].parts[0];
                    assert_eq!(card.edit_status, ChatEditStatus::Failed);
                    assert!(card
                        .edit_error
                        .as_deref()
                        .is_some_and(|e| e.contains("changed since it was proposed")));
                    assert_eq!(wb.docs[0].doc.text(), changed);
                    assert!(src.is_dir());
                    assert_eq!(std::fs::read_to_string(&file).unwrap(), "fn main() {}\n");
                    assert_eq!(
                        wb.status_message.as_deref(),
                        Some("global status stays")
                    );

                    // Directory Rename rejects the same stale condition and
                    // leaves both old and destination paths untouched.
                    wb.chat_messages.push(ChatMessage::assistant(
                        "acme.chat".to_string(),
                        None,
                        202,
                    ));
                    wb.on_chat_part(
                        202,
                        ExtChatPart {
                            kind: "workspaceEdit".to_string(),
                            file_operations: vec![ExtFileOperation::Rename {
                                old_path: src.clone(),
                                new_path: moved.clone(),
                                overwrite: false,
                                ignore_if_exists: false,
                            }],
                            ..Default::default()
                        },
                    );
                    let card = &wb.chat_messages[1].parts[0];
                    assert_eq!(
                        card.base_versions,
                        vec![(key, wb.docs[0].doc.version)]
                    );
                    let rename_id = card.edit_id.unwrap();
                    wb.docs[0].doc.apply_edit(
                        crate::model::document::Position::new(0, 0),
                        crate::model::document::Position::new(0, 0),
                        "// changed again\n",
                    );
                    let changed_again = wb.docs[0].doc.text();
                    wb.apply_chat_edit(rename_id, cx);
                    let card = &wb.chat_messages[1].parts[0];
                    assert_eq!(card.edit_status, ChatEditStatus::Failed);
                    assert!(card
                        .edit_error
                        .as_deref()
                        .is_some_and(|e| e.contains("changed since it was proposed")));
                    assert_eq!(wb.docs[0].doc.text(), changed_again);
                    assert!(src.is_dir());
                    assert!(!moved.exists());
                    assert_eq!(std::fs::read_to_string(&file).unwrap(), "fn main() {}\n");
                    assert_eq!(
                        wb.status_message.as_deref(),
                        Some("global status stays")
                    );
                });
        });
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn chat_edit_rejects_reopened_document_at_same_version() {
        let cfg = temp_config("edit-reopen");
        let root = cfg.join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let file = root.join("demo.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let config = cfg.join("config");

        Application::headless().run(|cx| {
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(900.0), px(650.0)),
                })),
                ..Default::default()
            };
            let h = cx
                .open_window(opts, |_, cx| {
                    cx.new(|_| Workbench::new_with_config(Some(&root), Some(config.clone())))
                })
                .unwrap();
            h.root()
                .update(cx, |wb, cx| {
                    wb.load_file(&file);
                    assert_eq!(wb.docs[0].doc.version, 0);
                    wb.chat_messages.push(ChatMessage::assistant(
                        "acme.chat".to_string(),
                        None,
                        301,
                    ));
                    wb.on_chat_part(
                        301,
                        ExtChatPart {
                            kind: "textEdit".to_string(),
                            uri: Some(chat_file_uri(&file)),
                            edits: vec![chat_ext_edit(&file, (0, 0), (0, 2), "pub ")],
                            ..Default::default()
                        },
                    );
                    let card = &wb.chat_messages[0].parts[0];
                    assert_eq!(card.base_versions.len(), 1);
                    assert_eq!(card.base_versions[0].1, 0);
                    assert_eq!(card.base_instances.len(), 1);
                    let id = card.edit_id.unwrap();

                    // Close and reopen: a fresh open-document instance at the
                    // same version 0 must still invalidate the card.
                    wb.docs.clear();
                    wb.active = None;
                    wb.load_file(&file);
                    assert_eq!(wb.docs.len(), 1);
                    assert_eq!(wb.docs[0].doc.version, 0);

                    wb.apply_chat_edit(id, cx);
                    let card = &wb.chat_messages[0].parts[0];
                    assert_eq!(card.edit_status, ChatEditStatus::Failed);
                    assert!(card
                        .edit_error
                        .as_deref()
                        .is_some_and(|e| e.contains("closed and reopened")));
                    assert_eq!(wb.docs[0].doc.text(), "fn main() {}\n");
                    assert_eq!(std::fs::read_to_string(&file).unwrap(), "fn main() {}\n");
                });
        });
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn chat_edit_rejects_documents_opened_after_receipt_in_scope() {
        let cfg = temp_config("edit-new-open");
        let root = cfg.join("ws");
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let root = root.canonicalize().unwrap();
        let src = root.join("src");
        let a = src.join("a.rs");
        let demo = root.join("demo.rs");
        let other = root.join("other.rs");
        let new_file = root.join("new.rs");
        std::fs::write(&a, "a\n").unwrap();
        std::fs::write(&demo, "fn main() {}\n").unwrap();
        std::fs::write(&other, "other\n").unwrap();
        let config = cfg.join("config");

        Application::headless().run(|cx| {
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(900.0), px(650.0)),
                })),
                ..Default::default()
            };
            let h = cx
                .open_window(opts, |_, cx| {
                    cx.new(|_| Workbench::new_with_config(Some(&root), Some(config.clone())))
                })
                .unwrap();
            h.root()
                .update(cx, |wb, cx| {
                    // Exact Create target opened after receipt: rejected
                    // before overwriting the newly opened file.
                    wb.chat_messages.push(ChatMessage::assistant(
                        "acme.chat".to_string(),
                        None,
                        401,
                    ));
                    wb.on_chat_part(
                        401,
                        ExtChatPart {
                            kind: "workspaceEdit".to_string(),
                            file_operations: vec![ExtFileOperation::Create {
                                path: new_file.clone(),
                                overwrite: true,
                                ignore_if_exists: false,
                            }],
                            ..Default::default()
                        },
                    );
                    let id = wb.chat_messages[0].parts[0].edit_id.unwrap();
                    assert!(wb.chat_messages[0].parts[0].base_versions.is_empty());
                    std::fs::write(&new_file, "keep\n").unwrap();
                    wb.load_file(&new_file);
                    wb.apply_chat_edit(id, cx);
                    let card = &wb.chat_messages[0].parts[0];
                    assert_eq!(card.edit_status, ChatEditStatus::Failed);
                    assert!(card
                        .edit_error
                        .as_deref()
                        .is_some_and(|e| e.contains("opened after it was proposed")));
                    assert_eq!(std::fs::read_to_string(&new_file).unwrap(), "keep\n");
                    assert_eq!(wb.docs[0].doc.text(), "keep\n");

                    // Subtree Delete target opened after receipt: rejected
                    // before deleting the directory.
                    wb.chat_messages.push(ChatMessage::assistant(
                        "acme.chat".to_string(),
                        None,
                        402,
                    ));
                    wb.on_chat_part(
                        402,
                        ExtChatPart {
                            kind: "workspaceEdit".to_string(),
                            file_operations: vec![ExtFileOperation::Delete {
                                path: src.clone(),
                                recursive: true,
                                ignore_if_not_exists: false,
                            }],
                            ..Default::default()
                        },
                    );
                    let id = wb.chat_messages[1].parts[0].edit_id.unwrap();
                    assert!(wb.chat_messages[1].parts[0].base_versions.is_empty());
                    wb.load_file(&a);
                    wb.apply_chat_edit(id, cx);
                    let card = &wb.chat_messages[1].parts[0];
                    assert_eq!(card.edit_status, ChatEditStatus::Failed);
                    assert!(card
                        .edit_error
                        .as_deref()
                        .is_some_and(|e| e.contains("opened after it was proposed")));
                    assert_eq!(std::fs::read_to_string(&a).unwrap(), "a\n");
                    assert!(src.is_dir());
                    assert_eq!(wb.docs[1].doc.text(), "a\n");

                    // A document opened outside the payload scope does not
                    // block a valid edit.
                    wb.chat_messages.push(ChatMessage::assistant(
                        "acme.chat".to_string(),
                        None,
                        403,
                    ));
                    wb.on_chat_part(
                        403,
                        ExtChatPart {
                            kind: "textEdit".to_string(),
                            uri: Some(chat_file_uri(&demo)),
                            edits: vec![chat_ext_edit(&demo, (0, 0), (0, 2), "pub ")],
                            ..Default::default()
                        },
                    );
                    let id = wb.chat_messages[2].parts[0].edit_id.unwrap();
                    wb.load_file(&other);
                    wb.apply_chat_edit(id, cx);
                    assert_eq!(
                        wb.chat_messages[2].parts[0].edit_status,
                        ChatEditStatus::Applied
                    );
                    assert_eq!(
                        std::fs::read_to_string(&demo).unwrap(),
                        "pub  main() {}\n"
                    );
                    assert_eq!(std::fs::read_to_string(&other).unwrap(), "other\n");
                });
        });
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn chat_edit_directory_rename_applies_and_groups_undo_once() {
        let cfg = temp_config("edit-dir-rename");
        let root = cfg.join("ws");
        let src = root.join("src");
        std::fs::create_dir_all(src.join("nested")).unwrap();
        let root = root.canonicalize().unwrap();
        let src = root.join("src");
        let file = src.join("nested").join("demo.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let moved = root.join("moved");
        let moved_file = moved.join("nested").join("demo.rs");
        let config = cfg.join("config");

        Application::headless().run(|cx| {
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(900.0), px(650.0)),
                })),
                ..Default::default()
            };
            let h = cx
                .open_window(opts, |_, cx| {
                    cx.new(|_| Workbench::new_with_config(Some(&root), Some(config.clone())))
                })
                .unwrap();
            h.root()
                .update(cx, |wb, cx| {
                    wb.load_file(&file);
                    wb.status_message = Some("global status stays".to_string());
                    wb.chat_messages.push(ChatMessage::assistant(
                        "acme.chat".to_string(),
                        None,
                        501,
                    ));
                    wb.on_chat_part(
                        501,
                        ExtChatPart {
                            kind: "workspaceEdit".to_string(),
                            file_operations: vec![ExtFileOperation::Rename {
                                old_path: src.clone(),
                                new_path: moved.clone(),
                                overwrite: false,
                                ignore_if_exists: false,
                            }],
                            edits: vec![
                                chat_ext_edit(&file, (0, 0), (0, 0), "pub "),
                                chat_ext_edit(&file, (0, 3), (0, 7), "main2"),
                            ],
                            ..Default::default()
                        },
                    );
                    let card = &wb.chat_messages[0].parts[0];
                    assert_eq!(
                        card.base_versions,
                        vec![(canonical_path_key(&file), wb.docs[0].doc.version)]
                    );
                    assert_eq!(card.base_instances.len(), 1);
                    let id = card.edit_id.unwrap();

                    wb.apply_chat_edit(id, cx);
                    assert_eq!(
                        wb.chat_messages[0].parts[0].edit_status,
                        ChatEditStatus::Applied
                    );
                    assert!(wb.chat_messages[0].parts[0].edit_error.is_none());
                    assert_eq!(wb.docs.len(), 1);
                    assert_eq!(
                        wb.docs[0].doc.path.as_deref(),
                        Some(moved_file.as_path())
                    );
                    assert_eq!(wb.docs[0].doc.text(), "pub fn main2() {}\n");
                    assert!(!src.exists());
                    assert_eq!(
                        std::fs::read_to_string(&moved_file).unwrap(),
                        "fn main() {}\n"
                    );
                    assert_eq!(
                        wb.status_message.as_deref(),
                        Some("global status stays")
                    );
                    // Both text edits in one chat edit form one undo step.
                    assert!(wb.docs[0].doc.undo());
                    assert_eq!(wb.docs[0].doc.text(), "fn main() {}\n");
                    assert!(!wb.docs[0].doc.undo());
                });
        });
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn chat_edit_done_only_changes_pending_cards() {
        let cfg = temp_config("edit-done");
        let path = PathBuf::from("/tmp/bucode-chat-edit-done/demo.rs");
        let mut wb = Workbench::new_with_config(None, Some(cfg.clone()));
        let part = || ExtChatPart {
            kind: "textEdit".to_string(),
            uri: Some(chat_file_uri(&path)),
            edits: vec![chat_ext_edit(&path, (0, 0), (0, 0), "x")],
            ..Default::default()
        };
        wb.chat_messages
            .push(ChatMessage::assistant("acme.chat".to_string(), None, 7));
        wb.on_chat_part(7, part());
        wb.on_chat_part(7, part());
        let ids: Vec<u64> = wb.chat_messages[0]
            .parts
            .iter()
            .filter_map(|p| p.edit_id)
            .collect();
        assert_eq!(ids.len(), 2);
        wb.chat_messages[0].parts[0].edit_status = ChatEditStatus::Applied;
        wb.status_message = Some("global status stays".to_string());
        wb.on_chat_done(7, true, None, true);
        assert_eq!(
            wb.status_message.as_deref(),
            Some("Chat request cancelled")
        );
        let find = |wb: &Workbench, id: u64| -> ChatEditStatus {
            wb.chat_messages[0]
                .parts
                .iter()
                .find(|p| p.edit_id == Some(id))
                .unwrap()
                .edit_status
        };
        assert_eq!(find(&wb, ids[0]), ChatEditStatus::Applied);
        assert_eq!(find(&wb, ids[1]), ChatEditStatus::Cancelled);

        wb.chat_messages
            .push(ChatMessage::assistant("acme.chat".to_string(), None, 8));
        wb.on_chat_part(8, part());
        wb.on_chat_part(8, part());
        let ids: Vec<u64> = wb.chat_messages[1]
            .parts
            .iter()
            .filter_map(|p| p.edit_id)
            .collect();
        wb.chat_messages[1].parts[0].edit_status = ChatEditStatus::Rejected;
        wb.on_chat_done(8, false, Some("backend error".to_string()), false);
        let second = &wb.chat_messages[1].parts;
        assert_eq!(
            second
                .iter()
                .find(|p| p.edit_id == Some(ids[0]))
                .unwrap()
                .edit_status,
            ChatEditStatus::Rejected
        );
        let failed = second
            .iter()
            .find(|p| p.edit_id == Some(ids[1]))
            .unwrap();
        assert_eq!(failed.edit_status, ChatEditStatus::Failed);
        assert_eq!(failed.edit_error.as_deref(), Some("backend error"));
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn chat_edit_display_path_sanitizes_control_chars_and_shortens() {
        let root = Path::new("/tmp/bucode-ws");
        let path = Path::new("/tmp/bucode-ws/src/\u{1b}[31mevil\nname.rs");
        let display = chat_edit_display_path(path, Some(root));
        assert_eq!(display, "src/ [31mevil name.rs");
        assert!(!display.chars().any(char::is_control));

        let long = format!("/tmp/bucode-ws/{}", "a".repeat(400));
        let shortened = chat_edit_display_path(Path::new(&long), Some(root));
        assert!(shortened.ends_with('\u{2026}'));
        assert!(shortened.chars().count() <= 241);

        let display = chat_edit_display_path(Path::new("/outside/\u{7f}dir/file.rs"), None);
        assert_eq!(display, "/outside/ dir/file.rs");
        assert!(!display.chars().any(char::is_control));
    }

    #[test]
    fn chat_edit_card_renders_metadata_ids_and_actions() {
        let cfg = temp_config("edit-render");
        let root = cfg.join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let file = root.join("demo.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let config = cfg.join("config");
        let created = root.join("new.rs");

        Application::headless().run(|cx| {
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(1100.0), px(760.0)),
                })),
                ..Default::default()
            };
            let h = cx
                .open_window(opts, |_, cx| {
                    cx.new(|_| Workbench::new_with_config(Some(&root), Some(config.clone())))
                })
                .unwrap();
            let w = h.id;
            h.root()
                .update(cx, |wb, _cx| {
                    wb.load_file(&file);
                    wb.chat_sidebar_visible = true;
                    wb.chat_messages.push(ChatMessage::assistant(
                        "acme.chat".to_string(),
                        None,
                        91,
                    ));
                    wb.on_chat_part(
                        91,
                        ExtChatPart {
                            kind: "workspaceEdit".to_string(),
                            edits: vec![chat_ext_edit(&file, (0, 0), (0, 2), "pub ")],
                            file_operations: vec![ExtFileOperation::Create {
                                path: created.clone(),
                                overwrite: false,
                                ignore_if_exists: false,
                            }],
                            ..Default::default()
                        },
                    );
                });
            for _ in 0..3 {
                cx.run_pending();
                cx.draw(w);
            }
            assert!(cx.element_bounds(w, "chat-part-0-0").is_some());
            assert!(cx.element_bounds(w, "chat-part-0-0-edit-status").is_some());
            assert!(cx.element_bounds(w, "chat-part-0-0-edit-file-0").is_some());
            assert!(cx.element_bounds(w, "chat-part-0-0-edit-op-0").is_some());
            assert!(cx.element_bounds(w, "chat-part-0-0-edit-apply").is_some());
            assert!(cx.element_bounds(w, "chat-part-0-0-edit-reject").is_some());
            assert!(cx.element_bounds(w, "chat-part-0-0-edit-error").is_none());

            h.root()
                .update(cx, |wb, cx| {
                    let id = wb.chat_messages[0].parts[0].edit_id.unwrap();
                    wb.reject_chat_edit(id, cx);
                });
            for _ in 0..3 {
                cx.run_pending();
                cx.draw(w);
            }
            assert!(cx.element_bounds(w, "chat-part-0-0").is_some());
            assert!(cx.element_bounds(w, "chat-part-0-0-edit-apply").is_none());
            assert!(cx.element_bounds(w, "chat-part-0-0-edit-reject").is_none());
        });
        let _ = std::fs::remove_dir_all(&cfg);
    }
}
