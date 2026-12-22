//! Message markdown (`reflux_markdown` AST) to Rune elements, styled after
//! `theme/styles/Markup.module.css`.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use reflux_markdown::{EmojiKind, MentionKind, Node, Options, presets};
use reflux_model::Snowflake;
use reflux_store::Store;
use rune::text::Span;
use rune::{Color, El, InlineAlign, InlineBox, Pixels, col, el, rich, row, text};

use crate::i18n::t;
use crate::media::Load;
use crate::theme::{Palette, dim, font};
use crate::ui::mix;

/// What copying each selectable message text takes, by the text's key: its message and, for
/// each emoji placeholder, the bytes it covers and what the emoji copies as.
pub type CopyMap = HashMap<String, (Snowflake, Vec<(Range<usize>, String)>)>;

#[derive(Clone)]
pub struct Md<'a> {
    pub store: &'a Store,
    pub media: &'a crate::media::Media,
    pub guild: Option<Snowflake>,
    pub p: &'a Palette,
    /// Prefix of the keys of the texts and emoji drawn, unique per markdown body on screen.
    pub key: String,
    /// A message body: its texts are selectable and note what they copy as here.
    pub copy: Option<(Snowflake, &'a RefCell<CopyMap>)>,
    texts: Cell<u32>,
    /// Makes a text's links pressable (adds its `on_link`); links are reported by URL.
    pub on_link: Option<std::rc::Rc<dyn Fn(El) -> El>>,
    /// Makes an emoji image pressable: (image, emoji, the image's key).
    pub on_emoji: Option<EmojiHook>,
}

/// See [`Md::on_emoji`].
pub type EmojiHook = std::rc::Rc<dyn Fn(El, &EmojiKind, String) -> El>;

impl<'a> Md<'a> {
    pub fn new(store: &'a Store, media: &'a crate::media::Media, guild: Option<Snowflake>, p: &'a Palette, key: impl Into<String>) -> Self {
        Md { store, media, guild, p, key: key.into(), copy: None, texts: Cell::new(0), on_link: None, on_emoji: None }
    }

    /// The same markdown context for another body.
    pub fn body(&self, key: impl Into<String>, copy: Option<(Snowflake, &'a RefCell<CopyMap>)>) -> Self {
        Md { key: key.into(), copy, texts: Cell::new(0), ..self.clone() }
    }

    /// A key for the next text, and the text made selectable when this is a message body.
    fn text(&self, t: El, subs: Vec<(Range<usize>, String)>) -> (El, String) {
        let n = self.texts.get();
        self.texts.set(n + 1);
        let key = format!("{}-t{n}", self.key);
        let mut t = t.key(key.clone());
        if let Some((msg, map)) = self.copy {
            // `.message` / `.messageContent` set `user-select: text`, so message text selects
            // whatever `enableTextSelection` says; that setting only covers the app chrome.
            // shortcut: Reflux's chrome text isn't selectable, so the setting changes nothing yet.
            t = t.selectable(true).selection_color(self.p.text_selection);
            map.borrow_mut().insert(key.clone(), (msg, subs));
        }
        (t, key)
    }
}

/// Zero-width placeholder byte range for an inline emoji in the text: the image itself sits in
/// flow via `El::inline(InlineBox)` and selection copying maps this range back to the emoji text.
const PLACEHOLDER: &str = "\u{200b}";

/// `InlineBox` for a `side × side` emoji in `size` text: `vertical-align: -0.4em` inline, top-aligned when jumbo.
fn emoji_slot(size: f32, side: f32, jumbo: bool) -> InlineBox {
    if jumbo {
        InlineBox::new(side, side).align(InlineAlign::TextTop)
    } else {
        InlineBox::new(side, side).align(InlineAlign::Baseline).baseline((side - 0.4 * size).max(0.0))
    }
}

/// Copy text for the selected parts of message texts (`MessageSelectionCopyUtils`): each
/// emoji placeholder any of whose bytes are selected becomes the emoji's text, texts of one
/// message join with a newline, and a message starting a group is set off by a blank line.
/// `texts` are (key, selected range, selected text) in order.
pub fn copy_selection<'s>(texts: impl IntoIterator<Item = (Option<&'s str>, Range<usize>, &'s str)>, map: &CopyMap, heads: &HashSet<Snowflake>) -> String {
    let mut out = String::new();
    let mut last: Option<Option<Snowflake>> = None;
    for (key, r, sel) in texts {
        let found = key.and_then(|k| map.get(k));
        let msg = found.map(|f| f.0);
        let piece = |a: usize, b: usize| sel.get(a.max(r.start) - r.start..b.min(r.end).max(r.start) - r.start).unwrap_or("");
        let mut body = String::new();
        let mut at = r.start;
        for (ph, copy) in found.map_or(&[][..], |f| &f.1[..]) {
            if ph.end <= r.start || ph.start >= r.end {
                continue;
            }
            body += piece(at, ph.start);
            body += copy;
            at = ph.end;
        }
        body += piece(at, r.end);
        if last.is_some() {
            out += if last == Some(msg) || !msg.is_some_and(|m| heads.contains(&m)) { "\n" } else { "\n\n" };
        }
        out += &body;
        last = Some(msg);
    }
    // `sanitiseCopiedText`.
    let out = out.replace('\u{a0}', " ");
    let lines: Vec<&str> = out.split('\n').map(|l| l.trim_end_matches([' ', '\t'])).collect();
    lines.join("\n").trim_end().to_owned()
}

