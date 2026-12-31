use crate::source_link::SourceLocation;
use crate::tui::style;
use pulldown_cmark::{Alignment, CodeBlockKind, CowStr, Event, Options, Parser, Tag, TagEnd};
use ratatui::buffer::CellWidth;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use two_face::re_exports::syntect::easy::HighlightLines;
use two_face::re_exports::syntect::highlighting::{
    FontStyle, HighlightState, Style as SyntectStyle, Theme as SyntectTheme,
};
use two_face::re_exports::syntect::parsing::{ParseState, SyntaxReference, SyntaxSet};
use two_face::re_exports::syntect::util::LinesWithEndings;
use two_face::theme::EmbeddedThemeName;
use unicode_segmentation::UnicodeSegmentation;

const BODY_INDENT: &str = "    ";
const MAX_CODE_HIGHLIGHT_BYTES: usize = 64 * 1024;
const MAX_CODE_HIGHLIGHT_LINES: usize = 1_024;
const MAX_CODE_HIGHLIGHT_LINE_BYTES: usize = 4 * 1024;
const ANSI_ALPHA_INDEX: u8 = 0;
const ANSI_ALPHA_DEFAULT: u8 = 1;

static CODE_SYNTAXES: OnceLock<SyntaxSet> = OnceLock::new();
static CODE_THEME: OnceLock<SyntectTheme> = OnceLock::new();

#[derive(Clone)]
struct Segment {
    text: String,
    style: Style,
    link: Option<Arc<str>>,
}

// A raw source byte position, or a parser event's source start and a byte
// position in its decoded text when the event does not map byte-for-byte.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct SourcePosition {
    event_start: usize,
    text_offset: usize,
}

#[derive(Clone, Copy)]
struct SourceOrigin {
    position: SourcePosition,
    raw: bool,
}

impl SourceOrigin {
    fn raw(start: usize) -> Self {
        Self {
            position: SourcePosition {
                event_start: start,
                text_offset: 0,
            },
            raw: true,
        }
    }

    fn decoded(start: usize) -> Self {
        Self {
            raw: false,
            ..Self::raw(start)
        }
    }

    fn advance(self, bytes: usize) -> Self {
        let mut next = self;
        if self.raw {
            next.position.event_start += bytes;
        } else {
            next.position.text_offset += bytes;
        }
        next
    }

    fn for_event(text: &CowStr<'_>, source: &str, range: &Range<usize>) -> Self {
        if let CowStr::Borrowed(text) = text
            && let Some(start) = (text.as_ptr() as usize).checked_sub(source.as_ptr() as usize)
            && start >= range.start
            && start.saturating_add(text.len()) <= range.end
        {
            return Self::raw(start);
        }
        Self::decoded(range.start)
    }

    fn for_inline_code(text: &CowStr<'_>, source: &str, range: &Range<usize>) -> Self {
        let span = &source[range.clone()];
        let delimiters = span.bytes().take_while(|byte| *byte == b'`').count();
        let Some(content_end) = span.len().checked_sub(delimiters) else {
            return Self::for_event(text, source, range);
        };
        if delimiters == 0 || content_end < delimiters {
            return Self::for_event(text, source, range);
        }
        let content = &span[delimiters..content_end];
        let bytes = content.as_bytes();
        let space = |byte: &u8| matches!(byte, b' ' | b'\r' | b'\n');
        let trimmed = bytes.first().is_some_and(space)
            && bytes.last().is_some_and(space)
            && bytes.iter().any(|byte| !space(byte));
        // At top level pulldown-cmark replaces each CR/LF byte with one space
        // and may trim one space at each end. Unicode bytes are unchanged.
        if content.len() == text.len() + 2 * usize::from(trimmed) {
            return Self::raw(range.start + delimiters + usize::from(trimmed));
        }
        Self::for_event(text, source, range)
    }
}

struct SourceChunk {
    text: Range<usize>,
    source: SourceOrigin,
}

#[derive(Clone)]
struct Token<'a> {
    text: &'a str,
    style: Style,
    width: usize,
    whitespace: bool,
    link: Option<&'a Arc<str>>,
    source: Option<SourcePosition>,
}

#[derive(Clone)]
pub(super) struct LinkSpan {
    pub(super) columns: Range<usize>,
    pub(super) target: Arc<str>,
}

#[derive(Default)]
pub(super) struct LinkedLine {
    pub(super) line: Line<'static>,
    pub(super) links: Vec<LinkSpan>,
    pub(super) source: Option<SourcePosition>,
}

struct ListFrame {
    ordered: bool,
    next: u64,
}

struct ItemFrame {
    marker: String,
    task: Option<bool>,
}

impl ItemFrame {
    fn display_marker(&self) -> String {
        match self.task {
            Some(checked) => format!("{}{} ", self.marker, if checked { "☑" } else { "☐" }),
            None => self.marker.clone(),
        }
    }
}

struct CodeBlock {
    text: String,
    sources: Vec<SourceChunk>,
    indented: bool,
    language: Option<String>,
}

#[derive(Default)]
pub(super) struct CodeHighlights {
    blocks: Vec<Option<CachedHighlight>>,
}

struct CachedHighlight {
    language: String,
    source: String,
    lines: Vec<Vec<Segment>>,
    complete_end: usize,
    checkpoint: (ParseState, HighlightState),
}

impl CodeHighlights {
    fn block(
        &mut self,
        index: usize,
        source: &str,
        language: Option<&str>,
    ) -> Option<&[Vec<Segment>]> {
        let matches = self
            .blocks
            .get(index)
            .and_then(Option::as_ref)
            .is_some_and(|block| {
                Some(block.language.as_str()) == language && block.source == source
            });
        if !matches {
            let previous = self.blocks.get_mut(index).and_then(Option::take);
            let language = language.filter(|_| !source.is_empty())?;
            let previous = previous.filter(|block| {
                block.language == language
                    && source.len() > block.source.len()
                    && source.starts_with(&block.source)
            });
            let block = highlight_cached_code_lines(source, language, previous)?;
            if self.blocks.len() <= index {
                self.blocks.resize_with(index + 1, || None);
            }
            self.blocks[index] = Some(block);
        }
        self.blocks[index]
            .as_ref()
            .map(|block| block.lines.as_slice())
    }
}

struct LinkFrame {
    target: Arc<str>,
    label: String,
    content_start: LinkContentStart,
    source_range: Option<Range<usize>>,
}

#[derive(Clone, Copy)]
struct LinkContentStart {
    segment: usize,
    byte: usize,
}

struct Table {
    alignments: Vec<Alignment>,
    header: Vec<Vec<Segment>>,
    rows: Vec<Vec<Vec<Segment>>>,
    current_row: Vec<Vec<Segment>>,
}

struct Renderer<'a> {
    width: u16,
    track_sources: bool,
    lines: Vec<LinkedLine>,
    current: Vec<Segment>,
    current_sources: Vec<SourceChunk>,
    current_bytes: usize,
    current_emitted: bool,
    block_depth: usize,
    heading_depth: usize,
    quote_depth: usize,
    lists: Vec<ListFrame>,
    items: Vec<ItemFrame>,
    inline: Vec<Style>,
    links: Vec<LinkFrame>,
    code: Option<CodeBlock>,
    table: Option<Table>,
    table_cell: bool,
    table_header: bool,
    highlights: Option<&'a mut CodeHighlights>,
    code_block_index: usize,
}

/// Render Markdown into styled, already wrapped terminal rows.
///
/// Parsing is delegated to pulldown-cmark. Wrapping remains local because ratatui's generic
/// `Paragraph` wrapper cannot repeat transcript prefixes on continuation rows.
#[cfg(test)]
pub(super) fn render(source: &str, width: u16) -> Vec<Line<'static>> {
    render_linked(source, width)
        .into_iter()
        .map(|row| row.line)
        .collect()
}

pub(super) fn render_linked(source: &str, width: u16) -> Vec<LinkedLine> {
    let mut renderer = Renderer::new(width, None, true);
    renderer.render_source(source);
    renderer.lines
}

fn render_linked_with_highlights(
    source: &str,
    width: u16,
    highlights: &mut CodeHighlights,
) -> Vec<LinkedLine> {
    let mut renderer = Renderer::new(width, Some(highlights), true);
    renderer.render_source(source);
    renderer.lines
}

pub(super) fn render_live(
    source: &str,
    width: u16,
    highlights: &mut CodeHighlights,
) -> Vec<LinkedLine> {
    render_linked_with_highlights(source, width, highlights)
}

/// Wrap plain user text with a stable prefix on every visual row.
pub(super) fn plain_lines(
    source: &str,
    width: u16,
    prefix: &str,
    prefix_style: Style,
    content_style: Style,
) -> Vec<Line<'static>> {
    let prefix = vec![segment(prefix, prefix_style)];
    let mut lines = Vec::new();
    for raw in source.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let content = vec![segment(raw, content_style)];
        lines.extend(wrap_segments(&content, &prefix, &prefix, width, false));
    }
    lines.into_iter().map(|row| row.line).collect()
}

fn code_syntaxes() -> &'static SyntaxSet {
    CODE_SYNTAXES.get_or_init(two_face::syntax::extra_newlines)
}

fn code_theme() -> &'static SyntectTheme {
    CODE_THEME.get_or_init(|| {
        two_face::theme::extra()
            .get(EmbeddedThemeName::Ansi)
            .clone()
    })
}

fn code_syntax(language: &str) -> Option<&'static SyntaxReference> {
    let token = language.trim_start_matches('.');
    code_syntaxes().find_syntax_by_token(token)
}

fn code_style(style: SyntectStyle) -> Style {
    let color = style.foreground;
    let foreground = match color.a {
        // The embedded ANSI theme stores its palette index in the red channel.
        ANSI_ALPHA_INDEX => Some(Color::Indexed(color.r)),
        // No foreground color means use the terminal's default foreground.
        ANSI_ALPHA_DEFAULT => None,
        _ => Some(Color::Rgb(color.r, color.g, color.b)),
    };
    let mut result = foreground.map_or_else(Style::default, |color| Style::default().fg(color));
    if style.font_style.contains(FontStyle::BOLD) {
        result = result.add_modifier(Modifier::BOLD);
    }
    result
}

fn highlight_code_lines(source: &str, language: &str) -> Option<Vec<Vec<Segment>>> {
    #[cfg(test)]
    let _measurement = cost::time(cost::Stage::Highlight);
    let line_count = highlightable_line_count(source)?;
    let syntax = code_syntax(language)?;
    let syntaxes = code_syntaxes();
    let mut highlighter = HighlightLines::new(syntax, code_theme());
    let mut lines = Vec::with_capacity(line_count);
    for raw_line in LinesWithEndings::from(source) {
        lines.push(highlighted_code_line(&mut highlighter, raw_line, syntaxes)?);
    }

    // `split('\n')` treats a final newline as an empty source row; the
    // newline-aware iterator correctly omits that non-token row.
    if source.ends_with('\n') {
        lines.push(vec![segment("", style::emphasis())]);
    }
    assert_eq!(
        lines.len(),
        line_count,
        "highlighted code rows must match source rows"
    );
    Some(lines)
}

fn highlightable_line_count(source: &str) -> Option<usize> {
    if source.is_empty() {
        return None;
    }
    let line_count = source.split('\n').count();
    if source.len() > MAX_CODE_HIGHLIGHT_BYTES
        || line_count > MAX_CODE_HIGHLIGHT_LINES
        || source
            .split('\n')
            .any(|line| line.len() > MAX_CODE_HIGHLIGHT_LINE_BYTES)
    {
        return None;
    }
    Some(line_count)
}

fn highlighted_code_line(
    highlighter: &mut HighlightLines<'_>,
    raw_line: &str,
    syntaxes: &SyntaxSet,
) -> Option<Vec<Segment>> {
    #[cfg(test)]
    cost::highlight_line();
    #[cfg(test)]
    let _line_trace = cost::trace_line(raw_line);
    let ranges = highlighter.highlight_line(raw_line, syntaxes).ok()?;
    let mut segments = Vec::with_capacity(ranges.len());
    for (style, text) in ranges {
        let text = text.trim_end_matches(['\r', '\n']);
        if !text.is_empty() {
            segments.push(segment(text, code_style(style)));
        }
    }
    if segments.is_empty() {
        segments.push(segment("", style::emphasis()));
    }
    Some(segments)
}

