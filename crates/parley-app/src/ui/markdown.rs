//! Block Markdown for chat messages: pulldown-cmark events folded into a small block model,
//! then drawn with GPUI primitives (paragraphs, headings, lists, quotes, inline code, fenced
//! code with a copy button, tables, rules). `@Claude` / `@Codex` / `@Antigravity` / `@agy`
//! mentions are tinted wherever they appear outside code.

use std::ops::Range;

use gpui::{
    div, prelude::*, px, AnyElement, ClipboardItem, FontStyle, FontWeight, HighlightStyle, Hsla,
    SharedString, StrikethroughStyle, StyledText, UnderlineStyle,
};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use super::components::icon;
use super::i18n::Lang;
use super::theme::{self, c};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strike: bool,
    pub link: bool,
    pub mention: bool,
}

impl Style {
    fn is_plain(&self) -> bool {
        *self == Style::default()
    }
}

/// A run of text with non-overlapping, ordered style spans.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Inline {
    pub text: String,
    pub spans: Vec<(Range<usize>, Style)>,
}

impl Inline {
    fn push(&mut self, text: &str, style: Style) {
        if text.is_empty() {
            return;
        }
        if style.code {
            self.push_raw(text, style);
            return;
        }
        // Split out @mentions so they can be tinted.
        let mut rest = text;
        while let Some((start, end)) = find_mention(rest) {
            self.push_raw(&rest[..start], style);
            self.push_raw(&rest[start..end], Style { mention: true, ..style });
            rest = &rest[end..];
        }
        self.push_raw(rest, style);
    }

    fn push_raw(&mut self, text: &str, style: Style) {
        if text.is_empty() {
            return;
        }
        let start = self.text.len();
        self.text.push_str(text);
        let end = self.text.len();
        if style.is_plain() {
            return;
        }
        if let Some((last, s)) = self.spans.last_mut() {
            if last.end == start && *s == style {
                last.end = end;
                return;
            }
        }
        self.spans.push((start..end, style));
    }

    fn trim_end(&mut self) {
        let trimmed = self.text.trim_end().len();
        self.text.truncate(trimmed);
        self.spans.retain_mut(|(r, _)| {
            r.end = r.end.min(trimmed);
            r.start < r.end
        });
    }

    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty()
    }
}

const MENTIONS: [&str; 5] = ["antigravity", "claude-code", "claude", "codex", "agy"];

/// Byte range of the first `@name` mention in `s` (not inside a word, e-mail, or bare domain).
pub fn find_mention(s: &str) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    let mut from = 0;
    while let Some((off, at_len)) = s[from..].char_indices().find_map(|(i, ch)| {
        if ch == '@' || ch == '＠' {
            Some((i, ch.len_utf8()))
        } else {
            None
        }
    }) {
        let at = from + off;
        let prev_ok = at == 0
            || !(bytes[at - 1].is_ascii_alphanumeric()
                || bytes[at - 1] == b'_'
                || bytes[at - 1] == b'.');
        let word_start = at + at_len;
        if prev_ok && word_start < s.len() {
            let word_end = s[word_start..]
                .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'))
                .map(|i| word_start + i)
                .unwrap_or(s.len());
            let followed_by_domain = s[word_end..]
                .strip_prefix('.')
                .and_then(|rest| rest.chars().next())
                .map(|ch| ch.is_ascii_alphabetic())
                .unwrap_or(false);
            if !followed_by_domain && word_end > word_start {
                let word = s[word_start..word_end].to_ascii_lowercase();
                if MENTIONS.contains(&word.as_str()) {
                    return Some((at, word_end));
                }
            }
        }
        from = word_start;
    }
    None
}

#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    Para(Inline),
    Heading(u8, Inline),
    List { ordered: bool, start: u64, items: Vec<Vec<Block>> },
    Quote(Vec<Block>),
    Code { lang: String, text: String },
    Rule,
    Table { head: Vec<Inline>, rows: Vec<Vec<Inline>> },
}