/// Inline style carried down the tree.
#[derive(Clone, Copy, Default)]
struct Style {
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    spoiler: bool,
    color: Option<Color>,
}

/// An inline emoji in a [`Run`]: its zero-width placeholder range, image (none while hidden in a
/// spoiler or loading), and what it copies as.
struct InlineEmoji {
    range: Range<usize>,
    px: Option<Pixels>,
    spoiler: bool,
    copy: String,
    kind: EmojiKind,
}

/// One paragraph being built: text plus non-overlapping spans.
#[derive(Default)]
struct Run {
    prefix: Option<(El, f32)>,
    text: String,
    spans: Vec<Span>,
    strikes: Vec<(usize, usize)>,
    emoji: Vec<InlineEmoji>,
    /// `.emoji.jumboable`: every emoji is this wide and tall (`--emoji-size-jumbo-emoji`), not 1.5em.
    jumbo: Option<f32>,
    /// Link byte ranges and their URLs.
    links: Vec<(Range<usize>, String)>,
    /// The "(edited)" label's bytes (`user-select: none`: copies as nothing).
    edited: Option<Range<usize>>,
}

impl Run {
    fn push(&mut self, s: &str, st: Style, md: &Md) {
        let start = self.text.len();
        self.text.push_str(s);
        let end = self.text.len();
        let mut span = Span::new(start, end);
        if st.bold {
            span = span.bold();
        }
        if st.italic {
            span = span.italic();
        }
        if let Some(c) = st.color {
            span = span.color(c);
        }
        if st.underline {
            span = span.underline(st.color.unwrap_or(md.p.text_chat));
        }
        if st.spoiler {
            // Hidden spoiler: `--markup-spoiler-hidden-bg` over invisible text.
            span = span.color(Color::TRANSPARENT).bg(mix(md.p.text_chat, Color::TRANSPARENT, 16.0), 2.0);
        }
        if st.strike {
            self.strikes.push((start, end));
        }
        self.spans.push(span);
    }

    fn push_span(&mut self, s: &str, span: impl Fn(Span) -> Span) {
        let start = self.text.len();
        self.text.push_str(s);
        self.spans.push(span(Span::new(start, self.text.len())));
    }

    /// An in-flow emoji slot (`El::inline`) with a zero-width byte range for selection copying.
    fn push_emoji(&mut self, px: Option<Pixels>, kind: &EmojiKind, st: Style) {
        let copy = emoji_text(kind);
        let start = self.text.len();
        self.text.push_str(PLACEHOLDER);
        self.emoji.push(InlineEmoji { range: start..self.text.len(), px: px.filter(|_| !st.spoiler), spoiler: st.spoiler, copy, kind: kind.clone() });
    }