fn highlight_cached_code_lines(
    source: &str,
    language: &str,
    previous: Option<CachedHighlight>,
) -> Option<CachedHighlight> {
    #[cfg(test)]
    let _measurement = cost::time(cost::Stage::Highlight);
    let line_count = highlightable_line_count(source)?;
    let syntaxes = code_syntaxes();
    let (start, mut highlighter, mut lines) = if let Some(previous) = previous {
        let (parse, highlight) = previous.checkpoint;
        let mut lines = previous.lines;
        lines.pop();
        (
            previous.complete_end,
            HighlightLines::from_state(code_theme(), highlight, parse),
            lines,
        )
    } else {
        (
            0,
            HighlightLines::new(code_syntax(language)?, code_theme()),
            Vec::with_capacity(line_count),
        )
    };

    let complete_end = source.rfind('\n').map_or(0, |index| index + 1);
    for raw_line in LinesWithEndings::from(&source[start..complete_end]) {
        lines.push(highlighted_code_line(&mut highlighter, raw_line, syntaxes)?);
    }
    // Keep the state after consuming all scope operations on the last complete line.
    // The partial tail is parsed from a copy so a future append can replace it.
    let (highlight, parse) = highlighter.state();
    if complete_end == source.len() {
        lines.push(vec![segment("", style::emphasis())]);
    } else {
        let mut tail = HighlightLines::from_state(code_theme(), highlight.clone(), parse.clone());
        lines.push(highlighted_code_line(
            &mut tail,
            &source[complete_end..],
            syntaxes,
        )?);
    }
    assert_eq!(
        lines.len(),
        line_count,
        "highlighted code rows must match source rows"
    );
    Some(CachedHighlight {
        language: language.to_owned(),
        source: source.to_owned(),
        lines,
        complete_end,
        checkpoint: (parse, highlight),
    })
}

impl<'cache> Renderer<'cache> {
    fn new(
        width: u16,
        highlights: Option<&'cache mut CodeHighlights>,
        track_sources: bool,
    ) -> Self {
        Self {
            width,
            track_sources,
            lines: Vec::new(),
            current: Vec::new(),
            current_sources: Vec::new(),
            current_bytes: 0,
            current_emitted: false,
            block_depth: 0,
            heading_depth: 0,
            quote_depth: 0,
            lists: Vec::new(),
            items: Vec::new(),
            inline: Vec::new(),
            links: Vec::new(),
            code: None,
            table: None,
            table_cell: false,
            table_header: false,
            highlights,
            code_block_index: 0,
        }
    }

    fn render_source(&mut self, source: &str) {
        let options =
            Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
        let parser = {
            #[cfg(test)]
            let _measurement = cost::time(cost::Stage::Parse);
            Parser::new_ext(source, options).into_offset_iter()
        };
        #[cfg(test)]
        let parser = cost::TimedParser(parser);
        for (event, range) in parser {
            self.event(event, range, source);
        }
        if let Some(highlights) = self.highlights.as_deref_mut() {
            highlights.blocks.truncate(self.code_block_index);
        }
    }

