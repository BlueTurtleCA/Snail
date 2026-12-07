//! Markdown rendering for assistant messages.
//!
//! Pure module (no I/O, no ratatui): pull-parses streamed Markdown with
//! pulldown-cmark, converts the events into a small block IR, and lays the IR
//! out into styled [`TextSpan`] rows for the viewport. Streaming is safe by
//! construction: unclosed syntax (e.g. `**bol` mid-stream) parses as literal
//! text, so partial output renders cleanly and snaps into its final form when
//! the next chunk lands.
//!
//! Stage 1 ([`parse_blocks`]) turns events into [`Block`]s; stage 2
//! ([`layout`]) turns blocks into width-wrapped, styled rows. The renderer
//! (`src/ui/render.rs`) maps [`InlineStyle`] flags onto colors/modifiers.

use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

/// Inline/block styling flags carried by a [`TextSpan`]. Flags are additive so
/// nested emphasis merges cleanly (bold inside a heading stays bold).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InlineStyle {
    /// `**strong**`
    pub bold: bool,
    /// `*emphasis*`
    pub italic: bool,
    /// `~~struck~~`
    pub strikethrough: bool,
    /// Inline code span (`` `code` ``).
    pub code: bool,
    /// The row is part of a code block (the renderer draws a background band).
    pub code_block: bool,
    /// Heading text; 0 = not a heading, 1..=6 = heading level.
    pub heading_level: u8,
    /// Link label (underlined).
    pub link: bool,
    /// Link destination URL (dim, appended after the label).
    pub url: bool,
    /// List bullet / number / task-checkbox marker.
    pub marker: bool,
    /// Blockquote body text (dim italic).
    pub quote: bool,
    /// Blockquote gutter character (`│`).
    pub quote_gutter: bool,
    /// Table border / horizontal rule (dim).
    pub border: bool,
}

/// A run of text with a style.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextSpan {
    /// The text content.
    pub text: String,
    /// The style flags.
    pub style: InlineStyle,
}

impl TextSpan {
    /// A plain (unstyled) span.
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            style: InlineStyle::default(),
        }
    }
}

/// One parsed block-level element (stage 1 of rendering).
#[derive(Debug, Clone, PartialEq)]
enum Block {
    Paragraph(Vec<TextSpan>),
    Heading {
        level: u8,
        content: Vec<TextSpan>,
    },
    Code {
        lang: Option<String>,
        code: String,
    },
    Quote(Vec<Block>),
    List {
        ordered: Option<u64>,
        items: Vec<Item>,
    },
    Table(TableData),
    /// A thematic break (`---`).
    Rule,
    /// Raw HTML (rendered verbatim; pure comments are dropped).
    Raw(String),
}

/// One list item.
#[derive(Debug, Clone, PartialEq)]
struct Item {
    /// Task-list checkbox state (`Some` when the item is a task).
    task: Option<bool>,
    /// The item's content blocks (nested lists, paragraphs, ...).
    blocks: Vec<Block>,
}

/// A parsed GFM pipe table.
#[derive(Debug, Clone, PartialEq)]
struct TableData {
    /// Per-column text alignment.
    alignments: Vec<Alignment>,
    /// Header cells (each cell = inline spans).
    header: Vec<Vec<TextSpan>>,
    /// Body rows (each row = cells).
    rows: Vec<Vec<Vec<TextSpan>>>,
}

/// The parser options: GFM tables, strikethrough and task lists.
fn parser_options() -> Options {
    let mut options = Options::empty();
    options
        .insert(Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS);
    options
}

/// Container frames currently being filled (stage 1 stack).
enum Frame {
    Quote {
        blocks: Vec<Block>,
    },
    List {
        ordered: Option<u64>,
        items: Vec<Item>,
    },
    Item {
        task: Option<bool>,
        blocks: Vec<Block>,
    },
    Table {
        data: TableData,
        /// Cells of the row currently being collected.
        row: Vec<Vec<TextSpan>>,
        /// Whether the row being collected is the header row.
        in_head: bool,
    },
}

/// A pending link: the destination plus the inline-span index the link started
/// at (so autolinks, whose label *is* the URL, can skip the suffix).
struct PendingLink {
    dest: String,
    start: usize,
}