    fn el(mut self, size: f32, lh: f32, weight: f32, color: Color, md: &Md) -> Option<El> {
        if self.text.is_empty() {
            return None;
        }
        let mut t = rich(self.text, self.spans).font(font(size, weight).lh(lh)).color(color).w_full();
        // `--markup-strikethrough-color`: dimmed to 55% unless turned off.
        let strike = crate::look::with(|l| l.dim_strikethrough).then(|| mix(color, Color::TRANSPARENT, 55.0));
        for (a, b) in self.strikes {
            t = t.strike(a, b, strike);
        }
        if let Some(f) = md.on_link.as_ref().filter(|_| !self.links.is_empty()) {
            let p_link = md.p.text_link;
            for (r, url) in std::mem::take(&mut self.links) {
                t = t.link(rune::Link::new(r, url).hover(rune::LinkPaint::new().underline(p_link)));
            }
            t = f(t);
        }
        let prefix = self.prefix.map(|(child, width)| {
            let slot = InlineBox::new(width, dim::MESSAGE_LINE_HEIGHT).align(InlineAlign::TextCenter);
            (child, slot)
        });
        let subs = prefix.as_ref().map(|_| (0..PLACEHOLDER.len(), String::new())).into_iter().chain(self.emoji.iter().map(|e| (e.range.clone(), e.copy.clone()))).chain(self.edited.clone().map(|r| (r, String::new()))).collect();
        let (mut t, key) = md.text(t, subs);
        if let Some((child, slot)) = prefix {
            t = t.text_indent(-dim::MESSAGE_COMPACT_TEXT_INDENT_FROM_USERNAME).inline(0, slot, child);
        }
        let side = self.jumbo.unwrap_or(1.5 * size);
        let slot = emoji_slot(size, side, self.jumbo.is_some());
        for (i, e) in self.emoji.into_iter().enumerate() {
            let child = if e.spoiler {
                el().radius(2.0).fill(mix(md.p.text_chat, Color::TRANSPARENT, 16.0))
            } else if let Some(px) = e.px {
                let k = format!("{key}-e{i}-img");
                let img = el().pixels_fit(&px, rune::SurfaceFit::Fit).key(k.clone());
                match &md.on_emoji {
                    Some(f) => f(img, &e.kind, k),
                    None => img,
                }
            } else {
                el()
            };
            t = t.inline(e.range.start, slot, child);
        }
        Some(t)
    }
}

fn is_block(n: &Node) -> bool {
    matches!(
        n,
        Node::Heading { .. }
            | Node::List { .. }
            | Node::CodeBlock { .. }
            | Node::Blockquote { .. }
            | Node::Subtext { .. }
            | Node::Table { .. }
            | Node::Alert { .. }
            | Node::Spoiler { is_block: Some(true), .. }
    )
}

/// The message body: blocks stacked, inline runs as rich text (16/22, `text-chat`).
pub fn render(content: &str, md: &Md) -> El {
    render_edited(content, md, None)
}

/// [`render`] with `edited` ("(edited)") inline after the last paragraph, or on a line of its
/// own after a trailing block or jumbo emoji.
pub fn render_edited(content: &str, md: &Md, edited: Option<&str>) -> El {
    let nodes = reflux_markdown::parse(content, &Options { flags: presets::STANDARD, emoji: super::emoji::context(content) });
    paragraphs(&nodes, md, edited, Run::default())
}

pub(super) fn compact(content: &str, md: &Md, prefix: El, width: f32, edited: Option<&str>) -> El {
    let nodes = reflux_markdown::parse(content, &Options { flags: presets::STANDARD, emoji: super::emoji::context(content) });
    let run = Run { prefix: Some((prefix, width)), text: PLACEHOLDER.into(), ..Run::default() };
    col().w_full().pl(dim::MESSAGE_COMPACT_TEXT_INDENT_FROM_USERNAME).child(paragraphs(&nodes, md, edited, run))
}