    fn event<'a>(&mut self, event: Event<'a>, range: Range<usize>, source: &str) {
        if !matches!(
            &event,
            Event::Start(Tag::Link { .. }) | Event::End(TagEnd::Link)
        ) {
            self.record_link_source_range(range.clone());
        }
        let track_sources = self.track_sources;
        match event {
            Event::Start(tag) => self.start_tag(tag),
            Event::End(tag) => self.end_tag(tag, source),
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                let origin = track_sources.then(|| SourceOrigin::for_event(&text, source, &range));
                self.append_text(text.as_ref(), origin)
            }
            Event::Code(text) => {
                let origin = track_sources.then(|| {
                    if self.quote_depth == 0 && self.lists.is_empty() && !self.table_cell_active() {
                        SourceOrigin::for_inline_code(&text, source, &range)
                    } else {
                        SourceOrigin::for_event(&text, source, &range)
                    }
                });
                self.append_inline_code(text.as_ref(), origin)
            }
            Event::InlineMath(text) => self.append_math(text.as_ref(), false),
            Event::DisplayMath(text) => self.append_math(text.as_ref(), true),
            Event::FootnoteReference(label) => self.append_text(&format!("[^{label}]"), None),
            Event::SoftBreak => self.append_soft_break(),
            Event::HardBreak => self.append_hard_break(),
            Event::Rule => self.append_rule(),
            Event::TaskListMarker(checked) => self.set_task_marker(checked),
        }
    }

    fn start_tag<'a>(&mut self, tag: Tag<'a>) {
        match tag {
            Tag::Paragraph => self.start_block(),
            Tag::Heading { .. } => {
                self.start_block();
                self.heading_depth += 1;
            }
            Tag::BlockQuote(_) => {
                self.start_block();
                self.quote_depth += 1;
            }
            Tag::CodeBlock(kind) => self.start_code_block(kind),
            Tag::HtmlBlock => self.start_block(),
            Tag::List(number) => self.start_list(number),
            Tag::Item => self.start_item(),
            Tag::Table(alignments) => self.start_table(alignments),
            Tag::TableHead => self.start_table_head(),
            Tag::TableRow => self.start_table_row(),
            Tag::TableCell => self.start_table_cell(),
            Tag::Emphasis => self.start_inline(Modifier::ITALIC),
            Tag::Strong => self.start_inline(Modifier::BOLD),
            Tag::Strikethrough => self.start_inline(Modifier::CROSSED_OUT),
            Tag::Superscript => self.start_inline(Modifier::DIM),
            Tag::Subscript => self.start_inline(Modifier::DIM),
            Tag::Link { dest_url, .. } => self.start_link(Some(dest_url.into_string()), false),
            Tag::Image { .. } => self.start_link(None, true),
            Tag::FootnoteDefinition(_)
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition
            | Tag::MetadataBlock(_) => self.start_block(),
        }
    }

    fn end_tag(&mut self, tag: TagEnd, source: &str) {
        match tag {
            TagEnd::Paragraph | TagEnd::HtmlBlock => self.finish_block(),
            TagEnd::Heading(_) => {
                self.flush_current();
                self.heading_depth -= 1;
                self.finish_block();
            }
            TagEnd::BlockQuote(_) => {
                self.flush_current();
                self.quote_depth -= 1;
                self.finish_block();
            }
            TagEnd::CodeBlock => self.finish_code_block(),
            TagEnd::List(_) => self.finish_list(),
            TagEnd::Item => self.finish_item(),
            TagEnd::Table => self.finish_table(),
            TagEnd::TableHead => self.finish_table_head(),
            TagEnd::TableRow => self.finish_table_row(),
            TagEnd::TableCell => self.finish_table_cell(),
            TagEnd::FootnoteDefinition
            | TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition
            | TagEnd::MetadataBlock(_) => self.finish_block(),
            TagEnd::Emphasis => self.finish_inline(false),
            TagEnd::Strong => self.finish_inline(false),
            TagEnd::Strikethrough => self.finish_inline(false),
            TagEnd::Superscript => self.finish_inline(false),
            TagEnd::Subscript => self.finish_inline(false),
            TagEnd::Link => self.finish_link(source),
            TagEnd::Image => self.finish_inline(true),
        }
    }

    fn start_block(&mut self) {
        self.start_container();
        self.current.clear();
        self.current_sources.clear();
        self.current_bytes = 0;
        self.current_emitted = false;
    }

    fn start_container(&mut self) {
        if !self.current.is_empty() && !self.table_cell_active() && self.code.is_none() {
            self.flush_current();
        }
        if self.block_depth == 0 {
            self.separate_top_level_block();
        }
        self.block_depth += 1;
    }

    fn finish_block(&mut self) {
        if !self.table_cell_active() {
            self.flush_current();
        }
        self.finish_container();
    }

    fn finish_container(&mut self) {
        assert!(self.block_depth > 0, "Markdown block depth underflow");
        self.block_depth -= 1;
    }

    fn separate_top_level_block(&mut self) {
        if self
            .lines
            .last()
            .is_some_and(|line| !line.line.spans.is_empty())
        {
            self.lines.push(LinkedLine::default());
        }
    }

    fn start_list(&mut self, number: Option<u64>) {
        self.start_block();
        self.lists.push(ListFrame {
            ordered: number.is_some(),
            next: number.unwrap_or(1),
        });
    }

    fn start_item(&mut self) {
        let list = self
            .lists
            .last_mut()
            .expect("Markdown list item must be nested in a list");
        let marker = if list.ordered {
            let marker = format!("{}. ", list.next);
            list.next += 1;
            marker
        } else {
            "• ".to_owned()
        };
        self.start_block();
        self.items.push(ItemFrame { marker, task: None });
    }

    fn finish_list(&mut self) {
        self.lists
            .pop()
            .expect("Markdown list end must match a list start");
        self.finish_container();
    }

    fn finish_item(&mut self) {
        self.flush_current();
        self.items
            .pop()
            .expect("Markdown item end must match an item start");
        self.finish_container();
    }

    fn start_code_block(&mut self, kind: CodeBlockKind<'_>) {
        let (info, indented) = match kind {
            CodeBlockKind::Indented => (String::new(), true),
            CodeBlockKind::Fenced(info) => (info.into_string(), false),
        };
        let language = if indented {
            None
        } else {
            info.split_whitespace().next().map(str::to_owned)
        };
        self.start_block();
        if !indented {
            self.emit_code_boundary(true, &info);
        }
        self.code = Some(CodeBlock {
            text: String::new(),
            sources: Vec::new(),
            indented,
            language,
        });
    }

    fn finish_code_block(&mut self) {
        let code = self
            .code
            .take()
            .expect("Markdown code block end must match a code block start");
        let body = code.text.strip_suffix('\n').unwrap_or(&code.text);
        let prefix = self.code_prefix("│ ");
        let fresh;
        let highlighted = if let Some(highlights) = self.highlights.as_deref_mut() {
            highlights.block(self.code_block_index, body, code.language.as_deref())
        } else {
            fresh = code
                .language
                .as_deref()
                .filter(|_| !body.is_empty())
                .and_then(|language| highlight_code_lines(body, language));
            fresh.as_deref()
        };
        self.code_block_index += 1;
        if !body.is_empty() {
            let mut line_start = 0;
            for (index, raw) in body.split('\n').enumerate() {
                let source_start = line_start;
                line_start += raw.len() + 1;
                let raw = raw.strip_suffix('\r').unwrap_or(raw);
                let fallback;
                let content = match highlighted {
                    Some(lines) => lines[index].as_slice(),
                    None => {
                        fallback = [segment(raw, style::emphasis())];
                        &fallback
                    }
                };
                let mut rows = wrap_segments_with_source(
                    content,
                    &prefix,
                    &prefix,
                    self.width,
                    true,
                    (!code.sources.is_empty()).then_some((code.sources.as_slice(), source_start)),
                );
                if raw.is_empty() {
                    // An empty code row has no tokens; its newline still has a
                    // position in the parser event that emitted the code body.
                    let chunk = code
                        .sources
                        .partition_point(|chunk| chunk.text.end <= source_start);
                    rows[0].source = code.sources.get(chunk).and_then(|chunk| {
                        chunk.text.contains(&source_start).then(|| {
                            chunk
                                .source
                                .advance(source_start - chunk.text.start)
                                .position
                        })
                    });
                }
                self.lines.extend(rows);
            }
        }
        if !code.indented {
            self.emit_code_boundary(false, "");
        }
        self.finish_container();
    }

    fn emit_code_boundary(&mut self, opening: bool, info: &str) {
        let content = if opening {
            vec![
                segment("┌─ ", style::border()),
                segment(info, style::muted()),
            ]
        } else {
            vec![segment("└─", style::border())]
        };
        let prefix = self.code_prefix("");
        self.lines
            .extend(wrap_segments(&content, &prefix, &prefix, self.width, true));
    }

    fn start_table(&mut self, alignments: Vec<Alignment>) {
        self.start_block();
        self.table = Some(Table {
            alignments,
            header: Vec::new(),
            rows: Vec::new(),
            current_row: Vec::new(),
        });
    }

    fn start_table_head(&mut self) {
        self.start_container();
        self.table_header = true;
    }

    fn start_table_row(&mut self) {
        self.start_container();
    }

    fn start_table_cell(&mut self) {
        self.start_container();
        assert!(!self.table_cell, "Markdown table cells cannot be nested");
        self.table_cell = true;
        self.current.clear();
        self.current_sources.clear();
        self.current_bytes = 0;
        self.current_emitted = false;
    }

    fn finish_table_row(&mut self) {
        assert!(
            !self.table_cell,
            "Markdown table row ended with an open cell"
        );
        let table = self
            .table
            .as_mut()
            .expect("table row must be inside a table");
        table.rows.push(std::mem::take(&mut table.current_row));
        self.finish_container();
    }

    fn finish_table_head(&mut self) {
        assert!(
            !self.table_cell,
            "Markdown table header ended with an open cell"
        );
        let table = self
            .table
            .as_mut()
            .expect("table header must be inside a table");
        table.header = std::mem::take(&mut table.current_row);
        self.table_header = false;
        self.finish_container();
    }

    fn finish_table_cell(&mut self) {
        assert!(self.table_cell, "Markdown table cell end without a cell");
        self.table
            .as_mut()
            .expect("table cell must be inside a table")
            .current_row
            .push(std::mem::take(&mut self.current));
        self.current_sources.clear();
        self.current_bytes = 0;
        self.current_emitted = false;
        self.table_cell = false;
        self.finish_container();
    }

    fn finish_table(&mut self) {
        assert!(!self.table_cell, "Markdown table ended with an open cell");
        let table = self
            .table
            .take()
            .expect("Markdown table end without a table start");
        let prefix = self.continuation_prefix();
        self.lines.extend(render_table(&table, &prefix, self.width));
        self.finish_container();
    }

    fn start_inline(&mut self, modifier: Modifier) {
        self.inline.push(Style::default().add_modifier(modifier));
    }

    fn start_link(&mut self, target: Option<String>, image: bool) {
        self.inline
            .push(style::emphasis().add_modifier(Modifier::UNDERLINED));
        if let Some(target) = target {
            let target: Arc<str> = Arc::from(target);
            self.links.push(LinkFrame {
                content_start: self.link_content_start(&target),
                target,
                label: String::new(),
                source_range: None,
            });
        }
        if image {
            self.append_segment("[image: ", self.current_style());
        }
    }

    fn finish_link(&mut self, source: &str) {
        let link = self
            .links
            .pop()
            .expect("Markdown link end must match a link start");
        let link_style = self.current_style();
        self.inline
            .pop()
            .expect("Markdown link end must match a link style");
        let literal_source_label = link
            .source_range
            .clone()
            .map(|range| &source[range])
            .filter(|label| same_source_path(label, &link.target));
        if let Some(label) = literal_source_label
            && label != link.label
        {
            self.truncate_link_content(link.content_start);
            self.push_current(
                label.to_owned(),
                link_style,
                Some(Arc::clone(&link.target)),
                self.track_sources
                    .then_some(link.source_range.as_ref())
                    .flatten()
                    .map(|range| SourceOrigin::raw(range.start)),
            );
        }
        let label = literal_source_label.unwrap_or(&link.label);
        if !link.target.is_empty()
            && label != link.target.as_ref()
            && !same_source_path(label, &link.target)
        {
            let target_style = self
                .current_style()
                .patch(style::muted())
                .remove_modifier(Modifier::UNDERLINED);
            self.push_current(
                format!(" ({})", link.target),
                target_style,
                Some(link.target),
                None,
            );
        }
    }

    fn finish_inline(&mut self, image: bool) {
        if image {
            self.append_segment("]", self.current_style());
        }
        self.inline
            .pop()
            .expect("Markdown inline end must match an inline start");
    }

    fn append_text(&mut self, text: &str, source: Option<SourceOrigin>) {
        if let Some(code) = self.code.as_mut() {
            let start = code.text.len();
            code.text.push_str(text);
            if let Some(source) = source.filter(|_| !text.is_empty()) {
                code.sources.push(SourceChunk {
                    text: start..code.text.len(),
                    source,
                });
            }
            return;
        }
        self.record_link_label(text);
        self.append_multiline(text, self.current_style(), source);
    }

    fn append_inline_code(&mut self, text: &str, source: Option<SourceOrigin>) {
        if self.code.is_some() {
            self.append_text(text, source);
            return;
        }
        self.record_link_label(text);
        self.append_multiline(text, self.current_style().patch(style::emphasis()), source);
    }

    fn append_math(&mut self, text: &str, display: bool) {
        let delimiter = if display { "$$" } else { "$" };
        self.append_text(&format!("{delimiter}{text}{delimiter}"), None);
    }

    fn append_multiline(&mut self, text: &str, style: Style, source: Option<SourceOrigin>) {
        if self.table_cell_active() {
            self.append_segment(text.replace(['\n', '\r'], " "), style);
            return;
        }
        let mut pieces = text.split('\n');
        let mut offset = 0;
        if let Some(first) = pieces.next() {
            self.append_sourced_segment(first, style, source);
            offset += first.len() + 1;
        }
        for piece in pieces {
            self.flush_current();
            self.current_emitted = true;
            self.append_sourced_segment(piece, style, source.map(|source| source.advance(offset)));
            offset += piece.len() + 1;
        }
    }

    fn append_soft_break(&mut self) {
        self.record_link_label(" ");
        self.append_segment(" ", self.current_style());
    }

    fn append_hard_break(&mut self) {
        if self.table_cell_active() {
            self.record_link_label(" ");
            self.append_segment(" ", self.current_style());
        } else {
            self.record_link_label("\n");
            self.flush_current();
            self.current_emitted = true;
        }
    }

    fn append_rule(&mut self) {
        if self.table_cell_active() {
            self.append_segment("───", self.current_style());
            return;
        }
        if self.block_depth == 0 {
            self.separate_top_level_block();
        }
        let prefix = self.continuation_prefix();
        let content = vec![segment("───", style::muted())];
        self.lines
            .extend(wrap_segments(&content, &prefix, &prefix, self.width, true));
    }

    fn set_task_marker(&mut self, checked: bool) {
        self.items
            .last_mut()
            .expect("Markdown task marker must be inside a list item")
            .task = Some(checked);
    }

    fn append_segment(&mut self, text: impl Into<String>, style: Style) {
        let text = text.into();
        let link = self.links.last().map(|link| Arc::clone(&link.target));
        self.push_current(text, style, link, None);
    }

    fn append_sourced_segment(&mut self, text: &str, style: Style, source: Option<SourceOrigin>) {
        let link = self.links.last().map(|link| Arc::clone(&link.target));
        self.push_current(text.to_owned(), style, link, source);
    }

    fn push_current(
        &mut self,
        text: String,
        style: Style,
        link: Option<Arc<str>>,
        source: Option<SourceOrigin>,
    ) {
        if text.is_empty() {
            return;
        }
        let start = self.current_bytes;
        self.current_bytes += text.len();
        if let Some(source) = source {
            self.current_sources.push(SourceChunk {
                text: start..self.current_bytes,
                source,
            });
        }
        push_segment(&mut self.current, text, style, link);
    }

    fn link_content_start(&self, target: &Arc<str>) -> LinkContentStart {
        let style = self.current_style();
        if let Some((segment, last)) = self.current.iter().enumerate().next_back()
            && last.style == style
            && last.link.as_ref().is_some_and(|link| link == target)
        {
            LinkContentStart {
                segment,
                byte: last.text.len(),
            }
        } else {
            LinkContentStart {
                segment: self.current.len(),
                byte: 0,
            }
        }
    }

    fn truncate_link_content(&mut self, start: LinkContentStart) {
        if start.byte == 0 {
            self.current.truncate(start.segment);
        } else {
            self.current[start.segment].text.truncate(start.byte);
            self.current.truncate(start.segment + 1);
        }
        self.current_bytes = self.current.iter().map(|segment| segment.text.len()).sum();
        self.current_sources.retain_mut(|chunk| {
            if chunk.text.start >= self.current_bytes {
                false
            } else {
                chunk.text.end = chunk.text.end.min(self.current_bytes);
                true
            }
        });
    }

    fn record_link_label(&mut self, text: &str) {
        if let Some(link) = self.links.last_mut() {
            link.label.push_str(text);
        }
    }

    fn record_link_source_range(&mut self, range: Range<usize>) {
        if let Some(link) = self.links.last_mut() {
            match &mut link.source_range {
                Some(source_range) => {
                    source_range.start = source_range.start.min(range.start);
                    source_range.end = source_range.end.max(range.end);
                }
                None => link.source_range = Some(range),
            }
        }
    }

    fn flush_current(&mut self) {
        if self.table_cell_active() || (self.current.is_empty() && self.current_emitted) {
            return;
        }
        let first = !self.current_emitted;
        let first_prefix = self.inline_prefix(first);
        let continuation = self.continuation_prefix();
        self.lines.extend(wrap_segments_with_source(
            &self.current,
            &first_prefix,
            &continuation,
            self.width,
            false,
            (!self.current_sources.is_empty()).then_some((self.current_sources.as_slice(), 0)),
        ));
        self.current.clear();
        self.current_sources.clear();
        self.current_bytes = 0;
        self.current_emitted = true;
    }

    fn current_style(&self) -> Style {
        let mut style = Style::default();
        if self.heading_depth > 0 || self.table_header {
            style = style.add_modifier(Modifier::BOLD);
        }
        for inline in &self.inline {
            style = style.patch(*inline);
        }
        style
    }

    fn table_cell_active(&self) -> bool {
        self.table_cell
    }

    fn inline_prefix(&self, first: bool) -> Vec<Segment> {
        let mut prefix = self.prefix_base();
        if let Some(item) = self.items.last() {
            let marker = item.display_marker();
            if first {
                prefix.push(segment(marker, style::emphasis()));
            } else {
                prefix.push(segment(
                    " ".repeat(display_width(&marker)),
                    Style::default(),
                ));
            }
        }
        prefix
    }

    fn prefix_base(&self) -> Vec<Segment> {
        let mut prefix = vec![segment(BODY_INDENT, Style::default())];
        if self.quote_depth > 0 {
            prefix.push(segment("│ ".repeat(self.quote_depth), style::muted()));
        }
        if self.lists.len() > 1 {
            prefix.push(segment("  ".repeat(self.lists.len() - 1), Style::default()));
        }
        prefix
    }

    fn continuation_prefix(&self) -> Vec<Segment> {
        self.inline_prefix(false)
    }

    fn code_prefix(&self, suffix: &str) -> Vec<Segment> {
        let mut prefix = self.continuation_prefix();
        prefix.push(segment(suffix, style::border()));
        prefix
    }
}