enum Frame {
    Root(Vec<Block>),
    Quote(Vec<Block>),
    List { ordered: bool, start: u64, items: Vec<Vec<Block>> },
    Item(Vec<Block>),
}

enum InlineKind {
    Para,
    Heading(u8),
    Cell,
}

#[derive(Default)]
struct TableBuild {
    head: Vec<Inline>,
    rows: Vec<Vec<Inline>>,
    row: Vec<Inline>,
}

struct Builder {
    stack: Vec<Frame>,
    inline: Option<(InlineKind, Inline)>,
    code: Option<(String, String)>,
    table: Option<TableBuild>,
    bold: u32,
    italic: u32,
    strike: u32,
    link: u32,
}

impl Builder {
    fn style(&self, code: bool) -> Style {
        Style {
            bold: self.bold > 0,
            italic: self.italic > 0,
            strike: self.strike > 0,
            link: self.link > 0,
            code,
            mention: false,
        }
    }

    fn push_block(&mut self, block: Block) {
        match self.stack.last_mut() {
            Some(Frame::Root(v)) | Some(Frame::Quote(v)) | Some(Frame::Item(v)) => v.push(block),
            Some(Frame::List { items, .. }) => match items.last_mut() {
                Some(item) => item.push(block),
                None => items.push(vec![block]),
            },
            None => self.stack.push(Frame::Root(vec![block])),
        }
    }

    /// Text outside any paragraph (tight list items) opens an implicit one.
    fn ensure_inline(&mut self) {
        if self.inline.is_none() {
            self.inline = Some((InlineKind::Para, Inline::default()));
        }
    }

    fn flush_inline(&mut self) {
        let Some((kind, mut inline)) = self.inline.take() else { return };
        inline.trim_end();
        match kind {
            InlineKind::Para => {
                if !inline.is_empty() {
                    self.push_block(Block::Para(inline));
                }
            }
            InlineKind::Heading(level) => self.push_block(Block::Heading(level, inline)),
            InlineKind::Cell => {
                if let Some(t) = self.table.as_mut() {
                    t.row.push(inline);
                }
            }
        }
    }

    fn text(&mut self, text: &str, code: bool) {
        if let Some((_, buf)) = self.code.as_mut() {
            buf.push_str(text);
            return;
        }
        self.ensure_inline();
        let style = self.style(code);
        if let Some((_, inline)) = self.inline.as_mut() {
            inline.push(text, style);
        }
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph => {
                self.flush_inline();
                self.inline = Some((InlineKind::Para, Inline::default()));
            }
            Tag::Heading { level, .. } => {
                self.flush_inline();
                let n = match level {
                    HeadingLevel::H1 => 1,
                    HeadingLevel::H2 => 2,
                    HeadingLevel::H3 => 3,
                    HeadingLevel::H4 => 4,
                    HeadingLevel::H5 => 5,
                    HeadingLevel::H6 => 6,
                };
                self.inline = Some((InlineKind::Heading(n), Inline::default()));
            }
            Tag::BlockQuote(_) => {
                self.flush_inline();
                self.stack.push(Frame::Quote(Vec::new()));
            }
            Tag::List(start) => {
                self.flush_inline();
                self.stack.push(Frame::List { ordered: start.is_some(), start: start.unwrap_or(1), items: Vec::new() });
            }
            Tag::Item => {
                self.flush_inline();
                self.stack.push(Frame::Item(Vec::new()));
            }
            Tag::CodeBlock(kind) => {
                self.flush_inline();
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or("").to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some((lang, String::new()));
            }
            Tag::Table(_) => {
                self.flush_inline();
                self.table = Some(TableBuild::default());
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some(t) = self.table.as_mut() {
                    t.row.clear();
                }
            }
            Tag::TableCell => self.inline = Some((InlineKind::Cell, Inline::default())),
            Tag::Emphasis => self.italic += 1,
            Tag::Strong => self.bold += 1,
            Tag::Strikethrough => self.strike += 1,
            Tag::Link { .. } => self.link += 1,
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph | TagEnd::Heading(_) => self.flush_inline(),
            TagEnd::BlockQuote(_) => {
                self.flush_inline();
                if let Some(Frame::Quote(blocks)) = self.stack.pop() {
                    self.push_block(Block::Quote(blocks));
                }
            }
            TagEnd::List(_) => {
                self.flush_inline();
                if let Some(Frame::List { ordered, start, items }) = self.stack.pop() {
                    self.push_block(Block::List { ordered, start, items });
                }
            }
            TagEnd::Item => {
                self.flush_inline();
                if let Some(Frame::Item(blocks)) = self.stack.pop() {
                    match self.stack.last_mut() {
                        Some(Frame::List { items, .. }) => items.push(blocks),
                        _ => {
                            for b in blocks {
                                self.push_block(b);
                            }
                        }
                    }
                }
            }
            TagEnd::CodeBlock => {
                if let Some((lang, mut text)) = self.code.take() {
                    while text.ends_with('\n') {
                        text.pop();
                    }
                    self.push_block(Block::Code { lang, text });
                }
            }
            TagEnd::TableCell => self.flush_inline(),
            TagEnd::TableHead => {
                if let Some(t) = self.table.as_mut() {
                    t.head = std::mem::take(&mut t.row);
                }
            }
            TagEnd::TableRow => {
                if let Some(t) = self.table.as_mut() {
                    let row = std::mem::take(&mut t.row);
                    t.rows.push(row);
                }
            }
            TagEnd::Table => {
                if let Some(t) = self.table.take() {
                    self.push_block(Block::Table { head: t.head, rows: t.rows });
                }
            }
            TagEnd::Emphasis => self.italic = self.italic.saturating_sub(1),
            TagEnd::Strong => self.bold = self.bold.saturating_sub(1),
            TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
            TagEnd::Link => self.link = self.link.saturating_sub(1),
            _ => {}
        }
    }
}