fn paragraphs(nodes: &[Node], md: &Md, edited: Option<&str>, mut run: Run) -> El {
    if is_jumbo(nodes) {
        let (size, lh) = body_size();
        run.jumbo = Some(3.0 * size);
        for node in nodes { inline(node, Style::default(), &mut run, md); }
        let j = run.el(size, lh, 400.0, md.p.text_chat, md);
        return match edited {
            Some(label) => col().w_full().children(j).children(edited_run(Run::default(), label, md)),
            None => j.unwrap_or_else(col),
        };
    }
    blocks_with_run(nodes, md, md.p.text_chat, edited, run)
}

/// `.editedLabel`: a space, then the label at `--message-edited-label-font-size` in
/// `--text-chat-muted`, after `run`'s text.
fn edited_run(mut run: Run, label: &str, md: &Md) -> Option<El> {
    let (size, lh) = body_size();
    let start = run.text.len();
    run.text.push(' ');
    run.text.push_str(label);
    run.spans.push(Span::new(start, run.text.len()).size(dim::MESSAGE_EDITED_LABEL_FONT_SIZE).color(md.p.text_chat_muted));
    run.edited = Some(start..run.text.len());
    run.el(size, lh, 400.0, md.p.text_chat, md)
}

/// An emoji's image: custom ones from the media proxy, unicode ones from the bundled
/// spritesheets (skin tones from their tone's sheet), else their twemoji SVG from the static
/// host, as Fluxer draws them. `Failed` when there is none.
fn emoji_image(kind: &EmojiKind, md: &Md) -> Load {
    match kind {
        // `AnimateEmoji`: animated emoji move unless the user turned it off.
        EmojiKind::Custom { id, animated, .. } if *animated && md.store.settings.animate_emoji && !crate::look::reduced_motion() => {
            md.media.asset(|b, _| crate::media::emoji_url_animated(b, id))
        }
        EmojiKind::Custom { id, .. } => md.media.asset(|b, _| crate::media::emoji_url(b, id)),
        EmojiKind::Standard { raw, .. } => match super::emoji::sprite_index(raw) {
            Some(i) => md.media.sprite(i),
            None => match super::emoji::skin_sprite(raw) {
                Some((i, tone)) => md.media.skin_sprite(i, tone),
                None => md.media.twemoji(&super::emoji::codepoints(raw)),
            },
        },
    }
}

/// What an emoji copies as, and draws as without an image.
fn emoji_text(kind: &EmojiKind) -> String {
    match kind {
        EmojiKind::Standard { raw, .. } => raw.clone(),
        EmojiKind::Custom { name, .. } => format!(":{name}:"),
    }
}

/// `shouldRenderAsJumboEmojis` (only emoji, at most 30): the paragraph with 48px
/// (`--emoji-size-jumbo-emoji`, 3em of the body text) emoji, selectable and copied like inline ones.
fn is_jumbo(nodes: &[Node]) -> bool {
    let mut count = 0;
    for n in nodes {
        match n {
            Node::Emoji { .. } => count += 1,
            Node::Text { content } if content.trim().is_empty() => {}
            _ => return false,
        }
    }
    (1..=30).contains(&count)
}

/// A one-line inline rendering (reply previews): block syntax flattened, emoji at 1.25em inline.
pub fn inline_text(content: &str, md: &Md, style: rune::tok::TextStyle, color: Color) -> El {
    let nodes = reflux_markdown::parse(content, &Options { flags: presets::RESTRICTED_INLINE_REPLY, emoji: super::emoji::context(content) });
    let mut run = Run::default();
    for n in &nodes {
        inline(n, Style::default(), &mut run, md);
    }
    let t = run.text.replace('\n', " ");
    let side = 1.25 * style.size;
    let slot = emoji_slot(style.size, side, false);
    let mut e = rich(t, run.spans).font(style).color(color).truncate();
    for em in run.emoji {
        let child = if em.spoiler {
            el().radius(2.0).fill(mix(md.p.text_chat, Color::TRANSPARENT, 16.0))
        } else if let Some(px) = em.px {
            el().pixels_fit(&px, rune::SurfaceFit::Fit)
        } else {
            el()
        };
        e = e.inline(em.range.start, slot, child);
    }
    e
}