fn render_table(table: &Table, prefix: &[Segment], width: u16) -> Vec<LinkedLine> {
    let Some(widths) = table_column_widths(table, prefix, width) else {
        return render_table_records(table, prefix, width);
    };

    let mut lines = Vec::new();
    for (row_index, row) in std::iter::once(&table.header)
        .chain(table.rows.iter())
        .enumerate()
    {
        let wrapped: Vec<_> = row
            .iter()
            .zip(&widths)
            .map(|(cell, &cell_width)| wrap_segments(cell, &[], &[], cell_width as u16, false))
            .collect();
        let height = wrapped.iter().map(Vec::len).max().unwrap_or_default();
        for visual_row in 0..height {
            let mut output = line_from_segments(prefix.to_vec());
            let mut column = prefix_width(prefix);
            for (index, cell) in wrapped.iter().enumerate() {
                if index > 0 {
                    output.line.spans.push(Span::styled(" │ ", style::border()));
                    column += 3;
                }
                let part = cell.get(visual_row);
                let content_width = part.map_or(0, |part| {
                    part.line
                        .spans
                        .iter()
                        .map(|span| display_width(&span.content))
                        .sum()
                });
                let padding = widths[index] - content_width;
                let before = match table.alignments[index] {
                    Alignment::Center => padding / 2,
                    Alignment::Right => padding,
                    Alignment::None | Alignment::Left => 0,
                };
                if before > 0 {
                    output.line.spans.push(Span::raw(" ".repeat(before)));
                    column += before;
                }
                if let Some(part) = part {
                    output.links.extend(part.links.iter().map(|link| LinkSpan {
                        columns: (link.columns.start + column)..(link.columns.end + column),
                        target: Arc::clone(&link.target),
                    }));
                    output.line.spans.extend(part.line.spans.iter().cloned());
                    column += content_width;
                }
                let after = padding - before;
                if after > 0 {
                    output.line.spans.push(Span::raw(" ".repeat(after)));
                    column += after;
                }
            }
            lines.push(output);
        }
        if row_index == 0 {
            let mut separator = prefix.to_vec();
            for (index, &cell_width) in widths.iter().enumerate() {
                if index > 0 {
                    push_segment(&mut separator, "─┼─", style::border(), None);
                }
                push_segment(
                    &mut separator,
                    "─".repeat(cell_width),
                    style::border(),
                    None,
                );
            }
            lines.push(line_from_segments(separator));
        }
    }
    lines
}

fn table_column_widths(table: &Table, prefix: &[Segment], width: u16) -> Option<Vec<usize>> {
    let mut natural = vec![0; table.alignments.len()];
    let mut largest_graphemes = vec![0; table.alignments.len()];
    for row in std::iter::once(&table.header).chain(table.rows.iter()) {
        for (index, cell) in row.iter().enumerate() {
            natural[index] = natural[index].max(prefix_width(cell));
            for segment in cell {
                for grapheme in segment.text.graphemes(true) {
                    largest_graphemes[index] =
                        largest_graphemes[index].max(grapheme_width(grapheme));
                }
            }
        }
    }
    let minimum: Vec<_> = natural
        .iter()
        .zip(largest_graphemes)
        .map(|(&natural, largest)| natural.min(12).max(largest))
        .collect();
    let available = (width as usize).saturating_sub(prefix_width(prefix));
    let separators = 3 * table.alignments.len().saturating_sub(1);
    let content_width = available.checked_sub(separators)?;
    if minimum.iter().sum::<usize>() > content_width {
        return None;
    }
    if natural.iter().sum::<usize>() <= content_width {
        return Some(natural);
    }

    // Grow all columns in bounded steps, capping each at its natural width.
    let mut low = 0;
    let mut high = content_width;
    while low < high {
        let candidate = low + (high - low).div_ceil(2);
        let total: usize = minimum
            .iter()
            .zip(&natural)
            .map(|(&min, &max)| max.min(min + candidate))
            .sum();
        if total <= content_width {
            low = candidate;
        } else {
            high = candidate - 1;
        }
    }
    let mut widths: Vec<_> = minimum
        .iter()
        .zip(&natural)
        .map(|(&min, &max)| max.min(min + low))
        .collect();
    let mut remainder = content_width - widths.iter().sum::<usize>();
    for (actual, &max) in widths.iter_mut().zip(&natural) {
        if remainder == 0 {
            break;
        }
        if *actual < max {
            *actual += 1;
            remainder -= 1;
        }
    }
    Some(widths)
}

fn render_table_records(table: &Table, prefix: &[Segment], width: u16) -> Vec<LinkedLine> {
    let mut lines = Vec::new();
    if table.rows.is_empty() {
        for (index, header) in table.header.iter().enumerate() {
            let label = table_record_label(header, index);
            lines.extend(wrap_segments(&label, prefix, prefix, width, false));
        }
        return lines;
    }

    for (row_index, row) in table.rows.iter().enumerate() {
        if row_index > 0 {
            let separator = vec![segment("───", style::muted())];
            lines.extend(wrap_segments(&separator, prefix, prefix, width, false));
        }
        for (index, (header, value)) in table.header.iter().zip(row).enumerate() {
            let mut content = table_record_label(header, index);
            push_segment(&mut content, ": ", style::muted(), None);
            content.extend(value.iter().cloned());
            lines.extend(wrap_segments(&content, prefix, prefix, width, false));
        }
    }
    lines
}

fn table_record_label(header: &[Segment], index: usize) -> Vec<Segment> {
    if header.is_empty() {
        vec![segment(format!("Column {}", index + 1), Style::default())]
    } else {
        header.to_vec()
    }
}

fn same_source_path(label: &str, target: &str) -> bool {
    SourceLocation::parse_markdown(target, Path::new("."))
        .is_ok_and(|location| location.path.as_str() == label)
}

fn segment(text: impl Into<String>, style: Style) -> Segment {
    Segment {
        text: text.into(),
        style,
        link: None,
    }
}

fn line_from_segments(segments: Vec<Segment>) -> LinkedLine {
    let mut spans = Vec::new();
    let mut links = Vec::new();
    let mut column = 0;
    for segment in segments {
        let end = column + display_width(&segment.text);
        if let Some(target) = segment.link
            && end > column
        {
            links.push(LinkSpan {
                columns: column..end,
                target,
            });
        }
        // Halfwidth sound marks occupy their own terminal cells. Separate spans
        // let the buffer retain and erase each cell independently, while keeping
        // any following combining characters with the sound mark.
        let mut start = 0;
        for (offset, _) in segment.text.match_indices(['\u{ff9e}', '\u{ff9f}']) {
            if start < offset {
                spans.push(Span::styled(
                    segment.text[start..offset].to_owned(),
                    segment.style,
                ));
            }
            start = offset;
        }
        if start == 0 {
            spans.push(Span::styled(segment.text, segment.style));
        } else if start < segment.text.len() {
            spans.push(Span::styled(
                segment.text[start..].to_owned(),
                segment.style,
            ));
        }
        column = end;
    }
    LinkedLine {
        line: Line::from(spans),
        links,
        source: None,
    }
}

fn push_segment(
    segments: &mut Vec<Segment>,
    text: impl Into<String>,
    style: Style,
    link: Option<Arc<str>>,
) {
    let text = text.into();
    if text.is_empty() {
        return;
    }
    if let Some(last) = segments.last_mut()
        && last.style == style
        && last.link == link
    {
        last.text.push_str(&text);
    } else {
        segments.push(Segment { text, style, link });
    }
}

fn tokens<'a>(
    segments: &'a [Segment],
    code_source: Option<(&[SourceChunk], usize)>,
) -> Vec<Token<'a>> {
    let mut result = Vec::new();
    let mut code_offset = code_source.map_or(0, |(_, offset)| offset);
    let mut chunk_index = code_source.map_or(0, |(chunks, offset)| {
        chunks.partition_point(|chunk| chunk.text.end <= offset)
    });
    for segment in segments {
        for (offset, grapheme) in segment.text.grapheme_indices(true) {
            let source = if let Some((chunks, _)) = code_source {
                let position = code_offset + offset;
                while chunk_index < chunks.len() && chunks[chunk_index].text.end <= position {
                    chunk_index += 1;
                }
                chunks.get(chunk_index).and_then(|chunk| {
                    chunk
                        .text
                        .contains(&position)
                        .then(|| chunk.source.advance(position - chunk.text.start).position)
                })
            } else {
                None
            };
            result.push(Token {
                text: grapheme,
                style: segment.style,
                width: grapheme_width(grapheme),
                whitespace: grapheme.chars().all(char::is_whitespace),
                link: segment.link.as_ref(),
                source,
            });
        }
        code_offset += segment.text.len();
    }
    result
}

fn prefix_width(prefix: &[Segment]) -> usize {
    prefix
        .iter()
        .map(|segment| display_width(&segment.text))
        .sum()
}

fn display_width(text: &str) -> usize {
    text.graphemes(true).map(grapheme_width).sum()
}

fn grapheme_width(grapheme: &str) -> usize {
    if grapheme == "\t" {
        4
    } else if grapheme.contains(char::is_control) {
        0
    } else {
        usize::from(grapheme.cell_width())
    }
}