pub fn parse(md: &str) -> Vec<Block> {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    let mut b = Builder {
        stack: vec![Frame::Root(Vec::new())],
        inline: None,
        code: None,
        table: None,
        bold: 0,
        italic: 0,
        strike: 0,
        link: 0,
    };
    for ev in Parser::new_ext(md, opts) {
        match ev {
            Event::Start(tag) => b.start(tag),
            Event::End(tag) => b.end(tag),
            Event::Text(t) => b.text(&t, false),
            Event::Code(t) | Event::InlineMath(t) | Event::DisplayMath(t) => b.text(&t, true),
            Event::Html(t) | Event::InlineHtml(t) => b.text(&t, false),
            // Chat text: a single newline is a line break (as in GitHub comments).
            Event::SoftBreak | Event::HardBreak => {
                if b.code.is_none() {
                    b.text("\n", false);
                }
            }
            Event::Rule => {
                b.flush_inline();
                b.push_block(Block::Rule);
            }
            Event::TaskListMarker(done) => b.text(if done { "☑ " } else { "☐ " }, false),
            Event::FootnoteReference(t) => b.text(&format!("[{t}]"), false),
        }
    }
    b.flush_inline();
    if let Some((lang, text)) = b.code.take() {
        b.push_block(Block::Code { lang, text: text.trim_end_matches('\n').to_string() });
    }
    if let Some(mut t) = b.table.take() {
        if !t.row.is_empty() {
            if t.head.is_empty() {
                t.head = std::mem::take(&mut t.row);
            } else {
                t.rows.push(std::mem::take(&mut t.row));
            }
        }
        if !t.head.is_empty() || !t.rows.is_empty() {
            b.push_block(Block::Table { head: t.head, rows: t.rows });
        }
    }
    // Close anything a truncated (still streaming) document left open.
    while b.stack.len() > 1 {
        b.flush_inline();
        match b.stack.pop() {
            Some(Frame::Quote(blocks)) => b.push_block(Block::Quote(blocks)),
            Some(Frame::List { ordered, start, items }) => b.push_block(Block::List { ordered, start, items }),
            Some(Frame::Item(blocks)) => match b.stack.last_mut() {
                Some(Frame::List { items, .. }) => items.push(blocks),
                _ => {
                    for blk in blocks {
                        b.push_block(blk);
                    }
                }
            },
            _ => {}
        }
    }
    match b.stack.pop() {
        Some(Frame::Root(blocks)) => blocks,
        _ => Vec::new(),
    }
}