/// Appends a completed block to the innermost sink (quote / item / top level).
fn push_block(blocks: &mut Vec<Block>, stack: &mut [Frame], block: Block) {
    match stack.last_mut() {
        Some(Frame::Quote { blocks: qb }) => qb.push(block),
        Some(Frame::Item { blocks: ib, .. }) => ib.push(block),
        // Lists contain only items and tables only cells; a block landing here
        // would be a parser anomaly — drop it rather than misplace it.
        Some(Frame::List { .. }) | Some(Frame::Table { .. }) => {}
        None => blocks.push(block),
    }
}

/// Flushes pending inline content as a paragraph into the innermost sink
/// (containers can interrupt an open paragraph).
fn flush_inline(inline: &mut Vec<TextSpan>, blocks: &mut Vec<Block>, stack: &mut [Frame]) {
    if !inline.is_empty() {
        let pending = std::mem::take(inline);
        push_block(blocks, stack, Block::Paragraph(pending));
    }
}

/// Stage 1: parse Markdown into block IR.
fn parse_blocks(text: &str) -> Vec<Block> {
    let parser = Parser::new_ext(text, parser_options());
    let mut blocks: Vec<Block> = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();

    // Inline state for the block currently collecting content.
    let mut inline: Vec<TextSpan> = Vec::new();
    let mut style = InlineStyle::default();
    let mut style_stack: Vec<(InlineStyle, Option<PendingLink>)> = Vec::new();
    let mut code: Option<(Option<String>, String)> = None;
    let mut html: Option<String> = None;
    let mut image_dest: Option<String> = None;

    for event in parser {
        match event {
            // ---- Block starts (flush any interrupted paragraph first) ----
            Event::Start(Tag::Paragraph) | Event::Start(Tag::Heading { .. }) => {
                flush_inline(&mut inline, &mut blocks, &mut stack);
            }
            Event::Start(Tag::BlockQuote(_)) => {
                flush_inline(&mut inline, &mut blocks, &mut stack);
                stack.push(Frame::Quote { blocks: Vec::new() });
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                flush_inline(&mut inline, &mut blocks, &mut stack);
                let lang = match kind {
                    CodeBlockKind::Indented => None,
                    CodeBlockKind::Fenced(info) => {
                        let info = info.trim().to_string();
                        (!info.is_empty()).then_some(info)
                    }
                };
                code = Some((lang, String::new()));
            }
            Event::Start(Tag::HtmlBlock) => {
                flush_inline(&mut inline, &mut blocks, &mut stack);
                html = Some(String::new());
            }
            Event::Start(Tag::List(start)) => {
                flush_inline(&mut inline, &mut blocks, &mut stack);
                stack.push(Frame::List {
                    ordered: start,
                    items: Vec::new(),
                });
            }
            Event::Start(Tag::Item) => {
                stack.push(Frame::Item {
                    task: None,
                    blocks: Vec::new(),
                });
            }
            Event::Start(Tag::Table(alignments)) => {
                flush_inline(&mut inline, &mut blocks, &mut stack);
                stack.push(Frame::Table {
                    data: TableData {
                        alignments,
                        header: Vec::new(),
                        rows: Vec::new(),
                    },
                    row: Vec::new(),
                    in_head: false,
                });
            }
            Event::Start(Tag::TableHead) => {
                if let Some(Frame::Table { row, in_head, .. }) = stack.last_mut() {
                    *in_head = true;
                    row.clear();
                }
            }
            Event::Start(Tag::TableRow) => {
                if let Some(Frame::Table { row, .. }) = stack.last_mut() {
                    row.clear();
                }
            }
            Event::Start(Tag::TableCell) => {
                // Cell content accumulates in `inline`, like any paragraph.
                style = InlineStyle::default();
            }

            // ---- Inline starts ----
            Event::Start(Tag::Emphasis) => {
                style_stack.push((style, None));
                style.italic = true;
            }
            Event::Start(Tag::Strong) => {
                style_stack.push((style, None));
                style.bold = true;
            }
            Event::Start(Tag::Strikethrough) => {
                style_stack.push((style, None));
                style.strikethrough = true;
            }
            Event::Start(Tag::Link { dest_url, .. }) => {
                style_stack.push((
                    style,
                    Some(PendingLink {
                        dest: dest_url.to_string(),
                        start: inline.len(),
                    }),
                ));
                style.link = true;
            }
            Event::Start(Tag::Image { dest_url, .. }) => {
                image_dest = Some(dest_url.to_string());
            }
            // Tags for features we do not enable (footnotes, definition
            // lists, metadata blocks, math, sub/superscript): ignore.
            Event::Start(_) => {}

            // ---- Content ----
            Event::Text(t) => {
                if let Some((_, raw)) = code.as_mut() {
                    raw.push_str(&t);
                } else {
                    inline.push(TextSpan {
                        text: t.to_string(),
                        style,
                    });
                }
            }
            Event::Code(c) => {
                if let Some((_, raw)) = code.as_mut() {
                    raw.push_str(&c);
                } else {
                    inline.push(TextSpan {
                        text: c.to_string(),
                        style: InlineStyle {
                            code: true,
                            ..style
                        },
                    });
                }
            }
            Event::Html(h) => {
                if let Some(acc) = html.as_mut() {
                    acc.push_str(&h);
                }
            }
            Event::InlineHtml(h) => {
                let h = h.to_string();
                if code.is_none() && html.is_none() && !h.trim_start().starts_with("<!--") {
                    inline.push(TextSpan::plain(h));
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if code.is_none() && html.is_none() {
                    inline.push(TextSpan {
                        text: " ".into(),
                        style,
                    });
                }
            }
            Event::Rule => {
                flush_inline(&mut inline, &mut blocks, &mut stack);
                push_block(&mut blocks, &mut stack, Block::Rule);
            }
            Event::TaskListMarker(checked) => {
                if let Some(Frame::Item { task, .. }) = stack.last_mut() {
                    *task = Some(checked);
                }
            }
            Event::FootnoteReference(_) | Event::InlineMath(_) | Event::DisplayMath(_) => {}

            // ---- Block ends ----
            Event::End(TagEnd::Paragraph) => {
                let pending = std::mem::take(&mut inline);
                push_block(&mut blocks, &mut stack, Block::Paragraph(pending));
            }
            Event::End(TagEnd::Heading(level)) => {
                let pending = std::mem::take(&mut inline);
                push_block(
                    &mut blocks,
                    &mut stack,
                    Block::Heading {
                        level: level as u8,
                        content: pending,
                    },
                );
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some((lang, raw)) = code.take() {
                    push_block(&mut blocks, &mut stack, Block::Code { lang, code: raw });
                }
            }
            Event::End(TagEnd::HtmlBlock) => {
                if let Some(raw) = html.take() {
                    let trimmed = raw.trim();
                    let is_comment = trimmed.starts_with("<!--") && trimmed.ends_with("-->");
                    if !is_comment {
                        push_block(&mut blocks, &mut stack, Block::Raw(raw));
                    }
                }
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                if let Some(Frame::Quote { blocks: qb }) = stack.pop() {
                    flush_inline(&mut inline, &mut blocks, &mut stack);
                    push_block(&mut blocks, &mut stack, Block::Quote(qb));
                }
            }
            Event::End(TagEnd::List(_)) => {
                if let Some(Frame::List { ordered, items }) = stack.pop() {
                    flush_inline(&mut inline, &mut blocks, &mut stack);
                    push_block(&mut blocks, &mut stack, Block::List { ordered, items });
                }
            }
            Event::End(TagEnd::Item) => {
                flush_inline(&mut inline, &mut blocks, &mut stack);
                if let Some(Frame::Item { task, blocks: ib }) = stack.pop() {
                    if let Some(Frame::List { items, .. }) = stack.last_mut() {
                        items.push(Item { task, blocks: ib });
                    }
                }
            }
            Event::End(TagEnd::Table) => {
                // Commit any dangling row (defensive: body rows always end with
                // End(TableRow), but a truncated stream could leave one open).
                if let Some(Frame::Table {
                    data, row, in_head, ..
                }) = stack.last_mut()
                {
                    if !row.is_empty() {
                        if *in_head {
                            data.header = std::mem::take(row);
                        } else {
                            data.rows.push(std::mem::take(row));
                        }
                    }
                }
                if let Some(Frame::Table { data, .. }) = stack.pop() {
                    flush_inline(&mut inline, &mut blocks, &mut stack);
                    push_block(&mut blocks, &mut stack, Block::Table(data));
                }
            }
            Event::End(TagEnd::TableHead) => {
                if let Some(Frame::Table { data, row, in_head }) = stack.last_mut() {
                    *in_head = false;
                    if !row.is_empty() {
                        data.header = std::mem::take(row);
                    }
                }
            }
            Event::End(TagEnd::TableRow) => {
                if let Some(Frame::Table { data, row, in_head }) = stack.last_mut() {
                    let completed = std::mem::take(row);
                    if *in_head {
                        data.header = completed;
                    } else {
                        data.rows.push(completed);
                    }
                }
            }
            Event::End(TagEnd::TableCell) => {
                if let Some(Frame::Table { row, .. }) = stack.last_mut() {
                    let cell = std::mem::take(&mut inline);
                    row.push(cell);
                }
            }

            // ---- Inline ends ----
            Event::End(TagEnd::Emphasis)
            | Event::End(TagEnd::Strong)
            | Event::End(TagEnd::Strikethrough) => {
                if let Some((prev, _)) = style_stack.pop() {
                    style = prev;
                }
            }
            Event::End(TagEnd::Link) => {
                let (prev, link) = style_stack.pop().unwrap_or((InlineStyle::default(), None));
                style = prev;
                if let Some(PendingLink { dest, start }) = link {
                    // Autolinks already show the URL as the label.
                    let label: String = inline[start..].iter().map(|s| s.text.as_str()).collect();
                    if !dest.is_empty() && label != dest {
                        inline.push(TextSpan {
                            text: format!(" ({dest})"),
                            style: InlineStyle {
                                url: true,
                                ..InlineStyle::default()
                            },
                        });
                    }
                }
            }
            Event::End(TagEnd::Image) => {
                if let Some(dest) = image_dest.take() {
                    if !dest.is_empty() {
                        inline.push(TextSpan {
                            text: format!(" ({dest})"),
                            style: InlineStyle {
                                url: true,
                                ..InlineStyle::default()
                            },
                        });
                    }
                }
            }
            Event::End(_) => {}
        }
    }
    flush_inline(&mut inline, &mut blocks, &mut stack);
    blocks
}

/// Lays out Markdown `text` into styled rows for `width` columns. Trailing
/// blank rows are dropped (matching the plain-text viewport behavior).
pub fn layout(text: &str, width: usize) -> Vec<Vec<TextSpan>> {
    let width = width.max(1);
    let blocks = parse_blocks(text);
    let mut rows: Vec<Vec<TextSpan>> = Vec::new();
    layout_blocks(&blocks, width, &mut rows);
    while rows.last().is_some_and(|r| row_is_blank(r)) {
        rows.pop();
    }
    rows
}

/// Lays out blocks with a blank row between each (top level).
fn layout_blocks(blocks: &[Block], width: usize, out: &mut Vec<Vec<TextSpan>>) {
    for (i, block) in blocks.iter().enumerate() {
        if i > 0 {
            out.push(Vec::new());
        }
        layout_block(block, width, out);
    }
}

/// Lays out one block into `out`. Rows are produced in *local* coordinates
/// (no indent prefix); callers like list items prepend prefixes themselves.
fn layout_block(block: &Block, width: usize, out: &mut Vec<Vec<TextSpan>>) {
    match block {
        Block::Paragraph(content) => {
            out.extend(wrap_spans(content, width));
        }
        Block::Heading { level, content } => {
            if content.iter().all(|s| s.text.trim().is_empty()) {
                return; // empty heading: nothing to show
            }
            let styled: Vec<TextSpan> = content
                .iter()
                .map(|s| TextSpan {
                    text: s.text.clone(),
                    style: InlineStyle {
                        heading_level: *level,
                        ..s.style
                    },
                })
                .collect();
            out.extend(wrap_spans(&styled, width));
        }
        Block::Code { lang, code } => {
            if let Some(lang) = lang {
                out.push(vec![TextSpan {
                    text: format!("  {lang}"),
                    style: InlineStyle {
                        code_block: true,
                        italic: true,
                        ..InlineStyle::default()
                    },
                }]);
            }
            for line in code_lines(code) {
                out.push(vec![TextSpan {
                    text: format!("  {line}"),
                    style: InlineStyle {
                        code_block: true,
                        ..InlineStyle::default()
                    },
                }]);
            }
        }
        Block::Quote(inner) => {
            let mut sub: Vec<Vec<TextSpan>> = Vec::new();
            layout_blocks(inner, width.saturating_sub(2).max(1), &mut sub);
            for mut row in sub {
                row.insert(
                    0,
                    TextSpan {
                        text: "│ ".into(),
                        style: InlineStyle {
                            quote_gutter: true,
                            ..InlineStyle::default()
                        },
                    },
                );
                for s in row.iter_mut().skip(1) {
                    s.style.quote = true;
                }
                out.push(row);
            }
        }
        Block::List { ordered, items } => {
            let start = ordered.unwrap_or(1);
            for (idx, item) in items.iter().enumerate() {
                let marker = match item.task {
                    Some(true) => "☑ ".to_string(),
                    Some(false) => "☐ ".to_string(),
                    None if ordered.is_some() => {
                        format!("{}. ", start.saturating_add(idx as u64))
                    }
                    None => "• ".to_string(),
                };
                let marker_width = marker.chars().count();
                let mut sub: Vec<Vec<TextSpan>> = Vec::new();
                layout_item_blocks(
                    &item.blocks,
                    width.saturating_sub(marker_width).max(1),
                    &mut sub,
                );
                if sub.is_empty() {
                    continue; // empty item: nothing to show
                }
                // Marker on the first row; continuation rows align under the
                // content (hanging indent).
                sub[0].insert(
                    0,
                    TextSpan {
                        text: marker,
                        style: InlineStyle {
                            marker: true,
                            ..InlineStyle::default()
                        },
                    },
                );
                for row in sub.iter_mut().skip(1) {
                    row.insert(0, TextSpan::plain(" ".repeat(marker_width)));
                }
                out.extend(sub);
            }
        }
        Block::Table(data) => layout_table(data, width, out),
        Block::Rule => {
            out.push(vec![TextSpan {
                text: "─".repeat(width),
                style: InlineStyle {
                    border: true,
                    ..InlineStyle::default()
                },
            }]);
        }
        Block::Raw(raw) => {
            for line in code_lines(raw) {
                out.push(vec![TextSpan::plain(line.to_string())]);
            }
        }
    }
}

/// Lays out an item's content blocks. Nested lists hug the parent item (no
/// blank row); other blocks keep the usual blank-row spacing.
fn layout_item_blocks(blocks: &[Block], width: usize, out: &mut Vec<Vec<TextSpan>>) {
    for (i, block) in blocks.iter().enumerate() {
        let prev_is_list = i > 0 && matches!(blocks[i - 1], Block::List { .. });
        let is_list = matches!(block, Block::List { .. });
        if i > 0 && !prev_is_list && !is_list {
            out.push(Vec::new());
        }
        layout_block(block, width, out);
    }
}

/// The narrowest column the grid renderer is willing to use; below this the
/// table falls back to joined rows (no data loss, no clipping).
const MIN_TABLE_COL: usize = 4;

/// Lays out a pipe table: a bordered grid when it fits, joined rows otherwise.
fn layout_table(data: &TableData, width: usize, out: &mut Vec<Vec<TextSpan>>) {
    let ncols = data
        .alignments
        .len()
        .max(data.header.iter().map(Vec::len).max().unwrap_or(0))
        .max(data.rows.iter().map(Vec::len).max().unwrap_or(0))
        .max(1);

    // Normalize: pad every row to `ncols` cells, and bold the header cells.
    let header: Vec<Vec<TextSpan>> = pad_cells(&data.header, ncols);
    let header: Vec<Vec<TextSpan>> = header
        .into_iter()
        .map(|cell| {
            let mut cell = cell;
            for s in &mut cell {
                s.style.bold = true;
            }
            cell
        })
        .collect();
    let rows: Vec<Vec<Vec<TextSpan>>> = data.rows.iter().map(|r| pad_cells(r, ncols)).collect();

    // Natural column widths from all cell content.
    let widths: Vec<usize> = (0..ncols)
        .map(|c| {
            let mut w = span_width(&header[c]);
            for r in &rows {
                w = w.max(span_width(&r[c]));
            }
            w.max(1)
        })
        .collect();

    let overhead = 2 * ncols + 1;
    let total: usize = widths.iter().sum::<usize>() + overhead;
    if total <= width {
        layout_grid(&header, &rows, &widths, &data.alignments, out);
        return;
    }
    let avail = width.saturating_sub(overhead);
    if avail / ncols < MIN_TABLE_COL {
        // Too many columns to grid: joined rows keep every cell readable.
        layout_table_joined(&header, &rows, width, out);
        return;
    }
    // Squeeze: equal-width columns (cells wrap inside them).
    let base = avail / ncols;
    layout_grid(&header, &rows, &vec![base; ncols], &data.alignments, out);
}

/// Renders the grid: header row, a `├─┬─┤` separator, then the body rows.
fn layout_grid(
    header: &[Vec<TextSpan>],
    rows: &[Vec<Vec<TextSpan>>],
    widths: &[usize],
    alignments: &[Alignment],
    out: &mut Vec<Vec<TextSpan>>,
) {
    out_table_row(header, widths, alignments, out);
    // Separator under the header.
    let mut sep = String::from("├");
    for (i, w) in widths.iter().enumerate() {
        if i > 0 {
            sep.push('┼');
        }
        sep.push_str(&"─".repeat(w + 2));
    }
    sep.push('┤');
    out.push(vec![TextSpan {
        text: sep,
        style: InlineStyle {
            border: true,
            ..InlineStyle::default()
        },
    }]);
    for row in rows {
        out_table_row(row, widths, alignments, out);
    }
}

/// Renders one table row: cells aligned inside their columns, `│`-separated.
fn out_table_row(
    cells: &[Vec<TextSpan>],
    widths: &[usize],
    alignments: &[Alignment],
    out: &mut Vec<Vec<TextSpan>>,
) {
    // Visual lines per cell (cells wrap inside their column).
    let cell_lines: Vec<Vec<Vec<TextSpan>>> = cells
        .iter()
        .zip(widths)
        .map(|(cell, w)| wrap_spans(cell, *w))
        .collect();
    let height = cell_lines.iter().map(Vec::len).max().unwrap_or(1).max(1);
    for phys in 0..height {
        let mut spans: Vec<TextSpan> = Vec::new();
        spans.push(border_span("│"));
        for (c, lines) in cell_lines.iter().enumerate() {
            let align = alignments.get(c).copied().unwrap_or(Alignment::None);
            let text_spans = lines.get(phys).cloned().unwrap_or_default();
            let text_w = span_width(&text_spans);
            let (left, right) = match align {
                Alignment::Center => {
                    let slack = widths[c].saturating_sub(text_w);
                    (slack / 2, slack - slack / 2)
                }
                Alignment::Right => (widths[c].saturating_sub(text_w), 0),
                Alignment::None | Alignment::Left => (0, widths[c].saturating_sub(text_w)),
            };
            spans.push(TextSpan::plain(" ".repeat(left + 1)));
            spans.extend(text_spans);
            spans.push(TextSpan::plain(" ".repeat(right + 1)));
            spans.push(border_span("│"));
        }
        out.push(spans);
    }
}

/// A dim border span.
fn border_span(text: &str) -> TextSpan {
    TextSpan {
        text: text.into(),
        style: InlineStyle {
            border: true,
            ..InlineStyle::default()
        },
    }
}

/// Fallback for tables too wide to grid: each logical row's cells joined by a
/// dim separator and wrapped (no column alignment, no clipping).
fn layout_table_joined(
    header: &[Vec<TextSpan>],
    rows: &[Vec<Vec<TextSpan>>],
    width: usize,
    out: &mut Vec<Vec<TextSpan>>,
) {
    for row in std::iter::once(header).chain(rows.iter().map(Vec::as_slice)) {
        let mut spans: Vec<TextSpan> = Vec::new();
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                spans.push(border_span(" │ "));
            }
            spans.extend(cell.iter().cloned());
        }
        out.extend(wrap_spans(&spans, width));
    }
}