fn line_with_tokens(prefix: &[Segment], content: &[Token<'_>]) -> LinkedLine {
    let mut segments = prefix.to_vec();
    for token in content {
        let text = if token.text == "\t" {
            "    "
        } else {
            token.text
        };
        push_segment(&mut segments, text, token.style, token.link.cloned());
    }
    let mut line = line_from_segments(segments);
    line.source = content.iter().find_map(|token| token.source);
    line
}

fn wrap_segments(
    content: &[Segment],
    first_prefix: &[Segment],
    continuation_prefix: &[Segment],
    width: u16,
    hard_wrap: bool,
) -> Vec<LinkedLine> {
    wrap_segments_with_source(
        content,
        first_prefix,
        continuation_prefix,
        width,
        hard_wrap,
        None,
    )
}

fn wrap_segments_with_source(
    content: &[Segment],
    first_prefix: &[Segment],
    continuation_prefix: &[Segment],
    width: u16,
    hard_wrap: bool,
    code_source: Option<(&[SourceChunk], usize)>,
) -> Vec<LinkedLine> {
    #[cfg(test)]
    let _measurement = cost::time(cost::Stage::Wrap);
    let tokens = tokens(content, code_source);
    let mut pending = tokens.as_slice();
    let mut lines = Vec::new();
    let mut first = true;

    loop {
        if pending.is_empty() {
            if lines.is_empty() {
                lines.push(line_with_tokens(first_prefix, &[]));
            }
            break;
        }
        let prefix = if first {
            first_prefix
        } else {
            continuation_prefix
        };
        let limit = (width as usize).saturating_sub(prefix_width(prefix));
        let mut take = 0;
        let mut used: usize = 0;
        let mut last_break = None;
        for token in pending {
            if take > 0 && token.width > 0 && used.saturating_add(token.width) > limit {
                break;
            }
            take += 1;
            used = used.saturating_add(token.width);
            if !hard_wrap && token.whitespace {
                last_break = Some(take);
            }
        }
        let split = if !hard_wrap && take < pending.len() {
            last_break.unwrap_or(take)
        } else {
            take
        };
        let mut row = &pending[..split];
        pending = &pending[split..];
        if !hard_wrap {
            let end = row
                .iter()
                .rposition(|token| !token.whitespace)
                .map_or(0, |index| index + 1);
            row = &row[..end];
            let leading = pending.iter().take_while(|token| token.whitespace).count();
            pending = &pending[leading..];
        }
        lines.push(line_with_tokens(prefix, row));
        first = false;
    }
    lines
}

#[cfg(test)]
mod cost {
    use std::cell::{Cell, RefCell};
    use std::io::Write;
    use std::time::Instant;

    #[derive(Default, serde::Serialize)]
    pub(super) struct Measurements {
        pub(super) parse_ns: u64,
        pub(super) highlight_ns: u64,
        pub(super) wrap_ns: u64,
        pub(super) highlight_calls: usize,
        pub(super) highlight_lines: usize,
        pub(super) wrap_calls: usize,
    }

    thread_local! {
        static ACTIVE: RefCell<Option<Measurements>> = const { RefCell::new(None) };
        static TRACE_HIGHLIGHT: Cell<bool> = const { Cell::new(false) };
        static TRACE_LINES: Cell<bool> = const { Cell::new(false) };
        static LINE_INDEX: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn trace_highlight(lines: bool) {
        TRACE_HIGHLIGHT.set(true);
        TRACE_LINES.set(lines);
    }

    pub(super) struct LineTrace {
        index: usize,
        raw_bytes: usize,
        ends_lf: bool,
        start: Instant,
    }

    pub(super) fn trace_line(raw_line: &str) -> Option<LineTrace> {
        if !TRACE_LINES.get() {
            return None;
        }
        let index = LINE_INDEX.get();
        LINE_INDEX.set(index + 1);
        let raw_bytes = raw_line.len();
        let ends_lf = raw_line.ends_with('\n');
        println!("B20 line event=enter index={index} raw_bytes={raw_bytes} ends_lf={ends_lf}");
        std::io::stdout().flush().unwrap();
        Some(LineTrace {
            index,
            raw_bytes,
            ends_lf,
            start: Instant::now(),
        })
    }

    impl Drop for LineTrace {
        fn drop(&mut self) {
            println!(
                "B20 line event=exit index={} raw_bytes={} ends_lf={} elapsed_ns={}",
                self.index,
                self.raw_bytes,
                self.ends_lf,
                self.start.elapsed().as_nanos()
            );
            std::io::stdout().flush().unwrap();
        }
    }

    fn highlight_marker(event: &str, elapsed_ns: Option<u64>) {
        if TRACE_HIGHLIGHT.get() {
            println!("B20 stage=highlight event={event} elapsed_ns={elapsed_ns:?}");
            std::io::stdout().flush().unwrap();
        }
    }

    pub(super) struct Capture;

    impl Capture {
        pub(super) fn start() -> Self {
            assert!(ACTIVE.replace(Some(Measurements::default())).is_none());
            Self
        }

        pub(super) fn finish(self) -> Measurements {
            ACTIVE.take().unwrap()
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            ACTIVE.take();
        }
    }

    pub(super) enum Stage {
        Parse,
        Highlight,
        Wrap,
    }

    pub(super) struct Timer(Stage, Instant);

    pub(super) fn time(stage: Stage) -> Option<Timer> {
        ACTIVE.with_borrow(|active| {
            active.is_some().then(|| {
                if matches!(stage, Stage::Highlight) {
                    LINE_INDEX.set(0);
                    highlight_marker("enter", None);
                }
                Timer(stage, Instant::now())
            })
        })
    }

    pub(super) fn highlight_line() {
        ACTIVE.with_borrow_mut(|active| {
            if let Some(active) = active {
                active.highlight_lines += 1;
            }
        });
    }

    impl Drop for Timer {
        fn drop(&mut self) {
            let elapsed = u64::try_from(self.1.elapsed().as_nanos()).unwrap();
            ACTIVE.with_borrow_mut(|active| {
                if let Some(active) = active {
                    match self.0 {
                        Stage::Parse => active.parse_ns += elapsed,
                        Stage::Highlight => {
                            active.highlight_ns += elapsed;
                            active.highlight_calls += 1;
                        }
                        Stage::Wrap => {
                            active.wrap_ns += elapsed;
                            active.wrap_calls += 1;
                        }
                    }
                }
            });
            if matches!(self.0, Stage::Highlight) {
                highlight_marker("exit", Some(elapsed));
            }
        }
    }

    pub(super) struct TimedParser<I>(pub(super) I);

    impl<I: Iterator> Iterator for TimedParser<I> {
        type Item = I::Item;

        fn next(&mut self) -> Option<Self::Item> {
            let _measurement = time(Stage::Parse);
            self.0.next()
        }
    }
}

#[cfg(test)]
pub(super) fn measured<T>(render: impl FnOnce() -> T) -> (T, usize, usize) {
    let capture = cost::Capture::start();
    let output = render();
    let cost = capture.finish();
    (output, cost.highlight_calls, cost.wrap_calls)
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    type LinkSignature = (Range<usize>, Arc<str>);
    type RowSignature = Vec<(Line<'static>, Vec<LinkSignature>)>;

    fn signature(rows: &[LinkedLine]) -> RowSignature {
        rows.iter()
            .map(|row| {
                (
                    row.line.clone(),
                    row.links
                        .iter()
                        .map(|link| (link.columns.clone(), Arc::clone(&link.target)))
                        .collect(),
                )
            })
            .collect()
    }

    #[test]
    fn streamed_code_body_rehighlights_only_the_changed_tail_and_matches_fresh() {
        type SegmentSignature = Vec<Vec<(String, Style, Option<Arc<str>>)>>;

        fn segment_signature(lines: &[Vec<Segment>]) -> SegmentSignature {
            lines
                .iter()
                .map(|line| {
                    line.iter()
                        .map(|segment| (segment.text.clone(), segment.style, segment.link.clone()))
                        .collect()
                })
                .collect()
        }

        let mut body = (0..180)
            .map(|index| format!("let value_{index} = {index};\n"))
            .collect::<String>();
        body.push_str("/* first");
        let mut highlights = CodeHighlights::default();
        let initial = cost::Capture::start();
        let first = segment_signature(highlights.block(0, &body, Some("rust")).unwrap());
        assert_eq!(initial.finish().highlight_lines, 181);
        assert_eq!(
            first,
            segment_signature(&highlight_code_lines(&body, "rust").unwrap())
        );

        for (append, expected_lines) in [
            (" comment", 1),
            ("\n", 1),
            ("continued\n\n", 2),
            ("closing */\nlet value = r##\"first", 2),
            ("\ninside \"# still raw\n", 2),
            ("\nend\"##;\r", 2),
            ("\nlet done = 42;", 2),
            ("\n", 1),
            ("\n", 1),
            ("fin", 1),
        ] {
            body.push_str(append);
            let capture = cost::Capture::start();
            let actual = segment_signature(highlights.block(0, &body, Some("rust")).unwrap());
            let actual_lines = capture.finish().highlight_lines;
            let capture = cost::Capture::start();
            let fresh = segment_signature(&highlight_code_lines(&body, "rust").unwrap());
            let fresh_lines = capture.finish().highlight_lines;
            println!("append {append:?}: cached={actual_lines}, fresh={fresh_lines}");
            assert_eq!(actual, fresh, "append {append:?}");
            assert_eq!(actual_lines, expected_lines, "append {append:?}");
        }
    }

    #[test]
    fn streamed_markdown_uses_actual_body_and_matches_fresh_across_fences() {
        let mut source = "[guide](src/guide.rs#L3)\n\n```rust\n".to_owned();
        let mut highlights = CodeHighlights::default();
        for (append, expected_body, expected_lines) in [
            ("let base = 1;", "let base = 1;", 1),
            ("\n", "let base = 1;", 0),
            ("\n", "let base = 1;\n", 1),
            ("/* start", "let base = 1;\n\n/* start", 2),
            (
                "\ncontinued */",
                "let base = 1;\n\n/* start\ncontinued */",
                2,
            ),
            ("\n``", "let base = 1;\n\n/* start\ncontinued */\n``", 2),
            ("`", "let base = 1;\n\n/* start\ncontinued */", 4),
            (
                "\n\n[later](src/later.rs#L9)",
                "let base = 1;\n\n/* start\ncontinued */",
                0,
            ),
        ] {
            source.push_str(append);
            let capture = cost::Capture::start();
            let rows = render_linked_with_highlights(&source, 33, &mut highlights);
            let actual_lines = capture.finish().highlight_lines;
            let capture = cost::Capture::start();
            let fresh = render_linked(&source, 33);
            let fresh_lines = capture.finish().highlight_lines;
            println!("Markdown append {append:?}: cached={actual_lines}, fresh={fresh_lines}");
            assert_eq!(signature(&rows), signature(&fresh), "append {append:?}");
            assert!(
                rows.iter()
                    .flat_map(|row| &row.links)
                    .any(|link| { link.target.as_ref() == "src/guide.rs#L3" })
            );
            assert_eq!(highlights.blocks[0].as_ref().unwrap().source, expected_body);
            assert_eq!(actual_lines, expected_lines, "append {append:?}");
        }

        let mut source =
            "[guide](src/guide.rs#L3)\n\n```rust\nlet base = 1;\n/* pending".to_owned();
        let mut highlights = CodeHighlights::default();
        for (append, expected_body, expected_lines) in [
            ("", "let base = 1;\n/* pending", 2),
            ("\r", "let base = 1;\n/* pending\r", 1),
            ("\n", "let base = 1;\n/* pending", 2),
            ("next */", "let base = 1;\n/* pending\nnext */", 2),
            ("\r", "let base = 1;\n/* pending\nnext */\r", 1),
            ("\n", "let base = 1;\n/* pending\nnext */", 3),
            (
                "let done = 2;",
                "let base = 1;\n/* pending\nnext */\nlet done = 2;",
                2,
            ),
        ] {
            source.push_str(append);
            let capture = cost::Capture::start();
            let rows = render_linked_with_highlights(&source, 33, &mut highlights);
            let actual_lines = capture.finish().highlight_lines;
            let fresh = render_linked(&source, 33);
            println!(
                "Markdown CRLF append {append:?}: cached={actual_lines}, body={:?}",
                highlights.blocks[0].as_ref().unwrap().source
            );
            assert_eq!(signature(&rows), signature(&fresh), "append {append:?}");
            assert_eq!(highlights.blocks[0].as_ref().unwrap().source, expected_body);
            assert_eq!(actual_lines, expected_lines, "append {append:?}");
        }
    }

    #[test]
    fn streamed_code_fallback_discards_the_whole_cached_block_at_each_limit() {
        let prefix = "[guide](src/guide.rs#L3)\n\n```rust\n";
        let bytes = format!(
            "{}//{}",
            format!("//{}\n", ".".repeat(1021)).repeat(63),
            ".".repeat(1022)
        );
        let line_count = format!("{}// x", "// x\n".repeat(MAX_CODE_HIGHLIGHT_LINES - 1));
        let line_bytes = format!("//{}", ".".repeat(MAX_CODE_HIGHLIGHT_LINE_BYTES - 2));

        for (name, body, append) in [
            ("bytes", bytes, "x"),
            ("lines", line_count, "\nx"),
            ("line bytes", line_bytes, "x"),
        ] {
            let mut highlights = CodeHighlights::default();
            let source = format!("{prefix}{body}");
            let capture = cost::Capture::start();
            let initial = render_linked_with_highlights(&source, 8192, &mut highlights);
            let initial_lines = capture.finish().highlight_lines;
            assert!(initial_lines > 0, "{name}: initial highlight");
            assert!(highlights.blocks[0].is_some(), "{name}: initial cache");
            assert!(
                signature(&initial) == signature(&render_linked(&source, 8192)),
                "{name}: initial"
            );

            let overflow = format!("{source}{append}");
            let capture = cost::Capture::start();
            let fallback = render_linked_with_highlights(&overflow, 8192, &mut highlights);
            let fallback_lines = capture.finish().highlight_lines;
            assert_eq!(fallback_lines, 0, "{name}: fallback highlighter");
            assert!(
                highlights.blocks.iter().all(Option::is_none),
                "{name}: cache cleared"
            );
            assert!(
                signature(&fallback) == signature(&render_linked(&overflow, 8192)),
                "{name}: fallback"
            );
            let fallback_rows: Vec<_> = fallback.iter().map(|row| row.line.clone()).collect();
            assert!(
                code_body_styles(&fallback_rows)
                    .iter()
                    .all(|style| style.fg == Some(Color::Cyan)),
                "{name}: complete fallback style"
            );

            let capture = cost::Capture::start();
            let restored = render_linked_with_highlights(&source, 8192, &mut highlights);
            let restored_lines = capture.finish().highlight_lines;
            println!(
                "limit {name}: initial={initial_lines}, fallback={fallback_lines}, restored={restored_lines}"
            );
            assert_eq!(restored_lines, initial_lines, "{name}: fresh rebuild");
            assert!(
                signature(&restored) == signature(&initial),
                "{name}: restored"
            );
        }
    }

    #[test]
    #[ignore = "manual first code highlight cost measurement"]
    fn measure_first_code_highlight_cost() {
        use std::io::Write;
        use std::time::Instant;

        fn marker(value: serde_json::Value) {
            println!("B20 {value}");
            std::io::stdout().flush().unwrap();
        }

        let scenario = std::env::var("B20_SCENARIO").expect("set B20_SCENARIO");
        let profile = std::env::var("B20_PROFILE_LABEL").expect("set B20_PROFILE_LABEL");
        let trace = std::env::var("B20_TRACE").unwrap_or_else(|_| "off".to_owned());
        assert!(matches!(profile.as_str(), "debug" | "release"));
        assert!(matches!(trace.as_str(), "off" | "stage" | "line"));
        if scenario == "split_original" {
            use two_face::re_exports::syntect::highlighting::{HighlightIterator, Highlighter};

            assert_eq!(trace, "off");
            let raw = format!("{}\n", "x".repeat(1023));
            marker(serde_json::json!({
                "phase": "split_setup_enter", "scenario": scenario, "profile_label": profile,
                "debug_assertions": cfg!(debug_assertions), "raw_bytes": raw.len(),
                "ends_lf": raw.ends_with('\n'), "line_count": 2,
            }));
            let syntax = code_syntax("rust").unwrap();
            let syntaxes = code_syntaxes();
            let theme = code_theme();
            let (mut highlight, mut parse) = HighlightLines::new(syntax, theme).state();
            let highlighter = Highlighter::new(theme);
            for index in 0..2 {
                let mut reference =
                    HighlightLines::from_state(theme, highlight.clone(), parse.clone());
                marker(serde_json::json!({"phase": "split_parse_enter", "index": index}));
                let start = Instant::now();
                let operations = parse.parse_line(&raw, syntaxes).unwrap();
                let parse_ns = u64::try_from(start.elapsed().as_nanos()).unwrap();
                marker(serde_json::json!({
                    "phase": "split_parse_exit", "index": index, "parse_ns": parse_ns,
                    "operations": operations.len(),
                }));
                marker(serde_json::json!({"phase": "split_iterator_enter", "index": index}));
                let start = Instant::now();
                let ranges: Vec<_> =
                    HighlightIterator::new(&mut highlight, &operations, &raw, &highlighter)
                        .collect();
                let iterator_ns = u64::try_from(start.elapsed().as_nanos()).unwrap();
                marker(serde_json::json!({
                    "phase": "split_iterator_exit", "index": index, "iterator_ns": iterator_ns,
                    "ranges": ranges.len(),
                }));
                marker(serde_json::json!({"phase": "split_oracle_enter", "index": index}));
                let start = Instant::now();
                let reference_ranges = reference.highlight_line(&raw, syntaxes).unwrap();
                let oracle_ns = u64::try_from(start.elapsed().as_nanos()).unwrap();
                let (reference_highlight, reference_parse) = reference.state();
                let equal = ranges == reference_ranges
                    && highlight == reference_highlight
                    && parse == reference_parse;
                marker(serde_json::json!({
                    "phase": "split_oracle_exit", "index": index, "oracle_ns": oracle_ns,
                    "ranges_and_states_equal": equal,
                }));
                assert!(equal);
            }
            return;
        }
        let (body, prefix, width) = match scenario.as_str() {
            "original" => (
                format!(
                    "{}{}",
                    format!("{}\n", "x".repeat(1023)).repeat(63),
                    "x".repeat(1024)
                ),
                "[guide](src/guide.rs#L3)\n\n```rust\n",
                160,
            ),
            "comment" => (
                format!(
                    "{}//{}",
                    format!("//{}\n", ".".repeat(1021)).repeat(63),
                    ".".repeat(1022)
                ),
                "[guide](src/guide.rs#L3)\n\n```rust\n",
                160,
            ),
            "ordinary" => {
                let mut body = "fn inspect() {\n".to_owned();
                for index in 0..472 {
                    body.push_str(&format!(
                        "    let sample_{index:04} = (\"中文流式\", \"local streaming code {index:04}\");\n"
                    ));
                }
                body.push_str("    let next = ");
                (body, "[stage](src/cost.rs#L7)\n\n```rust\n", 132)
            }
            _ => panic!("unknown B20_SCENARIO: {scenario}"),
        };
        let source = format!("{prefix}{body}");
        marker(serde_json::json!({
            "phase": "initial_enter", "scenario": scenario, "profile_label": profile,
            "debug_assertions": cfg!(debug_assertions), "trace": trace, "width": width,
            "source_bytes": source.len(), "source_lines": source.split('\n').count(),
            "body_bytes": body.len(), "body_lines": body.split('\n').count(),
        }));
        if trace != "off" {
            cost::trace_highlight(trace == "line");
        }
        let mut highlights = CodeHighlights::default();
        let capture = cost::Capture::start();
        let start = Instant::now();
        let initial = render_linked_with_highlights(&source, width, &mut highlights);
        let total_ns = u64::try_from(start.elapsed().as_nanos()).unwrap();
        let stages = capture.finish();
        let cached_body = &highlights.blocks[0].as_ref().unwrap().source;
        marker(serde_json::json!({
            "phase": "initial_exit", "total_ns": total_ns, "stages": stages,
            "actual_body_bytes": cached_body.len(),
            "actual_body_lines": cached_body.split('\n').count(), "output_rows": initial.len(),
        }));
        assert_eq!(cached_body, &body);
        assert_eq!(stages.highlight_calls, 1);
        assert_eq!(stages.highlight_lines, body.split('\n').count());
        assert!(stages.wrap_calls > 0);

        marker(serde_json::json!({"phase": "oracle_render_enter"}));
        let capture = cost::Capture::start();
        let start = Instant::now();
        let fresh = render_linked(&source, width);
        let total_ns = u64::try_from(start.elapsed().as_nanos()).unwrap();
        let stages = capture.finish();
        marker(serde_json::json!({
            "phase": "oracle_render_exit", "total_ns": total_ns,
            "stages": stages, "output_rows": fresh.len(),
        }));
        marker(serde_json::json!({"phase": "signature_enter"}));
        let start = Instant::now();
        let equal = signature(&initial) == signature(&fresh);
        marker(serde_json::json!({
            "phase": "signature_exit", "equal": equal,
            "total_ns": u64::try_from(start.elapsed().as_nanos()).unwrap(),
        }));
        assert!(equal);
    }

    #[test]
    #[ignore = "manual Markdown open-block append cost measurement"]
    fn measure_markdown_stage_cost_open_block_append() {
        use std::time::Instant;

        let mut code = String::new();
        for index in 0..472 {
            code.push_str(&format!(
                "    let sample_{index:04} = (\"中文流式\", \"local streaming code {index:04}\");\n"
            ));
        }
        let mut source =
            format!("[stage](src/cost.rs#L7)\n\n```rust\nfn inspect() {{\n{code}    let next = ");
        let mut highlights = CodeHighlights::default();
        let capture = cost::Capture::start();
        let start = Instant::now();
        let initial = render_linked_with_highlights(&source, 132, &mut highlights);
        let initial_ns = u64::try_from(start.elapsed().as_nanos()).unwrap();
        let initial_stages = capture.finish();
        assert_eq!(initial_stages.highlight_lines, 474);
        assert_eq!(signature(&initial), signature(&render_linked(&source, 132)));

        let mut samples = Vec::new();
        for (index, (append, expected_cached, expected_fresh)) in [
            ("1", 1, 474),
            ("2;\n", 1, 474),
            ("    // streamed", 2, 475),
            ("\n", 0, 475),
            ("    let another = ", 2, 476),
            ("3;", 1, 476),
        ]
        .into_iter()
        .enumerate()
        {
            source.push_str(append);
            let order = if index % 2 == 0 {
                [false, true]
            } else {
                [true, false]
            };
            let mut results = Vec::new();
            for cached in order {
                let capture = cost::Capture::start();
                let start = Instant::now();
                let rows = if cached {
                    render_linked_with_highlights(&source, 132, &mut highlights)
                } else {
                    render_linked(&source, 132)
                };
                let total_ns = u64::try_from(start.elapsed().as_nanos()).unwrap();
                let stages = capture.finish();
                assert_eq!(
                    stages.highlight_lines,
                    if cached {
                        expected_cached
                    } else {
                        expected_fresh
                    }
                );
                assert!(stages.wrap_calls > 0);
                results.push((cached, rows, total_ns, stages));
            }
            assert_eq!(signature(&results[0].1), signature(&results[1].1));
            assert!(
                results[0]
                    .1
                    .iter()
                    .flat_map(|row| &row.links)
                    .any(|link| { link.target.as_ref() == "src/cost.rs#L7" })
            );
            samples.push(serde_json::json!({
                "index": index,
                "source_utf8_bytes": source.len(),
                "runs": results.iter().map(|(cached, _, total_ns, stages)| serde_json::json!({
                    "mode": if *cached { "cached" } else { "fresh" },
                    "total_ns": total_ns,
                    "stages": stages,
                })).collect::<Vec<_>>(),
            }));
        }
        println!(
            "{}",
            serde_json::json!({
                "scenario": "open_code_appending_ordered_comparison",
                "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
                "width": 132,
                "initial_total_ns": initial_ns,
                "initial_stages": initial_stages,
                "samples": samples,
            })
        );
    }

    #[test]
    #[ignore = "manual Markdown stage cost measurement"]
    fn measure_markdown_stage_cost() {
        use sha2::{Digest, Sha256};
        use std::time::Instant;

        let mut code = String::new();
        for index in 0..472 {
            code.push_str(&format!(
                "    let sample_{index:04} = (\"中文流式\", \"local streaming code {index:04}\");\n"
            ));
        }
        let closed = format!(
            "# Synthetic stream / 流式正文\n\n```rust\nfn inspect() {{\n{code}}}\n```\n\nB20-TEXT-END\n"
        );
        let tail = format!("{closed}\n// 增长 growth: {}\n", "x".repeat(1000));
        let open = format!(
            "# Synthetic stream / 流式正文\n\n```rust\nfn inspect() {{\n{code}    let next = 1;\n"
        );
        let plain = tail.replacen("```rust", "```b20-unknown-language", 1);
        for (name, source) in [
            ("closed_code", closed.clone()),
            ("closed_code_with_tail", tail),
            ("open_code_append", open),
            ("unknown_language_control", plain),
        ] {
            let mut expected = None;
            let mut samples = Vec::new();
            for index in 0..6 {
                let capture = cost::Capture::start();
                let start = Instant::now();
                let rows = render_linked(&source, 132);
                let total_ns = u64::try_from(start.elapsed().as_nanos()).unwrap();
                let stages = capture.finish();
                let actual = signature(&rows);
                if let Some(expected) = &expected {
                    assert_eq!(&actual, expected);
                } else {
                    assert_eq!(actual, signature(&render_linked(&source, 132)));
                    expected = Some(actual);
                }
                let measured = stages.parse_ns + stages.highlight_ns + stages.wrap_ns;
                assert!(measured <= total_ns);
                samples.push(serde_json::json!({
                    "index": index,
                    "total_ns": total_ns,
                    "other_ns": total_ns - measured,
                    "stages": stages,
                }));
            }
            let output = format!("{:?}", expected.unwrap());
            println!(
                "{}",
                serde_json::json!({
                    "scenario": name,
                    "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
                    "source_utf8_bytes": source.len(),
                    "width": 132,
                    "output_sha256": format!("{:x}", Sha256::digest(output.as_bytes())),
                    "samples": samples,
                })
            );
        }

        let mut highlights = CodeHighlights::default();
        let (initial, calls, _) =
            measured(|| render_linked_with_highlights(&closed, 132, &mut highlights));
        assert_eq!(calls, 1);
        assert_eq!(signature(&initial), signature(&render_linked(&closed, 132)));
        let mut previous = None;
        let mut samples = Vec::new();
        for index in 0..6 {
            let source = format!(
                "{closed}\n[stage {index}](src/cost.rs#L7)\n\n{} {index}\n",
                "x".repeat(1000)
            );
            assert_ne!(previous.as_deref(), Some(source.as_str()));
            previous = Some(source.clone());
            let order = if index % 2 == 0 {
                [false, true]
            } else {
                [true, false]
            };
            let mut results = Vec::new();
            for cached in order {
                let capture = cost::Capture::start();
                let start = Instant::now();
                let rows = if cached {
                    render_linked_with_highlights(&source, 132, &mut highlights)
                } else {
                    render_linked(&source, 132)
                };
                let total_ns = u64::try_from(start.elapsed().as_nanos()).unwrap();
                let stages = capture.finish();
                assert_eq!(stages.highlight_calls, usize::from(!cached));
                assert!(stages.wrap_calls > 0);
                results.push((cached, rows, total_ns, stages));
            }
            let first_signature = signature(&results[0].1);
            let second_signature = signature(&results[1].1);
            assert_eq!(first_signature, second_signature);
            assert!(
                results[0]
                    .1
                    .iter()
                    .flat_map(|row| &row.links)
                    .any(|link| link.target.as_ref() == "src/cost.rs#L7")
            );
            let output = format!("{first_signature:?}");
            samples.push(serde_json::json!({
                "index": index,
                "source_sha256": format!("{:x}", Sha256::digest(source.as_bytes())),
                "output_sha256": format!("{:x}", Sha256::digest(output.as_bytes())),
                "runs": results.iter().map(|(cached, _, total_ns, stages)| serde_json::json!({
                    "mode": if *cached { "cached" } else { "fresh" },
                    "total_ns": total_ns,
                    "stages": stages,
                })).collect::<Vec<_>>(),
            }));
        }
        println!(
            "{}",
            serde_json::json!({
                "scenario": "closed_code_changing_tail_ordered_comparison",
                "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
                "width": 132,
                "warm_highlight_calls": calls,
                "samples": samples,
            })
        );
    }

    #[test]
    fn cached_highlights_keep_fresh_links_and_do_not_retain_fallback_sources() {
        let mut highlights = CodeHighlights::default();
        let base = "[late][target]\n\n```rust\nlet answer = 42;\n```\n";
        let (first, calls, _) =
            measured(|| render_linked_with_highlights(base, 60, &mut highlights));
        assert_eq!(calls, 1);
        assert_eq!(signature(&first), signature(&render_linked(base, 60)));
        assert!(first.iter().all(|row| row.links.is_empty()));

        let resolved = format!("{base}\n[target]: src/late.rs#L7\n");
        let (rows, calls, _) =
            measured(|| render_linked_with_highlights(&resolved, 60, &mut highlights));
        assert_eq!(calls, 0);
        assert_eq!(signature(&rows), signature(&render_linked(&resolved, 60)));
        assert!(
            rows.iter()
                .flat_map(|row| &row.links)
                .any(|link| link.target.as_ref() == "src/late.rs#L7")
        );
        assert_ne!(signature(&first), signature(&rows));

        let quoted =
            "[late][target]\n\n> ```rust\n> let answer = 42;\n> ```\n\n[target]: src/late.rs#L7\n";
        let (quoted_rows, calls, _) =
            measured(|| render_linked_with_highlights(quoted, 30, &mut highlights));
        assert_eq!(calls, 0);
        assert_eq!(
            signature(&quoted_rows),
            signature(&render_linked(quoted, 30))
        );
        assert_ne!(signature(&quoted_rows), signature(&rows));

        let long_line = "x".repeat(MAX_CODE_HIGHLIGHT_LINE_BYTES + 1);
        let unknown = format!("{}\n", "x".repeat(512)).repeat(64);
        let fallback =
            format!("```rust\n{long_line}\n```\n\n```b20-unknown-language\n{unknown}```\n");
        for suffix in ["first", "second"] {
            let source = format!("{fallback}\n{suffix}\n");
            let (rows, calls, _) =
                measured(|| render_linked_with_highlights(&source, 60, &mut highlights));
            println!(
                "fallback {suffix}: highlighter={calls}, retained={}",
                highlights.blocks.iter().flatten().count()
            );
            assert_eq!(calls, 2);
            assert!(highlights.blocks.iter().all(Option::is_none));
            assert_eq!(signature(&rows), signature(&render_linked(&source, 60)));
        }
        render_linked_with_highlights("no code blocks", 60, &mut highlights);
        assert!(highlights.blocks.is_empty());
    }

    #[test]
    fn terminal_width_ignores_controls_and_counts_halfwidth_handakuten() {
        assert_eq!(display_width("a\u{1b}\u{9b}ﾊﾟb"), 4);
    }

    #[test]
    fn halfwidth_sound_marks_keep_inline_style_and_link_columns() {
        for label in ["ｶﾞ", "ﾊﾟ"] {
            let rows = render_linked(&format!("**[{label}]({label})**"), 80);
            let row = &rows[0];
            assert_eq!(row.line.to_string(), format!("    {label}"));
            assert!(
                row.line
                    .spans
                    .iter()
                    .filter(|span| !span.content.trim().is_empty())
                    .all(|span| span
                        .style
                        .add_modifier
                        .contains(Modifier::BOLD | Modifier::UNDERLINED))
            );
            assert_eq!(row.links.len(), 1);
            assert_eq!(row.links[0].columns, 4..6);
            assert_eq!(row.links[0].target.as_ref(), label);
        }
    }

    #[test]
    fn long_paragraph_wrap_preserves_all_words_and_the_tail() {
        let source = "word 中文 ".repeat(8_000) + "FINAL WORD";
        let lines = render(&source, 48);
        assert!(lines.last().unwrap().to_string().contains("FINAL WORD"));
        assert!(lines.iter().all(|line| line.width() <= 48));
        let visible: String = lines.iter().map(Line::to_string).collect();
        assert_eq!(visible.matches("word").count(), 8_000);
        assert_eq!(visible.matches("中文").count(), 8_000);
    }

    fn visible(lines: &[Line<'static>]) -> String {
        lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn code_body_lines(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .filter_map(|line| line.to_string().strip_prefix("    │ ").map(str::to_owned))
            .collect()
    }

    fn code_style_for(lines: &[Line<'static>], text: &str) -> Style {
        lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content.contains(text))
            .unwrap_or_else(|| panic!("rendered code does not contain {text:?}"))
            .style
    }

    fn code_body_styles(lines: &[Line<'static>]) -> Vec<Style> {
        lines
            .iter()
            .filter(|line| line.to_string().starts_with("    │ "))
            .flat_map(|line| &line.spans)
            .filter(|span| span.content != "    " && span.content != "│ ")
            .map(|span| span.style)
            .collect()
    }

    #[test]
    fn renders_inline_markdown_without_source_delimiters() {
        let lines = render(
            "A **bold** and *emphasis* with ~~old~~, `code`, and [link](https://example.test).",
            100,
        );
        let text = visible(&lines);
        assert_eq!(
            text,
            "    A bold and emphasis with old, code, and link (https://example.test)."
        );
        assert!(lines[0].spans.iter().any(|span| {
            span.content == "bold" && span.style.add_modifier.contains(Modifier::BOLD)
        }));
        assert!(lines[0].spans.iter().any(|span| {
            span.content == "emphasis" && span.style.add_modifier.contains(Modifier::ITALIC)
        }));
        assert!(lines[0].spans.iter().all(|span| span.style.bg.is_none()));
    }

    #[test]
    fn link_columns_follow_wrapping_wide_labels_and_nested_styles() {
        let rows = render_linked("前 [**中文** code](src/a.rs#L2) / [b](src/b.rs:3)", 19);
        let mut first = String::new();
        let mut second = String::new();
        for row in rows {
            let text = row.line.to_string();
            for link in row.links {
                assert!(link.columns.start >= 4 && link.columns.end <= 19);
                let mut column = 0;
                let mut selected = String::new();
                for grapheme in text.graphemes(true) {
                    if link.columns.contains(&column) {
                        selected.push_str(grapheme);
                    }
                    column += grapheme.width();
                }
                match link.target.as_ref() {
                    "src/a.rs#L2" => first.push_str(&selected),
                    "src/b.rs:3" => second.push_str(&selected),
                    target => panic!("unexpected target {target}"),
                }
            }
        }
        assert_eq!(first.replace(' ', ""), "中文code(src/a.rs#L2)");
        assert_eq!(second.replace(' ', ""), "b(src/b.rs:3)");
        assert!(
            render_linked("```md\n[not a link](src/a.rs)\n```", 30)
                .iter()
                .all(|row| row.links.is_empty())
        );
    }

    #[test]
    fn renders_link_targets_without_repeating_autolinks() {
        let lines = render(
            "[docs](docs/README.md), <https://example.test>, and [https://same.test](https://same.test).",
            100,
        );
        assert_eq!(
            visible(&lines),
            "    docs (docs/README.md), https://example.test, and https://same.test."
        );
    }

    #[test]
    fn hides_repeated_source_path_before_supported_position_suffix() {
        let source = "[bookmarks.py](bookmarks.py#L6) [src/bookmarks.py](src/bookmarks.py:6:2) [src/bookmarks.py](src/bookmarks.py#L6-L9) [descriptive](bookmarks.py#L6) [bookmarks.py](bookmarks.py#section)";
        let lines = render(source, 200);
        assert_eq!(
            visible(&lines),
            "    bookmarks.py src/bookmarks.py src/bookmarks.py descriptive (bookmarks.py#L6) bookmarks.py (bookmarks.py#section)"
        );
        let linked = render_linked(source, 200);
        assert!(linked.iter().any(|row| {
            let text = row.line.to_string();
            row.links.iter().any(|link| {
                if link.target.as_ref() != "bookmarks.py#L6" {
                    return false;
                }
                let mut column = 0;
                let mut selected = String::new();
                for grapheme in text.graphemes(true) {
                    if link.columns.contains(&column) {
                        selected.push_str(grapheme);
                    }
                    column += grapheme.width();
                }
                selected == "bookmarks.py"
            })
        }));
    }

    #[test]
    fn preserves_literal_underscores_in_source_path_labels_and_click_targets() {
        let source = "[worklog/__main__.py](worklog/__main__.py)";
        let linked = render_linked(source, 200);
        assert_eq!(
            visible(
                &linked
                    .iter()
                    .map(|row| row.line.clone())
                    .collect::<Vec<_>>()
            ),
            "    worklog/__main__.py"
        );

        let (text, link) = linked
            .iter()
            .flat_map(|row| {
                let text = row.line.to_string();
                row.links.iter().map(move |link| (text.clone(), link))
            })
            .find(|(_, link)| link.target.as_ref() == "worklog/__main__.py")
            .expect("source path label should remain clickable");
        let mut column = 0;
        let mut selected = String::new();
        for grapheme in text.graphemes(true) {
            if link.columns.contains(&column) {
                selected.push_str(grapheme);
            }
            column += grapheme.width();
        }
        assert_eq!(selected, "worklog/__main__.py");
    }

    #[test]
    fn keeps_adjacent_literal_source_path_labels_from_crossing_link_boundaries() {
        let source =
            "[worklog/__main__.py](worklog/__main__.py)[worklog/__main__.py](worklog/__main__.py)";
        let linked = render_linked(source, 200);
        assert_eq!(
            visible(
                &linked
                    .iter()
                    .map(|row| row.line.clone())
                    .collect::<Vec<_>>()
            ),
            "    worklog/__main__.pyworklog/__main__.py"
        );

        let row = linked
            .iter()
            .find(|row| !row.links.is_empty())
            .expect("adjacent source links should remain clickable");
        let text = row.line.to_string();
        let link = row
            .links
            .iter()
            .find(|link| link.target.as_ref() == "worklog/__main__.py")
            .expect("both source links should keep their target");
        let mut column = 0;
        let mut selected = String::new();
        for grapheme in text.graphemes(true) {
            if link.columns.contains(&column) {
                selected.push_str(grapheme);
            }
            column += grapheme.width();
        }
        assert_eq!(selected, "worklog/__main__.pyworklog/__main__.py");
    }

    #[test]
    fn wraps_link_target_and_preserves_nested_inline_style() {
        let lines = render("See [**中文文档**](docs/README.md) for details.", 24);
        assert!(lines.iter().all(|line| line.width() <= 24));
        let text = visible(&lines);
        assert!(text.contains("中文文档"));
        assert!(text.contains("docs/README.md"));
        assert!(lines.iter().flat_map(|line| line.spans.iter()).any(|span| {
            span.content.contains("中文文档") && span.style.add_modifier.contains(Modifier::BOLD)
        }));
    }

    #[test]
    fn wraps_cjk_and_latin_with_the_same_body_indent() {
        let lines = render("这是一段没有空格的中文内容，需要在窄终端保持正文缩进。", 18);
        assert!(lines.len() > 2);
        assert!(
            lines
                .iter()
                .all(|line| line.to_string().starts_with("    "))
        );
        let text = visible(&lines).replace("    ", "");
        assert!(text.contains("中文内容"));
        assert!(text.contains("正文缩进"));
    }

    #[test]
    fn wraps_user_text_with_prefix_and_removes_no_content() {
        let lines = plain_lines(
            "一段很长的中文用户输入，需要保持竖线前缀。",
            16,
            "  │ ",
            style::emphasis(),
            style::body(),
        );
        assert!(lines.len() > 2);
        assert!(
            lines
                .iter()
                .all(|line| line.to_string().starts_with("  │ "))
        );
        assert!(visible(&lines).contains("用户输入"));
    }

    #[test]
    fn code_fence_preserves_text_without_background_rectangles() {
        let lines = render("```rust\nfn main() {}\n```", 80);
        assert!(visible(&lines).contains("fn main() {}"));
        assert!(
            lines
                .iter()
                .flat_map(|line| line.spans.iter())
                .all(|span| span.style.bg.is_none())
        );
    }

    #[test]
    fn language_fence_highlights_tokens_and_multiline_syntax_without_changing_text() {
        let code = "/* first line\nstill a comment */\nfn answer() { let value = 42; }";
        let source = format!("```rust title=answer.rs\n{code}\n```");
        let lines = render(&source, 100);
        let text = visible(&lines);

        assert!(text.contains("┌─ rust title=answer.rs"));
        assert_eq!(code_body_lines(&lines).join("\n"), code);
        assert_eq!(
            code_style_for(&lines, "first line").fg,
            code_style_for(&lines, "still a comment").fg,
            "the second line stays inside the block comment"
        );
        assert_ne!(
            code_style_for(&lines, "let"),
            code_style_for(&lines, "still a comment"),
            "language tokens receive distinct styles"
        );
        assert!(
            lines
                .iter()
                .flat_map(|line| &line.spans)
                .all(|span| span.style.bg.is_none())
        );
    }

    #[test]
    fn unhighlightable_code_falls_back_to_complete_cyan_text() {
        for (source, expected) in [
            ("```\nplain text\n```", "plain text"),
            ("```\nplain text\n\n```", "plain text\n"),
            ("```unknown-language\nplain text\n```", "plain text"),
        ] {
            let lines = render(source, 80);
            assert_eq!(code_body_lines(&lines).join("\n"), expected);
            assert!(
                code_body_styles(&lines)
                    .iter()
                    .all(|style| style.fg == Some(Color::Cyan))
            );
        }

        let long_line = "x".repeat(MAX_CODE_HIGHLIGHT_LINE_BYTES + 1);
        let source = format!("```rust\n{long_line}\n```");
        let lines = render(&source, 80);
        assert_eq!(code_body_lines(&lines).concat(), long_line);
        assert!(
            code_body_styles(&lines)
                .iter()
                .all(|style| style.fg == Some(Color::Cyan))
        );

        let comment_line = format!("// {}\n", "x".repeat(1_000));
        let large_block = comment_line.repeat(66);
        assert!(large_block.len() > MAX_CODE_HIGHLIGHT_BYTES);
        let source = format!("```rust\n{large_block}```");
        let lines = render(&source, 80);
        assert_eq!(
            code_body_lines(&lines).concat(),
            large_block.trim_end_matches('\n').replace('\n', "")
        );
        assert!(
            code_body_styles(&lines)
                .iter()
                .all(|style| style.fg == Some(Color::Cyan))
        );
    }

    #[test]
    fn open_fence_stream_updates_rehighlight_from_the_current_block_start() {
        let first = render("```rust\n/* first", 80);
        let updated = render("```rust\n/* first\ncontinuing", 80);

        assert_eq!(code_body_lines(&first).join("\n"), "/* first");
        assert_eq!(code_body_lines(&updated).join("\n"), "/* first\ncontinuing");
        assert_eq!(
            code_style_for(&updated, "first").fg,
            code_style_for(&updated, "continuing").fg,
            "the open block comment continues across streamed lines"
        );
    }

    #[test]
    fn narrow_code_wrapping_preserves_unicode_graphemes_and_display_width() {
        let code = "const label = \"界🙂\";";
        let source = format!("```ts\n{code}\n```");
        let lines = render(&source, 18);

        assert!(lines.iter().all(|line| line.width() <= 18));
        assert_eq!(code_body_lines(&lines).concat(), code);
    }

    #[test]
    fn renders_ordered_task_and_nested_list_markers() {
        let lines = render("1. first\n  - nested\n- [x] done", 80);
        let text = visible(&lines);
        assert!(text.contains("1. first"));
        assert!(text.contains("• nested"));
        assert!(text.contains("☑"));
    }

    #[test]
    fn renders_table_cells_without_discarding_content() {
        let lines = render(
            "| file | change |\n| --- | --- |\n| src/main.rs | add **bold** text |",
            80,
        );
        let text = visible(&lines);
        assert!(text.contains("file"));
        assert!(text.contains("src/main.rs"));
        assert!(text.contains("add bold text"));
        assert!(
            lines
                .iter()
                .flat_map(|line| line.spans.iter())
                .all(|span| span.style.bg.is_none())
        );
    }

    #[test]
    fn table_column_boundaries_and_alignments_stay_consistent_across_rows() {
        let source = concat!(
            "| Left | Center | Right |\n",
            "| :--- | :----: | ----: |\n",
            "| a | cc | r |\n",
            "| longer | middle | wider |\n",
        );
        let rows: Vec<String> = render(source, 80).iter().map(Line::to_string).collect();
        let cells = |value: &str| -> Vec<&str> {
            let row = rows.iter().find(|row| row.contains(value)).unwrap();
            let cells: Vec<&str> = row.split('│').collect();
            assert_eq!(cells.len(), 3, "expected three columns in {row:?}");
            cells
        };
        let header = cells("Left");
        let short = cells("cc");
        let long = cells("longer");

        for column in 0..2 {
            assert_eq!(display_width(header[column]), display_width(short[column]));
            assert_eq!(display_width(header[column]), display_width(long[column]));
        }
        assert_eq!(short[0].find('a'), long[0].find("longer"));
        assert_eq!(
            short[1].len() - short[1].trim_start().len(),
            short[1].len() - short[1].trim_end().len(),
        );
        assert_eq!(short[2].trim_end().len(), long[2].trim_end().len());
    }

    #[test]
    fn table_wraps_long_unicode_cells_without_losing_content() {
        let source = concat!(
            "| Owner | Description | State |\n",
            "| --- | --- | --- |\n",
            "| a\\|b | 中文内容 Cafe\u{301}👩\u{200d}💻 and **重要** words continue across the table until FINALTAIL | ready |\n",
            "| another | short | done |\n",
        );
        let lines = render(source, 52);
        let text = visible(&lines);
        assert!(lines.iter().all(|line| line.width() <= 52), "{text}");
        for expected in [
            "a|b",
            "中文内容",
            "Cafe\u{301}👩\u{200d}💻",
            "重要",
            "FINALTAIL",
        ] {
            assert!(text.contains(expected), "missing {expected:?}: {text}");
        }
        assert!(lines.iter().flat_map(|line| &line.spans).any(|span| {
            span.content.contains("重要") && span.style.add_modifier.contains(Modifier::BOLD)
        }));
        let boundaries: Vec<_> = lines
            .iter()
            .map(Line::to_string)
            .filter(|row| row.contains('│'))
            .map(|row| {
                row.split('│')
                    .take(2)
                    .map(display_width)
                    .collect::<Vec<_>>()
            })
            .collect();
        assert!(boundaries.len() > 3, "the long cell should wrap: {text}");
        assert!(boundaries.iter().all(|row| *row == boundaries[0]), "{text}");
    }

    #[test]
    fn narrow_table_records_keep_empty_cells_headers_and_row_groups() {
        let source = concat!(
            "| | Second Column | Third Column | Fourth Column | Fifth Column |\n",
            "| --- | --- | --- | --- | --- |\n",
            "| apple | bravo | charlie | delta | echo |\n",
            "| foxtrot | | hotel | india | juliet |\n",
        );
        let lines = render(source, 52);
        let text = visible(&lines);
        assert!(lines.iter().all(|line| line.width() <= 52), "{text}");
        for expected in [
            "Column 1: apple",
            "Second Column: bravo",
            "Third Column: charlie",
            "Fourth Column: delta",
            "Fifth Column: echo",
            "Column 1: foxtrot",
            "Third Column: hotel",
            "Fourth Column: india",
            "Fifth Column: juliet",
        ] {
            assert!(text.contains(expected), "missing {expected:?}: {text}");
        }
        assert!(
            lines
                .iter()
                .any(|line| line.to_string().trim() == "Second Column:")
        );
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.to_string().trim() == "───")
                .count(),
            1
        );
    }

    #[test]
    fn header_only_table_stays_visible_in_grid_and_records() {
        let source = concat!(
            "| | Second Column | Third Column | Fourth Column | Fifth Column |\n",
            "| --- | --- | --- | --- | --- |\n",
        );
        let wide = visible(&render(source, 120));
        assert!(wide.contains('│'), "{wide}");
        let narrow = render(source, 32);
        let text = visible(&narrow);
        assert!(narrow.iter().all(|line| line.width() <= 32), "{text}");
        for expected in [
            "Column 1",
            "Second Column",
            "Third Column",
            "Fourth Column",
            "Fifth Column",
        ] {
            assert!(text.contains(expected), "missing {expected:?}: {text}");
        }
    }

    #[test]
    fn table_link_hits_follow_alignment_padding_and_wrapped_cells() {
        let source = concat!(
            "| Topic | Source |\n",
            "| --- | ---: |\n",
            "| 前👩\u{200d}💻 | [src/a.rs](src/a.rs#L2) |\n",
            "| longer name | [src/super_long_name.rs](src/super_long_name.rs#L3) |\n",
        );
        let wide = render_linked(source, 80);
        let row = wide
            .iter()
            .find(|row| row.line.to_string().contains("src/a.rs"))
            .unwrap();
        let text = row.line.to_string();
        let byte = text.find("src/a.rs").unwrap();
        let start = display_width(&text[..byte]);
        let link = row
            .links
            .iter()
            .find(|link| link.target.as_ref() == "src/a.rs#L2")
            .unwrap();
        assert_eq!(link.columns, start..start + display_width("src/a.rs"));
        assert!(text[..byte].ends_with(' '));

        let narrow = render_linked(source, 32);
        let mut hit_text = String::new();
        let mut hit_rows = 0;
        for row in &narrow {
            let text = row.line.to_string();
            let mut column = 0;
            let mut hit_this_row = false;
            for grapheme in text.graphemes(true) {
                let end = column + grapheme_width(grapheme);
                if row.links.iter().any(|link| {
                    link.target.as_ref() == "src/super_long_name.rs#L3"
                        && link.columns.start <= column
                        && end <= link.columns.end
                }) {
                    hit_text.push_str(grapheme);
                    hit_this_row = true;
                }
                column = end;
            }
            hit_rows += usize::from(hit_this_row);
        }
        assert!(hit_rows > 1, "the source label should wrap");
        assert_eq!(hit_text, "src/super_long_name.rs");
    }

    #[test]
    fn partial_table_row_and_completed_row_keep_grid_layout() {
        let header = "| Name | Note | State |\n| --- | --- | --- |\n";
        let partial = render(&format!("{header}| row | sta"), 32);
        let complete = render(&format!("{header}| row | stable text | done |\n"), 32);
        for (lines, expected) in [(&partial, "sta"), (&complete, "stable text")] {
            let text = visible(lines);
            assert!(text.contains(expected), "{text}");
            assert!(text.contains('│'), "{text}");
            assert!(lines.iter().all(|line| line.width() <= 32), "{text}");
        }
    }

    #[test]
    fn table_rows_keep_quote_and_list_prefixes() {
        let quote = render(
            "> | Name | State |\n> | --- | --- |\n> | item | ready |\n",
            52,
        );
        let quote_row = quote
            .iter()
            .find(|row| row.to_string().contains("item"))
            .unwrap();
        assert!(quote_row.to_string().starts_with("    │ "));

        let list = render(
            "- Summary\n\n  | Name | State |\n  | --- | --- |\n  | item | ready |\n",
            52,
        );
        let list_row = list
            .iter()
            .find(|row| row.to_string().contains("item"))
            .unwrap();
        assert!(list_row.to_string().starts_with("      "));
    }
}