/// Plain text of a document, for one-line previews and copying.
pub fn plain_text(md: &str) -> String {
    fn walk(blocks: &[Block], out: &mut String) {
        for b in blocks {
            match b {
                Block::Para(i) | Block::Heading(_, i) => {
                    out.push_str(&i.text);
                    out.push('\n');
                }
                Block::List { items, .. } => items.iter().for_each(|it| walk(it, out)),
                Block::Quote(inner) => walk(inner, out),
                Block::Code { text, .. } => {
                    out.push_str(text);
                    out.push('\n');
                }
                Block::Rule => {}
                Block::Table { head, rows } => {
                    for cell in head.iter().chain(rows.iter().flatten()) {
                        out.push_str(&cell.text);
                        out.push(' ');
                    }
                    out.push('\n');
                }
            }
        }
    }
    let mut out = String::new();
    walk(&parse(md), &mut out);
    out.trim().to_string()
}

// --- rendering ---

fn highlight(style: Style) -> HighlightStyle {
    let mut h = HighlightStyle::default();
    if style.bold {
        h.font_weight = Some(FontWeight::SEMIBOLD);
    }
    if style.italic {
        h.font_style = Some(FontStyle::Italic);
    }
    if style.code {
        h.background_color = Some(Hsla::from(c(theme::p().CODE_BG)));
        h.color = Some(Hsla::from(c(theme::p().TEXT_2)));
    }
    if style.strike {
        h.strikethrough = Some(StrikethroughStyle { thickness: px(1.), color: None });
    }
    if style.link {
        h.color = Some(Hsla::from(c(theme::p().BLUE_INK)));
        h.underline = Some(UnderlineStyle { thickness: px(1.), color: None, wavy: false });
    }
    if style.mention {
        h.color = Some(Hsla::from(c(theme::p().BLUE_INK)));
        h.font_weight = Some(FontWeight::MEDIUM);
    }
    h
}

pub fn render_inline(inline: &Inline) -> StyledText {
    let text: SharedString = inline.text.clone().into();
    let highlights: Vec<(Range<usize>, HighlightStyle)> = inline.spans.iter().map(|(r, s)| (r.clone(), highlight(*s))).collect();
    let mono: Vec<(Range<usize>, SharedString)> = inline
        .spans
        .iter()
        .filter(|(_, s)| s.code)
        .map(|(r, _)| (r.clone(), SharedString::from(theme::p().FONT_MONO)))
        .collect();
    let mut st = StyledText::new(text);
    if !highlights.is_empty() {
        st = st.with_highlights(highlights);
    }
    if !mono.is_empty() {
        st = st.with_font_family_overrides(mono);
    }
    st
}

/// Draw a parsed document. `key` scopes element ids (copy buttons) inside the caller's id.
pub fn render(blocks: &[Block], l: Lang) -> AnyElement {
    let mut counter = 0usize;
    render_blocks(blocks, l, &mut counter, 0).into_any_element()
}

fn render_blocks(blocks: &[Block], l: Lang, counter: &mut usize, depth: usize) -> gpui::Div {
    let mut col = div().flex().flex_col().gap(px(8.)).min_w(px(0.));
    for b in blocks {
        col = col.child(render_block(b, l, counter, depth));
    }
    col
}