/// Pads a row of cells to `ncols` with empty cells (and truncates extras).
fn pad_cells(cells: &[Vec<TextSpan>], ncols: usize) -> Vec<Vec<TextSpan>> {
    let mut out: Vec<Vec<TextSpan>> = cells.to_vec();
    out.resize(ncols, Vec::new());
    out.truncate(ncols);
    out
}

/// The character width of a span list.
fn span_width(spans: &[TextSpan]) -> usize {
    spans.iter().map(|s| s.text.chars().count()).sum()
}

/// Splits raw block text into lines, dropping a single trailing empty line
/// (fenced code never meaningfully ends on one).
fn code_lines(raw: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = raw.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

/// True when a row renders as blank (all spans whitespace or empty).
fn row_is_blank(row: &[TextSpan]) -> bool {
    row.iter().all(|s| s.text.chars().all(char::is_whitespace))
}

/// Wraps styled spans to `width` columns, preferring word boundaries (the same
/// rule as the plain-text viewport wrap). Always returns at least one row.
fn wrap_spans(spans: &[TextSpan], width: usize) -> Vec<Vec<TextSpan>> {
    let width = width.max(1);
    let text: String = spans.iter().map(|s| s.text.as_str()).collect();
    if text.is_empty() {
        return vec![Vec::new()];
    }
    let chars: Vec<char> = text.chars().collect();
    // The owning span index per character.
    let mut owner: Vec<u32> = Vec::with_capacity(chars.len());
    for (i, s) in spans.iter().enumerate() {
        for _ in s.text.chars() {
            owner.push(i as u32);
        }
    }
    // Greedy wrap: break after the last whitespace in the window when there is
    // one, else hard-break at the window edge.
    let n = chars.len();
    let mut rows: Vec<Vec<TextSpan>> = Vec::new();
    let mut start = 0;
    while start < n {
        let end = if n - start <= width {
            n
        } else {
            let mut cut = start + width;
            for j in (start..start + width).rev() {
                if chars[j].is_whitespace() {
                    cut = j + 1;
                    break;
                }
            }
            cut
        };
        // Re-split the cut into spans.
        let mut row: Vec<TextSpan> = Vec::new();
        let mut i = start;
        while i < end {
            let o = owner[i] as usize;
            let mut j = i + 1;
            while j < end && owner[j] as usize == o {
                j += 1;
            }
            row.push(TextSpan {
                text: chars[i..j].iter().collect(),
                style: spans[o].style,
            });
            i = j;
        }
        rows.push(row);
        start = end;
        // Skip whitespace at the start of the next row (word-break rule).
        while start < n && chars[start].is_whitespace() {
            start += 1;
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Layout + join spans into plain text rows.
    fn rows(text: &str, width: usize) -> Vec<String> {
        layout(text, width)
            .into_iter()
            .map(|row| row.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect()
    }

    #[test]
    fn plain_text_renders_verbatim() {
        assert_eq!(rows("hello world", 80), vec!["hello world"]);
    }

    #[test]
    fn emphasis_markers_are_stripped_and_styles_applied() {
        let laid = layout("a **bold** *it* `code`", 80);
        let text: String = laid[0].iter().map(|s| s.text.as_str()).collect();
        assert_eq!(text, "a bold it code");
        assert!(laid[0].iter().any(|s| s.style.bold));
        assert!(laid[0].iter().any(|s| s.style.italic));
        assert!(laid[0].iter().any(|s| s.style.code));
    }

    #[test]
    fn strikethrough_is_styled() {
        let laid = layout("~~gone~~", 80);
        assert_eq!(rows("~~gone~~", 80), vec!["gone"]);
        assert!(laid[0].iter().any(|s| s.style.strikethrough));
    }

    #[test]
    fn headings_strip_markers_and_carry_level() {
        let laid = layout("## Subtitle", 80);
        let text: String = laid[0].iter().map(|s| s.text.as_str()).collect();
        assert_eq!(text, "Subtitle");
        assert_eq!(laid[0][0].style.heading_level, 2);
    }

    #[test]
    fn fenced_code_block_rows_carry_code_block_style() {
        let laid = layout("```rust\nlet x = 1;\n```", 80);
        // Language row + code row.
        assert_eq!(laid.len(), 2);
        assert!(laid[0].iter().all(|s| s.style.code_block));
        assert!(laid[0][0].text.contains("rust"));
        assert!(laid[1][0].text.contains("let x = 1;"));
        assert!(laid[1].iter().all(|s| s.style.code_block));
    }

    #[test]
    fn indented_code_block_has_no_language_row() {
        let laid = layout("    fn main() {}", 80);
        assert_eq!(laid.len(), 1);
        assert!(laid[0].iter().all(|s| s.style.code_block));
        assert!(laid[0][0].text.contains("fn main() {}"));
    }

    #[test]
    fn unordered_list_renders_bullets() {
        assert_eq!(rows("- one\n- two", 80), vec!["• one", "• two"]);
    }

    #[test]
    fn ordered_list_numbers_items() {
        assert_eq!(
            rows("1. one\n1. two\n1. three", 80),
            vec!["1. one", "2. two", "3. three"]
        );
    }

    #[test]
    fn ordered_list_respects_start() {
        assert_eq!(rows("3. a\n4. b", 80), vec!["3. a", "4. b"]);
    }

    #[test]
    fn task_list_renders_checkboxes() {
        assert_eq!(rows("- [ ] todo\n- [x] done", 80), vec!["☐ todo", "☑ done"]);
    }

    #[test]
    fn nested_list_hugs_the_parent_item() {
        assert_eq!(rows("- outer\n  - inner", 80), vec!["• outer", "  • inner"]);
    }

    #[test]
    fn multi_paragraph_item_keeps_spacing() {
        // The blank separator row inside the item carries the continuation
        // indent (visually blank).
        assert_eq!(rows("- one\n\n  two", 80), vec!["• one", "  ", "  two"]);
    }

    #[test]
    fn blockquote_gets_a_gutter() {
        let out = rows("> quoted", 80);
        assert_eq!(out, vec!["│ quoted"]);
    }

    #[test]
    fn rule_renders_as_a_line() {
        let out = rows("---", 80);
        assert_eq!(out.len(), 1);
        assert!(out[0].chars().all(|c| c == '─'));
    }

    #[test]
    fn table_renders_a_grid_with_alignment() {
        let md = "| Name | Qty |\n| --- | ---: |\n| apple | 3 |\n| pear | 12 |";
        let laid = layout(md, 40);
        let out: Vec<String> = laid
            .iter()
            .map(|row| row.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect();
        // Header row, separator, then body rows.
        assert!(out[0].starts_with('│') && out[0].contains("Name") && out[0].contains("Qty"));
        assert!(out[1].starts_with('├') && out[1].ends_with('┤') && out[1].contains('┼'));
        assert!(out[2].contains("apple"));
        // Right-aligned quantity column: the value hugs the right border.
        assert!(out[2].contains("3 │"));
        assert!(out[3].contains("12 │"));
        // Header cells are bold.
        assert!(laid[0].iter().any(|s| s.style.bold));
    }

    #[test]
    fn wide_table_falls_back_to_joined_rows() {
        let md = "| a | b | c | d | e | f | g | h | i | j | k | l | m |\n\
                  | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n\
                  | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 | 10 | 11 | 12 | 13 |";
        let out = rows(md, 40);
        // No grid borders in the fallback ...
        assert!(out.iter().all(|r| !r.contains('┼')));
        // ... but every cell survives (the joined header wraps, so check all
        // rows together).
        let joined: String = out.concat();
        for c in 'a'..='m' {
            assert!(joined.contains(c), "missing cell {c}: {out:?}");
        }
    }

    #[test]
    fn links_append_the_destination() {
        assert_eq!(
            rows("see [docs](https://example.com)", 80),
            vec!["see docs (https://example.com)"]
        );
    }

    #[test]
    fn autolinks_do_not_duplicate_the_url() {
        assert_eq!(
            rows("<https://example.com>", 80),
            vec!["https://example.com"]
        );
    }

    #[test]
    fn partial_emphasis_renders_literally_while_streaming() {
        assert_eq!(rows("a **bol", 80), vec!["a **bol"]);
    }

    #[test]
    fn unclosed_fence_streams_as_a_code_block() {
        let laid = layout("```\ncode here", 80);
        assert!(!laid.is_empty());
        assert!(
            laid.iter()
                .all(|row| row.iter().all(|s| s.style.code_block))
        );
    }

    #[test]
    fn wrapping_respects_the_width() {
        let out = rows("aaaa bbbb cccc dddd", 9);
        assert!(out.len() >= 2);
        for row in &out {
            assert!(row.chars().count() <= 9);
        }
    }

    #[test]
    fn blank_rows_between_blocks() {
        assert_eq!(
            rows("para one\n\npara two", 80),
            vec!["para one", "", "para two"]
        );
    }

    #[test]
    fn trailing_blank_rows_are_dropped() {
        assert_eq!(rows("hello\n\n\n", 80), vec!["hello"]);
    }

    #[test]
    fn html_comments_are_dropped() {
        let out = rows("before\n\n<!-- secret -->\n\nafter", 80);
        assert!(!out.iter().any(|r| r.contains("secret")));
    }

    #[test]
    fn empty_text_lays_out_no_rows() {
        assert!(layout("", 80).is_empty());
        assert!(layout("   ", 80).is_empty());
    }
}