/// The body text size and line height: 16/22 scaled by the chat font size setting.
fn body_size() -> (f32, f32) {
    let k = crate::look::with(|l| l.text_scale());
    (16.0 * k, (22.0 * k).round())
}

fn blocks(nodes: &[Node], md: &Md, color: Color, edited: Option<&str>) -> El {
    blocks_with_run(nodes, md, color, edited, Run::default())
}

fn blocks_with_run(nodes: &[Node], md: &Md, color: Color, edited: Option<&str>, mut run: Run) -> El {
    let (size, lh) = body_size();
    let mut out = col().w_full();
    let n = nodes.len();
    for (i, node) in nodes.iter().enumerate() {
        if !is_block(node) {
            inline(node, Style::default(), &mut run, md);
            continue;
        }
        if let Some(e) = std::mem::take(&mut run).el(size, lh, 400.0, color, md) {
            out = out.child(e);
        }
        out = out.child(block(node, md, color, i == 0, i + 1 == n));
    }
    let last = match edited {
        Some(label) => edited_run(run, label, md),
        None => run.el(size, lh, 400.0, color, md),
    };
    out.children(last)
}

fn block(node: &Node, md: &Md, color: Color, first: bool, last: bool) -> El {
    let p = md.p;
    match node {
        Node::Heading { level, children } => {
            let mut run = Run::default();
            children.iter().for_each(|c| inline(c, Style::default(), &mut run, md));
            // h1 1.375em, h2 1.25em, h3 1.125em; line-height 1.2; margin 20 0 12 (4 on top when first).
            let k = crate::look::with(|l| l.text_scale());
            let size = k * match level {
                1 => 22.0,
                2 => 20.0,
                3 => 18.0,
                _ => 16.0,
            };
            let e = run.el(size, (size * 1.2).round(), 600.0, p.text_primary, md).unwrap_or_else(el);
            e.mt(if first { 4.0 } else { 20.0 }).mb(if last { 0.0 } else { 12.0 })
        }
        Node::Subtext { children } => {
            let mut run = Run::default();
            children.iter().for_each(|c| inline(c, Style::default(), &mut run, md));
            run.el(13.0, 18.0, 400.0, p.text_tertiary, md).unwrap_or_else(el)
        }
        Node::CodeBlock { content, language } => {
            // `.codeContainer`: radius 6, 1px border, padding 14; `pre` 12px mono, line-height 1.33.
            let body = content.strip_suffix('\n').unwrap_or(content);
            let spans = super::highlight::spans(language.as_deref().unwrap_or_default(), body, crate::ui::is_light(p));
            col()
                .w_full()
                .padding(15.0)
                .radius(6.0)
                .fill(p.bg_code_block)
                .border(1.0, crate::ui::over(p.code_block_border, p.bg_code_block))
                .mb(if last { 0.0 } else { 12.0 })
                .child(md.text(rich(body.to_string(), spans).font(font(12.0, 400.0).mono().lh(16.0)).color(p.text_primary).wrap(), Vec::new()).0)
        }
        Node::Blockquote { children, .. } => row()
            .w_full()
            .my(4.0)
            .child(el().w(4.0).self_stretch().radius(4.0).fill(p.interactive_muted).mr(12.0))
            .child(col().grow(1.0).min_w(0.0).py(4.0).child(blocks(children, md, p.text_chat_muted, None))),
        Node::Alert { children, alert_type } => {
            // `AlertRenderer`: a 4px bar in the alert's colour, its icon and title, then the body.
            use reflux_markdown::AlertType as A;
            let (c, glyph, title) = match alert_type {
                A::Note => (p.alert_note_color, &crate::icons::INFO_FILL, t("Note")),
                A::Tip => (p.alert_tip_color, &crate::icons::LIGHTBULB_FILAMENT_FILL, t("Tip")),
                A::Important => (p.alert_important_color, &crate::icons::WARNING_FILL, t("Important")),
                A::Warning => (p.alert_warning_color, &crate::icons::WARNING_OCTAGON_FILL, t("Warning")),
                A::Caution => (p.alert_caution_color, &crate::icons::WARNING_CIRCLE_FILL, t("Caution")),
            };
            let (size, _) = body_size();
            let title = row().gap(4.0).center_y().mb(4.0).child(rune::icon(glyph, size * 0.9375).color(c)).child(text(title).font(font(size * 0.9375, 600.0)).color(c));
            row()
                .w_full()
                .mt(4.0)
                .mb(if last { 0.0 } else { 4.0 })
                .child(el().w(4.0).self_stretch().radius(4.0).fill(c).mr(12.0))
                .child(col().grow(1.0).min_w(0.0).py(6.0).pr(12.0).child(title).child(col().w_full().mt(4.0).child(blocks(children, md, color, None))))
        }
        Node::List { ordered, items } => {
            // margin 4 0 0 20; items 4 apart; the marker hangs in the left margin.
            let mut list = col().w_full().mt(4.0).pl(20.0).gap(4.0);
            for (i, item) in items.iter().enumerate() {
                let marker = if *ordered { format!("{}.", item.ordinal.unwrap_or(i + 1)) } else { "•".into() };
                list = list.child(
                    row()
                        .w_full()
                        .items_start()
                        .child(
                            row()
                                .w(20.0)
                                .ml(-20.0)
                                .justify_end()
                                .pr(6.0)
                                .child(text(marker).font(font(body_size().0, 400.0).lh(body_size().1)).color(color)),
                        )
                        .child(col().grow(1.0).min_w(0.0).child(blocks(&item.children, md, color, None))),
                );
            }
            list
        }
        Node::Spoiler { children, .. } => {
            col().w_full().padding(4.0).radius(6.0).fill(mix(color, Color::TRANSPARENT, 16.0)).child(blocks(children, md, Color::TRANSPARENT, None))
        }
        Node::Table { header, rows, alignments } => {
            // `TableRenderer`: 14px cells padded 8×12, at least 80 wide, a 600-weight header on
            // `bg-table-header`, rows striped odd/even, inside a rounded border; too wide, it
            // scrolls sideways. Columns are stacks of cells, so every cell is one line tall (the
            // table is `max-content`, so cells don't wrap anyway).
            let cells = |r: &Node| match r {
                Node::TableRow { cells } => cells.clone(),
                _ => Vec::new(),
            };
            let all: Vec<Vec<Node>> = std::iter::once(cells(header)).chain(rows.iter().map(cells)).collect();
            let n = all.iter().map(Vec::len).max().unwrap_or(0);
            let mut grid = row().radius(8.0).clip_rounded(8.0).border(1.0, p.border_color);
            for ci in 0..n {
                let mut column = col().min_w(80.0);
                for (ri, r) in all.iter().enumerate() {
                    let (bg, weight, fg) = match ri {
                        0 => (p.bg_table_header, 600.0, p.text_primary),
                        i if i % 2 == 1 => (p.bg_table_row_odd, 400.0, color),
                        _ => (p.bg_table_row_even, 400.0, color),
                    };
                    let mut run = Run::default();
                    if let Some(c) = r.get(ci) {
                        inline(c, Style::default(), &mut run, md);
                    }
                    let align = match alignments.get(ci) {
                        Some(reflux_markdown::TableAlignment::Center) => rune::Align::Center,
                        Some(reflux_markdown::TableAlignment::Right) => rune::Align::End,
                        _ => rune::Align::Start,
                    };
                    let cell = row().w_full().h(34.6).px(12.0).center_y().fill(bg);
                    column = column.child(cell.children(run.el(14.0, 19.6, weight, fg, md).map(|t| t.align(align))));
                    if ri + 1 < all.len() {
                        column = column.child(el().w_full().h(1.0).fill(p.border_color));
                    }
                }
                grid = grid.child(column);
            }
            row().w_full().mb(if last { 0.0 } else { 12.0 }).scroll_x().child(row().child(grid))
        }
        other => {
            let mut run = Run::default();
            inline(other, Style::default(), &mut run, md);
            run.el(16.0, 22.0, 400.0, color, md).unwrap_or_else(el)
        }
    }
}