fn render_block(block: &Block, l: Lang, counter: &mut usize, depth: usize) -> AnyElement {
    match block {
        Block::Para(inline) => div().min_w(px(0.)).child(render_inline(inline)).into_any_element(),
        Block::Heading(level, inline) => {
            let (size, lh) = match level {
                1 => (18., 26.),
                2 => (16., 24.),
                _ => (14.5, 22.),
            };
            div()
                .pt(px(if *level <= 2 { 4. } else { 2. }))
                .font_family(theme::p().FONT_DISPLAY)
                .text_size(px(size))
                .line_height(px(lh))
                .font_weight(FontWeight::SEMIBOLD)
                .child(render_inline(inline))
                .into_any_element()
        }
        Block::List { ordered, start, items } => {
            let mut list = div().flex().flex_col().gap(px(4.));
            for (ix, item) in items.iter().enumerate() {
                let marker: SharedString = if *ordered {
                    format!("{}.", start + ix as u64).into()
                } else if depth % 2 == 0 {
                    "•".into()
                } else {
                    "◦".into()
                };
                list = list.child(
                    div()
                        .flex()
                        .items_start()
                        .child(div().w(px(22.)).flex_none().text_color(c(theme::p().MUTED)).child(marker))
                        .child(render_blocks(item, l, counter, depth + 1).flex_1().gap(px(4.))),
                );
            }
            list.into_any_element()
        }
        Block::Quote(inner) => div()
            .pl(px(12.))
            .border_l_2()
            .border_color(c(theme::p().BORDER_CONTROL))
            .text_color(c(theme::p().MUTED))
            .child(render_blocks(inner, l, counter, depth))
            .into_any_element(),
        Block::Code { lang, text } => {
            *counter += 1;
            let copy_text = text.clone();
            div()
                .flex()
                .flex_col()
                .rounded(px(theme::p().R_CARD))
                .border_1()
                .border_color(c(theme::p().BORDER))
                .bg(c(theme::p().SUBTLE))
                .overflow_hidden()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .h(px(28.))
                        .pl(px(12.))
                        .pr(px(4.))
                        .border_b_1()
                        .border_color(c(theme::p().BORDER_SOFT))
                        .text_size(px(theme::p().TEXT_XS))
                        .text_color(c(theme::p().FAINT))
                        .child(div().flex_1().child(if lang.is_empty() { SharedString::from("") } else { SharedString::from(lang.clone()) }))
                        .child(
                            div()
                                .id(("md-copy", *counter))
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .h(px(22.))
                                .px(px(6.))
                                .rounded(px(4.))
                                .cursor_pointer()
                                .hover(|s| s.bg(c(theme::p().HOVER)).text_color(c(theme::p().TEXT)))
                                .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone())))
                                .child(icon("copy", 12., theme::p().ICON))
                                .child(l.t("复制", "Copy")),
                        ),
                )
                .child(
                    div()
                        .id(("md-code", *counter))
                        .overflow_x_scroll()
                        .px(px(14.))
                        .py(px(10.))
                        .font_family(theme::p().FONT_MONO)
                        .text_size(px(12.5))
                        .line_height(px(20.))
                        .text_color(c(theme::p().TEXT))
                        .whitespace_nowrap()
                        .child(SharedString::from(text.clone())),
                )
                .into_any_element()
        }
        Block::Rule => div().h(px(1.)).my(px(4.)).bg(c(theme::p().BORDER)).into_any_element(),
        Block::Table { head, rows } => {
            let cell = |inline: &Inline, head: bool| {
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .px(px(10.))
                    .py(px(6.))
                    .when(head, |d| d.font_weight(FontWeight::SEMIBOLD))
                    .child(render_inline(inline))
            };
            let mut table = div()
                .flex()
                .flex_col()
                .rounded(px(theme::p().R_CARD))
                .border_1()
                .border_color(c(theme::p().BORDER))
                .overflow_hidden()
                .text_size(px(13.));
            if !head.is_empty() {
                let mut row = div().flex().bg(c(theme::p().SUBTLE));
                for h in head {
                    row = row.child(cell(h, true));
                }
                table = table.child(row);
            }
            for r in rows {
                let mut row = div().flex().border_t_1().border_color(c(theme::p().BORDER_SOFT));
                for x in r {
                    row = row.child(cell(x, false));
                }
                table = table.child(row);
            }
            table.into_any_element()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn para_text(b: &Block) -> &str {
        match b {
            Block::Para(i) => &i.text,
            other => panic!("expected paragraph, got {other:?}"),
        }
    }

    #[test]
    fn tight_list_items_become_paragraphs() {
        let blocks = parse("我复查了一遍：\n\n1. 第一点 `cols`\n2. 第二点\n");
        assert_eq!(blocks.len(), 2);
        assert_eq!(para_text(&blocks[0]), "我复查了一遍：");
        match &blocks[1] {
            Block::List { ordered, start, items } => {
                assert!(*ordered);
                assert_eq!(*start, 1);
                assert_eq!(items.len(), 2);
                let Block::Para(first) = &items[0][0] else { panic!() };
                assert_eq!(first.text, "第一点 cols");
                assert!(first.spans.iter().any(|(r, s)| s.code && &first.text[r.clone()] == "cols"));
            }
            other => panic!("expected list, got {other:?}"),
        }
    }

    #[test]
    fn fenced_code_keeps_language_and_text() {
        let blocks = parse("看这个：\n\n```rust\nfn main() {}\n```\n");
        assert_eq!(blocks[1], Block::Code { lang: "rust".into(), text: "fn main() {}".into() });
    }

    #[test]
    fn unterminated_code_block_while_streaming() {
        let blocks = parse("```py\nprint(1)\n");
        assert_eq!(blocks, vec![Block::Code { lang: "py".into(), text: "print(1)".into() }]);
    }

    #[test]
    fn mentions_are_tinted_outside_code_only() {
        let blocks = parse("@Codex 看看 `@claude` 和 a@agy.com，再问 @agy");
        let Block::Para(i) = &blocks[0] else { panic!() };
        let mentions: Vec<&str> = i.spans.iter().filter(|(_, s)| s.mention).map(|(r, _)| &i.text[r.clone()]).collect();
        assert_eq!(mentions, vec!["@Codex", "@agy"]);
    }

    #[test]
    fn soft_breaks_are_line_breaks_and_styles_nest() {
        let blocks = parse("第一行\n**粗 *斜* 体**");
        let Block::Para(i) = &blocks[0] else { panic!() };
        assert_eq!(i.text, "第一行\n粗 斜 体");
        let italic_bold = i.spans.iter().find(|(r, _)| &i.text[r.clone()] == "斜").map(|(_, s)| *s).unwrap();
        assert!(italic_bold.bold && italic_bold.italic);
    }

    #[test]
    fn tables_and_quotes() {
        let blocks = parse("> 引用\n\n| a | b |\n|---|---|\n| 1 | 2 |\n");
        assert!(matches!(&blocks[0], Block::Quote(inner) if para_text(&inner[0]) == "引用"));
        match &blocks[1] {
            Block::Table { head, rows } => {
                assert_eq!(head.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
                assert_eq!(rows[0].iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), vec!["1", "2"]);
            }
            other => panic!("expected table, got {other:?}"),
        }
    }

    #[test]
    fn plain_text_flattens() {
        assert_eq!(plain_text("**你好**\n\n- a\n- b"), "你好\na\nb");
    }

    #[test]
    fn streaming_unterminated_table_renders_live() {
        let blocks = parse("| 文件 | 改动 |\n|---|---|\n| engine.rs | +12");
        match &blocks[0] {
            Block::Table { head, rows } => {
                assert_eq!(head.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), vec!["文件", "改动"]);
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0][0].text, "engine.rs");
            }
            other => panic!("expected live table, got {other:?}"),
        }
    }

    #[test]
    fn mentions_ignore_bare_domains_and_match_fullwidth_and_claude_code() {
        let blocks = parse("访问 @claude.ai 没事，叫 ＠Claude 和 @claude-code 干活");
        let Block::Para(i) = &blocks[0] else { panic!() };
        let mentions: Vec<&str> = i.spans.iter().filter(|(_, s)| s.mention).map(|(r, _)| &i.text[r.clone()]).collect();
        assert_eq!(mentions, vec!["＠Claude", "@claude-code"]);
    }
}