fn inline(node: &Node, st: Style, run: &mut Run, md: &Md) {
    let p = md.p;
    let kids = |children: &[Node], st: Style, run: &mut Run| children.iter().for_each(|c| inline(c, st, run, md));
    match node {
        Node::Text { content } => run.push(content, st, md),
        Node::Strong { children } => kids(children, Style { bold: true, ..st }, run),
        Node::Emphasis { children } => kids(children, Style { italic: true, ..st }, run),
        Node::Underline { children } => kids(children, Style { underline: true, ..st }, run),
        Node::Strikethrough { children } => kids(children, Style { strike: true, ..st }, run),
        Node::Spoiler { children, .. } => kids(children, Style { spoiler: true, ..st }, run),
        Node::Sequence { children } | Node::TableCell { children } => kids(children, st, run),
        Node::Heading { children, .. } | Node::Subtext { children } | Node::Blockquote { children, .. } | Node::Alert { children, .. } => {
            kids(children, st, run)
        }
        Node::InlineCode { content } => {
            // `code.inline`: mono at 85%, `text-code` on `bg-code`.
            run.push_span(content, |s| s.mono().size(13.6 * crate::look::with(|l| l.text_scale())).color(p.text_code).bg(p.bg_code, 2.0))
        }
        Node::CodeBlock { content, .. } => run.push_span(content, |s| s.mono().size(13.6 * crate::look::with(|l| l.text_scale())).color(p.text_code).bg(p.bg_code, 2.0)),
        Node::Link { text: label, url, .. } => {
            // `--link-decoration`: "Always underline links".
            let st = Style { color: Some(p.text_link), underline: st.underline || crate::look::with(|l| l.underline_links), ..st };
            let start = run.text.len();
            match label {
                Some(t) => inline(t, st, run, md),
                None => run.push(url, st, md),
            }
            run.links.push((start..run.text.len(), url.clone()));
        }
        Node::Mention { kind } => {
            let label = match kind {
                MentionKind::User { id } => {
                    let uid = id.parse().map(Snowflake).unwrap_or_default();
                    let name = md.store.display_name(md.guild, uid);
                    format!("@{}", if name.is_empty() { "unknown-user".into() } else { name })
                }
                MentionKind::Channel { id } => {
                    let name = id.parse().ok().and_then(|c| md.store.channels.get(&Snowflake(c))).and_then(|c| c.name.clone());
                    format!("#{}", name.unwrap_or_else(|| "unknown-channel".into()))
                }
                MentionKind::Role { id } => {
                    let rid: Snowflake = id.parse().map(Snowflake).unwrap_or_default();
                    let name = md
                        .guild
                        .and_then(|g| md.store.guilds.get(&g))
                        .and_then(|g| g.roles.iter().find(|r| r.id == rid))
                        .map(|r| r.name.clone());
                    format!("@{}", name.unwrap_or_else(|| "unknown-role".into()))
                }
                MentionKind::Command { name, .. } => format!("/{name}"),
                MentionKind::GuildNavigation { .. } => "#Browse Channels".into(),
                MentionKind::Everyone => "@everyone".into(),
                MentionKind::Here => "@here".into(),
            };
            let (fg, bg) = match kind {
                MentionKind::Everyone => (p.markup_everyone_text, p.markup_everyone_fill),
                MentionKind::Here => (p.markup_here_text, p.markup_here_fill),
                _ => (p.markup_mention_text, p.markup_mention_fill),
            };
            run.push_span(&label, |s| s.weight(500.0).color(fg).bg(bg, 2.0));
        }
        // Copied as `renderEmojiToPlaintext` writes them; drawn as text when there's no image.
        Node::Emoji { kind } => match emoji_image(kind, md) {
            Load::Failed => {
                run.push(&emoji_text(kind), st, md);
                // `.emoji.jumboable:not(img)`: font-size `--emoji-size-jumbo-emoji`.
                if let (Some(side), Some(sp)) = (run.jumbo, run.spans.last_mut()) {
                    sp.size = Some(side);
                }
            }
            Load::Pending => run.push_emoji(None, kind, st),
            Load::Ready(px) => run.push_emoji(Some(px), kind, st),
        },
        Node::Timestamp { timestamp, .. } => {
            let s = super::chat::format_full_date_time(*timestamp * 1000);
            run.push_span(&s, |sp| sp.bg(p.bg_code, 2.0));
        }
        Node::List { items, .. } => {
            for it in items {
                kids(&it.children, st, run);
            }
        }
        Node::Table { .. } | Node::TableRow { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_emoji_slots_reserve_fluxers_emoji_size() {
        for (size, lh) in [(16.0, 22.0), (22.0, 26.0), (13.0, 18.0)] {
            let side = 1.5 * size;
            let style = font(size, 400.0).lh(lh);
            let plain = rune::text::measure_inline("ab", &[], &[], style, None).0;
            let slot = emoji_slot(size, side, false);
            let (w, h) = rune::text::measure_inline(&format!("a{PLACEHOLDER}b"), &[], &[(1, slot)], style, None);
            assert!((w - plain - side).abs() < 0.5, "{size}: inline box added {}", w - plain);
            assert!(h >= lh.max(side) - 0.5, "{size}/{lh}: line {h} tall");
        }
    }

    #[test]
    fn compact_prefix_does_not_leak_into_copied_text() {
        let drawn = format!("{PLACEHOLDER}hello");
        let map = CopyMap::from([("msg".into(), (Snowflake(1), vec![(0..PLACEHOLDER.len(), String::new())]))]);
        assert_eq!(copy_selection([(Some("msg"), 0..drawn.len(), drawn.as_str())], &map, &HashSet::new()), "hello");
    }

    #[test]
    fn copying_maps_placeholders_back_to_emoji() {
        let ph = PLACEHOLDER;
        let drawn = format!("hi {ph} there {ph}!");
        let (a, b) = (3, 3 + ph.len());
        let (c, d) = (b + 7, b + 7 + ph.len());
        let mut map = CopyMap::new();
        map.insert("m1-t0".into(), (Snowflake(1), vec![(a..b, "😀".into()), (c..d, ":fluxer:".into())]));
        map.insert("m1-t1".into(), (Snowflake(1), vec![]));
        map.insert("m2-t0".into(), (Snowflake(2), vec![]));
        map.insert("m3-t0".into(), (Snowflake(3), vec![]));
        let heads = HashSet::from([Snowflake(1), Snowflake(3)]);
        let one = |r: Range<usize>| copy_selection([(Some("m1-t0"), r.clone(), &drawn[r])], &map, &heads);
        assert_eq!(one(0..drawn.len()), "hi 😀 there :fluxer:!");
        assert_eq!(one(0..b), "hi 😀");
        assert_eq!(one(c..drawn.len()), ":fluxer:!");
        assert_eq!(one(a..b), "😀");
        // Ending right at a placeholder's start leaves it out (and the trailing space).
        assert_eq!(one(0..a), "hi");
        // Across messages: a newline inside one, a blank line before a group's first message.
        let texts = [
            (Some("m1-t0"), b + 1..drawn.len(), &drawn[b + 1..]),
            (Some("m1-t1"), 0..4, "code"),
            (Some("m2-t0"), 0..3, "two"),
            (Some("m3-t0"), 0..5, "three"),
        ];
        assert_eq!(copy_selection(texts, &map, &heads), "there :fluxer:!\ncode\ntwo\n\nthree");
        // Texts the map doesn't know copy as drawn.
        assert_eq!(copy_selection([(None, 0..4, "a\u{a0}b")], &map, &heads), "a b");
    }
}
