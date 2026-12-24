use std::ops::Range;

use crossterm::style::Color;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub const BLOCKQUOTE_PREFIX: &str = "  ┃ ";
pub const BLOCKQUOTE_PREFIX_TRIMMED: &str = "  ┃";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Style {
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub dim: bool,
    pub link_url: Option<String>,
    /// Visual scaffolding rather than document content — code-block borders,
    /// padding, line numbers, blockquote bars, table rules. Stripped from copied
    /// text so a paste yields clean source. Lives on `Style` (next to the equally
    /// non-visual `link_url`) because `word_wrap` clones the style onto every
    /// segment it produces, so the flag survives wrapping for free.
    pub decoration: bool,
    /// The label, such as `TODO:`, this text is part of, as its index in
    /// `DocumentInfo::reminders`.
    pub label: Option<usize>,
}

impl Style {
    /// Base style for frame spans — anything drawn as scaffolding around
    /// content rather than as content itself.
    ///
    /// Build on it with struct update syntax so every frame span opts into
    /// `decoration` by construction rather than by remembering the field:
    /// `Style { fg: Some(border), ..Style::frame() }`. Forgetting it leaks
    /// box-drawing characters into the user's clipboard, which is silent.
    pub fn frame() -> Self {
        Style {
            decoration: true,
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug)]
pub struct StyledSpan {
    pub text: String,
    pub style: Style,
}

impl StyledSpan {
    /// Blank columns that align text with the line above. They are layout, not
    /// content, so a copy leaves them out.
    pub fn indent(cols: usize) -> Self {
        StyledSpan {
            text: " ".repeat(cols),
            style: Style::frame(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub enum LineMeta {
    #[default]
    None,
    Heading {
        level: u8,
        text: String,
    },
    CodeContent {
        block_id: usize,
        /// A row of a rendered diagram rather than of a code block. A diagram
        /// is 2D art on a fixed grid: word-wrapping a row moves its overflow
        /// onto a row of its own, where it reads as a second broken diagram
        /// instead of a continuation, so an over-wide row scrolls in the viewer
        /// and is clipped elsewhere.
        diagram: bool,
    },
    ListItem {
        list_id: usize,
    },
    TaskItem {
        list_id: usize,
        checked: bool,
        /// Byte offset of the `[` in `[ ]`/`[x]` in the source markdown.
        bracket_offset: usize,
    },
    SlideBreak,
    /// A row or rule of a table.
    Table,
    #[allow(dead_code)]
    Image {
        url: String,
        alt: String,
        row: usize,
        total_rows: usize,
    },
}

#[derive(Clone, Debug, Default)]
pub struct Line {
    pub spans: Vec<StyledSpan>,
    pub meta: LineMeta,
    /// Set when this line continues the previous one because `wrap_lines` broke
    /// it to fit, holding the content whitespace dropped at the break (often
    /// empty). Lets a copy rejoin the pieces instead of pasting a newline the
    /// document does not have.
    pub soft_wrap: Option<String>,
    /// Column where the text of a list item starts, after its marker, or 0 for
    /// other lines. The leading spans fill exactly this many columns (not
    /// counting a blockquote bar), and `wrap_lines` indents continuation lines
    /// by as much.
    pub hang: usize,
    /// The lines of the source file this line shows, counted from 0. A paragraph
    /// is one line until it is wrapped, so it can span several. None for lines
    /// the renderer adds, such as table rules and the space between blocks.
    pub source: Option<Range<usize>>,
}

impl Line {
    pub fn empty() -> Self {
        Line {
            spans: vec![],
            meta: LineMeta::None,
            ..Default::default()
        }
    }

    pub fn display_width(&self) -> usize {
        self.spans
            .iter()
            .map(|s| UnicodeWidthStr::width(s.text.as_str()))
            .sum()
    }

    /// True for rows laid out on a grid, which only make sense unwrapped.
    pub fn is_grid(&self) -> bool {
        matches!(
            self.meta,
            LineMeta::Table | LineMeta::CodeContent { diagram: true, .. }
        )
    }

    /// Total number of characters across all spans.
    ///
    /// This is a character count, not a display width: wide characters (CJK,
    /// emoji) count once here but occupy two columns on screen.
    pub fn char_len(&self) -> usize {
        self.spans.iter().map(|s| s.text.chars().count()).sum()
    }

    /// The display column where the character at `offset` starts.
    pub fn col_at_char(&self, offset: usize) -> usize {
        let mut left = offset;
        let mut col = 0;
        for span in &self.spans {
            if let Some((i, _)) = span.text.char_indices().nth(left) {
                return col + UnicodeWidthStr::width(&span.text[..i]);
            }
            left -= span.text.chars().count();
            col += UnicodeWidthStr::width(span.text.as_str());
        }
        col
    }

    /// Maps a display column to a character offset in the line's concatenated text.
    ///
    /// Selection ranges are stored as character offsets (matching the units
    /// `apply_search_highlights` works in), while mouse events arrive as display
    /// columns, so the two need bridging. A column landing on either cell of a
    /// wide character resolves to that character's offset. Characters that take no
    /// cell of their own (combining marks, variation selectors, the tail of a
    /// joined emoji) never match; they stay attached to the preceding base
    /// character. Widths are measured on the text so far, as rendering does,
    /// because such a sequence is not as wide as its characters added up. Columns
    /// past the end of the line return the total character count, so dragging past
    /// end-of-line selects to end-of-line.
    pub fn char_offset_at_col(&self, col: usize) -> usize {
        let mut span_col = 0;
        let mut chars = 0;
        for span in &self.spans {
            let mut width = 0;
            let mut base = chars;
            for (i, ch) in span.text.char_indices() {
                if UnicodeWidthChar::width(ch).unwrap_or(0) > 0 {
                    base = chars;
                }
                width = UnicodeWidthStr::width(&span.text[..i + ch.len_utf8()]);
                if col < span_col + width {
                    return base;
                }
                chars += 1;
            }
            span_col += width;
        }
        chars
    }
}

/// Raw code block content for clipboard copy
#[allow(dead_code)]
pub struct CodeBlockContent {
    pub language: String,
    pub content: String,
}

/// A label in the document, such as `TODO:`, and the text after it.
#[derive(Clone, Debug, PartialEq)]
pub struct Reminder {
    /// Index of the label in the `LabelSet` the document was rendered with.
    pub label: u8,
    /// The text up to the next label or the end of the paragraph, list item,
    /// definition or table cell.
    pub text: String,
}

/// Metadata returned alongside rendered lines
#[derive(Default)]
pub struct DocumentInfo {
    pub code_blocks: Vec<CodeBlockContent>,
    /// The labels in the order of the source. Their spans refer to them with
    /// `Style::label`.
    pub reminders: Vec<Reminder>,
}

/// What to do with tables and diagrams that are wider than the display.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Overflow {
    /// Squeeze or clip them, for output that can't be scrolled.
    Fit,
    /// Keep them wide, for the viewer to scroll sideways.
    Scroll,
}

pub fn wrap_lines(lines: &[Line], width: usize) -> Vec<Line> {
    wrap_lines_with(lines, width, Overflow::Fit)
}

pub fn wrap_lines_with(lines: &[Line], width: usize, overflow: Overflow) -> Vec<Line> {
    if width == 0 {
        return lines.to_vec();
    }
    let mut result: Vec<Line> = Vec::new();
    for line in lines {
        let first = result.len();
        if line.spans.is_empty()
            || line.display_width() <= width
            || (overflow == Overflow::Scroll && line.is_grid())
        {
            result.push(line.clone());
        } else if matches!(line.meta, LineMeta::CodeContent { diagram: true, .. }) {
            result.push(Line {
                spans: slice_columns(&line.spans, 0, width),
                meta: line.meta.clone(),
                ..Default::default()
            });
        } else if line
            .spans
            .first()
            .is_some_and(|s| s.text == BLOCKQUOTE_PREFIX || s.text == BLOCKQUOTE_PREFIX_TRIMMED)
        {
            // Strip the blockquote prefix span, wrap at reduced width,
            // then re-add the prefix to all wrapped lines.
            let prefix_span = line.spans[0].clone();
            let prefix_width = UnicodeWidthStr::width(BLOCKQUOTE_PREFIX);
            let inner_width = width.saturating_sub(prefix_width);
            if inner_width == 0 {
                result.push(line.clone());
                continue;
            }
            let content_line = Line {
                spans: line.spans.iter().skip(1).cloned().collect(),
                meta: LineMeta::None,
                hang: line.hang,
                ..Default::default()
            };
            let wrapped = wrap_hanging(&content_line, inner_width);
            let prefix_span = StyledSpan {
                text: BLOCKQUOTE_PREFIX.to_string(),
                style: prefix_span.style,
            };
            for mut w in wrapped {
                w.spans.insert(0, prefix_span.clone());
                w.meta = line.meta.clone();
                result.push(w);
            }
        } else {
            let mut wrapped = wrap_hanging(line, width);
            // Propagate metadata to all wrapped lines for clickable types
            // (ListItem, Heading) so click-to-copy works on continuation lines.
            // Other types only propagate to the first line.
            let propagate_all = matches!(
                line.meta,
                LineMeta::ListItem { .. } | LineMeta::TaskItem { .. } | LineMeta::Heading { .. }
            );
            if propagate_all {
                for w in &mut wrapped {
                    w.meta = line.meta.clone();
                }
            } else if let Some(first) = wrapped.first_mut() {
                first.meta = line.meta.clone();
            }
            result.extend(wrapped);
        }
        for piece in &mut result[first..] {
            piece.source = line.source.clone();
        }
    }
    result
}

/// The part of `spans` in the display columns from `start` up to `start + width`.
///
/// A wide character cut by either edge leaves spaces, so that the rest stays in
/// its column.
pub fn slice_columns(spans: &[StyledSpan], start: usize, width: usize) -> Vec<StyledSpan> {
    let end = start + width;
    let mut out = Vec::new();
    let mut col = 0;
    for span in spans {
        let span_start = col;
        col += UnicodeWidthStr::width(span.text.as_str());
        if span_start >= start && col <= end {
            out.push(span.clone());
            continue;
        }
        if col <= start || span_start >= end {
            continue;
        }

        // Characters with the columns they take. Those without a cell of their
        // own belong to the one before. Widths are measured on the text so far,
        // as a joined emoji is not as wide as its characters added up.
        let mut cells: Vec<(usize, usize, &str)> = Vec::new();
        let mut from = 0;
        let mut cell_start = span_start;
        let mut cell_end = span_start;
        for (i, ch) in span.text.char_indices() {
            let next = i + ch.len_utf8();
            let char_end = span_start + UnicodeWidthStr::width(&span.text[..next]);
            let starts_cell =
                UnicodeWidthChar::width(ch).unwrap_or(0) > 0 && char_end > cell_end && i > from;
            if starts_cell {
                cells.push((cell_start, cell_end, &span.text[from..i]));
                from = i;
                cell_start = cell_end;
            }
            cell_end = char_end;
        }
        cells.push((cell_start, cell_end, &span.text[from..]));

        let mut text = String::new();
        for (cell_start, cell_end, cell) in cells {
            if cell_start >= start && cell_end <= end {
                text.push_str(cell);
            } else {
                let visible = cell_end.min(end).saturating_sub(cell_start.max(start));
                text.push_str(&" ".repeat(visible));
            }
        }
        out.push(StyledSpan {
            text,
            style: span.style.clone(),
        });
    }
    out
}

/// Word-wrap `line`, keeping continuation lines aligned with the text after the
/// list marker instead of the marker itself.
fn wrap_hanging(line: &Line, width: usize) -> Vec<Line> {
    if line.hang == 0 {
        return word_wrap(line, width);
    }
    // Deep nesting on a narrow terminal: aligning would squeeze the text into a
    // sliver, so give it the full width and drop any indentation.
    if line.hang > width / 2 {
        let flat = Line {
            spans: line
                .spans
                .iter()
                .skip_while(|s| s.style.decoration)
                .cloned()
                .collect(),
            ..Default::default()
        };
        return word_wrap(&flat, width);
    }

    let mut col = 0;
    let marker_len = line
        .spans
        .iter()
        .take_while(|s| {
            let in_marker = col < line.hang;
            col += UnicodeWidthStr::width(s.text.as_str());
            in_marker
        })
        .count();
    let (marker, content) = line.spans.split_at(marker_len);
    let content = Line {
        spans: content.to_vec(),
        ..Default::default()
    };
    let mut wrapped = word_wrap(&content, width - line.hang);
    for (i, w) in wrapped.iter_mut().enumerate() {
        if i == 0 {
            w.spans.splice(0..0, marker.iter().cloned());
        } else {
            w.spans.insert(0, StyledSpan::indent(line.hang));
        }
    }
    wrapped
}

fn word_wrap(line: &Line, width: usize) -> Vec<Line> {
    let mut segments: Vec<StyledSpan> = Vec::new();
    for span in &line.spans {
        if span.text.is_empty() {
            // A zero-width span draws nothing but still carries its style, and
            // `decoration` is part of that style. A blank line inside a code
            // block is marked as content by exactly such a span; dropping it
            // here would leave the row entirely frame, so a copied selection
            // would swallow the blank line instead of preserving it.
            segments.push(span.clone());
            continue;
        }
        let mut chars = span.text.chars().peekable();
        while chars.peek().is_some() {
            let is_ws = chars.peek().unwrap().is_whitespace();
            let mut text = String::new();
            while let Some(&ch) = chars.peek() {
                if ch.is_whitespace() != is_ws {
                    break;
                }
                text.push(ch);
                chars.next();
            }
            segments.push(StyledSpan {
                text,
                style: span.style.clone(),
            });
        }
    }

    let mut lines = Vec::new();
    let mut current: Vec<StyledSpan> = Vec::new();
    let mut col: usize = 0;
    // `soft_wrap` of the line being built: None for the first, then the content
    // whitespace dropped at the break before it. Dropped frame padding is not
    // content, so it is not recorded.
    let mut gap: Option<String> = None;

    for seg in &segments {
        let seg_width = UnicodeWidthStr::width(seg.text.as_str());
        let is_ws = seg
            .text
            .chars()
            .next()
            .map(|c| c.is_whitespace())
            .unwrap_or(false);

        if !is_ws && col + seg_width > width && col > 0 {
            // An empty span is a content marker, not whitespace: keep it.
            let dropped = current
                .last()
                .is_some_and(|l| !l.text.is_empty() && l.text.chars().all(char::is_whitespace))
                .then(|| current.pop())
                .flatten();
            lines.push(Line {
                spans: std::mem::take(&mut current),
                meta: LineMeta::None,
                soft_wrap: gap.take(),
                ..Default::default()
            });
            gap = Some(
                dropped
                    .filter(|d| !d.style.decoration)
                    .map(|d| d.text)
                    .unwrap_or_default(),
            );
            col = 0;
        }

        if col == 0 && is_ws && !lines.is_empty() {
            if !seg.style.decoration
                && let Some(gap) = gap.as_mut()
            {
                gap.push_str(&seg.text);
            }
            continue;
        }

        if !is_ws && seg_width > width && col == 0 {
            let chars: Vec<char> = seg.text.chars().collect();
            let mut i = 0;
            while i < chars.len() {
                let mut chunk = String::new();
                let mut chunk_w = 0;
                while i < chars.len() {
                    let cw = unicode_width::UnicodeWidthChar::width(chars[i]).unwrap_or(0);
                    if chunk_w + cw > width && chunk_w > 0 {
                        break;
                    }
                    chunk.push(chars[i]);
                    chunk_w += cw;
                    i += 1;
                }
                col += chunk_w;
                current.push(StyledSpan {
                    text: chunk,
                    style: seg.style.clone(),
                });
                if col >= width && i < chars.len() {
                    lines.push(Line {
                        spans: std::mem::take(&mut current),
                        meta: LineMeta::None,
                        soft_wrap: gap.take(),
                        ..Default::default()
                    });
                    gap = Some(String::new());
                    col = 0;
                }
            }
            continue;
        }

        col += seg_width;
        current.push(StyledSpan {
            text: seg.text.clone(),
            style: seg.style.clone(),
        });
    }

    if !current.is_empty() {
        lines.push(Line {
            spans: current,
            meta: LineMeta::None,
            soft_wrap: gap.take(),
            ..Default::default()
        });
    }

    if lines.is_empty() {
        lines.push(Line::empty());
    }

    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_wrapped_piece_keeps_the_source() {
        let bar = StyledSpan {
            text: BLOCKQUOTE_PREFIX.to_string(),
            style: Style::frame(),
        };
        let text = plain_line("some words that need wrapping").spans;
        for (spans, meta, hang) in [
            (text.clone(), LineMeta::None, 0),
            (
                [vec![StyledSpan::indent(2)], text.clone()].concat(),
                LineMeta::ListItem { list_id: 1 },
                2,
            ),
            ([vec![bar], text.clone()].concat(), LineMeta::None, 0),
            (
                text,
                LineMeta::CodeContent {
                    block_id: 0,
                    diagram: true,
                },
                0,
            ),
        ] {
            let line = Line {
                spans,
                meta,
                hang,
                source: Some(3..5),
                ..Default::default()
            };
            let wrapped = wrap_lines(&[line], 12);
            assert!(wrapped.len() > 1 || wrapped[0].is_grid());
            assert!(wrapped.iter().all(|l| l.source == Some(3..5)));
        }
    }

    /// Helper: build a single-span Line with the given text.
    fn plain_line(text: &str) -> Line {
        Line {
            spans: vec![StyledSpan {
                text: text.to_string(),
                style: Style::default(),
            }],
            meta: LineMeta::None,
            ..Default::default()
        }
    }

    fn line_text(line: &Line) -> String {
        line.spans.iter().map(|s| s.text.as_str()).collect()
    }

    // ── wrap_lines basic behaviour ──────────────────────────────────────────

    #[test]
    fn short_line_passes_through_unchanged() {
        let lines = vec![plain_line("hello")];
        let wrapped = wrap_lines(&lines, 80);
        assert_eq!(wrapped.len(), 1);
        assert_eq!(line_text(&wrapped[0]), "hello");
    }

    #[test]
    fn wrapping_preserves_zero_width_spans() {
        // A zero-width span draws nothing but carries its style, and callers use
        // that style to mark a row as content. Dropping it during wrapping would
        // turn a blank code line into a row of pure frame.
        let marker = StyledSpan {
            text: String::new(),
            style: Style {
                decoration: false,
                ..Default::default()
            },
        };
        let line = Line {
            spans: vec![
                StyledSpan {
                    text: "  │ ".to_string(),
                    style: Style::frame(),
                },
                marker,
                StyledSpan {
                    text: format!("{} │", " ".repeat(40)),
                    style: Style::frame(),
                },
            ],
            meta: LineMeta::None,
            ..Default::default()
        };
        assert!(
            line.display_width() > 20,
            "fixture must exceed the wrap width so word_wrap actually runs"
        );
        let wrapped = wrap_lines(&[line], 20);
        assert!(
            wrapped
                .iter()
                .flat_map(|l| &l.spans)
                .any(|s| s.text.is_empty() && !s.style.decoration),
            "the zero-width content marker was dropped by wrapping"
        );
    }

    #[test]
    fn empty_line_passes_through() {
        let lines = vec![Line::empty()];
        let wrapped = wrap_lines(&lines, 80);
        assert_eq!(wrapped.len(), 1);
        assert!(wrapped[0].spans.is_empty());
    }

    #[test]
    fn zero_width_returns_input_unchanged() {
        let lines = vec![plain_line("hello world")];
        let wrapped = wrap_lines(&lines, 0);
        assert_eq!(wrapped.len(), 1);
        assert_eq!(line_text(&wrapped[0]), "hello world");
    }

    #[test]
    fn wraps_at_word_boundary() {
        let lines = vec![plain_line("hello world")];
        let wrapped = wrap_lines(&lines, 6);
        assert_eq!(wrapped.len(), 2);
        assert_eq!(line_text(&wrapped[0]).trim(), "hello");
        assert_eq!(line_text(&wrapped[1]).trim(), "world");
    }

    #[test]
    fn long_word_force_broken() {
        let lines = vec![plain_line("abcdefghij")];
        let wrapped = wrap_lines(&lines, 4);
        assert!(wrapped.len() >= 3);
        // Each wrapped line should be at most 4 chars
        for line in &wrapped {
            assert!(line.display_width() <= 4);
        }
        // All characters preserved
        let all: String = wrapped.iter().map(line_text).collect();
        assert_eq!(all, "abcdefghij");
    }

    #[test]
    fn heading_meta_propagated_to_all_wrapped_lines() {
        let mut line = plain_line("hello world foo bar");
        line.meta = LineMeta::Heading {
            level: 2,
            text: "heading".to_string(),
        };
        let wrapped = wrap_lines(&[line], 10);
        assert!(wrapped.len() >= 2);
        for l in &wrapped {
            assert!(
                matches!(l.meta, LineMeta::Heading { level: 2, .. }),
                "all wrapped lines of a heading should carry the Heading meta"
            );
        }
    }

    #[test]
    fn list_item_meta_propagated_to_all_wrapped_lines() {
        let mut line = plain_line("this is a long list item that wraps");
        line.meta = LineMeta::ListItem { list_id: 42 };
        let wrapped = wrap_lines(&[line], 10);
        assert!(wrapped.len() >= 2);
        for l in &wrapped {
            assert!(
                matches!(l.meta, LineMeta::ListItem { list_id: 42 }),
                "all wrapped lines of a list item should carry the ListItem meta"
            );
        }
    }

    #[test]
    fn code_meta_propagated_to_first_wrapped_line_only() {
        let mut line = plain_line("some very long code line content here");
        line.meta = LineMeta::CodeContent {
            block_id: 5,
            diagram: false,
        };
        let wrapped = wrap_lines(&[line], 10);
        assert!(wrapped.len() >= 2);
        assert!(matches!(
            wrapped[0].meta,
            LineMeta::CodeContent { block_id: 5, .. }
        ));
        for l in &wrapped[1..] {
            assert!(matches!(l.meta, LineMeta::None));
        }
    }

    #[test]
    fn diagram_row_is_clipped_rather_than_wrapped() {
        let mut line = plain_line("┌────────┐ and a tail that does not fit");
        line.meta = LineMeta::CodeContent {
            block_id: 1,
            diagram: true,
        };
        let wrapped = wrap_lines(&[line], 10);
        assert_eq!(wrapped.len(), 1, "a diagram row must stay on one row");
        assert_eq!(line_text(&wrapped[0]), "┌────────┐");
    }

    #[test]
    fn clipped_diagram_row_keeps_its_meta() {
        let mut line = plain_line("┌────────┐ and a tail that does not fit");
        line.meta = LineMeta::CodeContent {
            block_id: 7,
            diagram: true,
        };
        let wrapped = wrap_lines(&[line], 10);
        assert!(matches!(
            wrapped[0].meta,
            LineMeta::CodeContent {
                block_id: 7,
                diagram: true
            }
        ));
    }

    #[test]
    fn diagram_row_that_fits_is_untouched() {
        let mut line = plain_line("┌──────┐");
        line.meta = LineMeta::CodeContent {
            block_id: 1,
            diagram: true,
        };
        let wrapped = wrap_lines(&[line], 40);
        assert_eq!(wrapped.len(), 1);
        assert_eq!(line_text(&wrapped[0]), "┌──────┐");
    }

    #[test]
    fn grid_rows_stay_wide_when_they_can_scroll() {
        for meta in [
            LineMeta::Table,
            LineMeta::CodeContent {
                block_id: 1,
                diagram: true,
            },
        ] {
            let mut line = plain_line("│ a cell │ and another │");
            line.meta = meta;
            let wrapped = wrap_lines_with(&[line, plain_line("aaa bbb")], 5, Overflow::Scroll);
            let text: Vec<String> = wrapped.iter().map(line_text).collect();
            assert_eq!(text, ["│ a cell │ and another │", "aaa", "bbb"]);
        }
    }

    #[test]
    fn slice_columns_keeps_every_column_in_place() {
        // Wide characters, a combining mark, a joined emoji and a flag
        let spans = [
            "ab",
            "",
            "日本",
            "e\u{301}x",
            "\u{1f469}\u{200d}\u{1f4bb}y",
            "\u{1f1e9}\u{1f1ea}",
        ]
        .map(|text| StyledSpan {
            text: text.to_string(),
            style: Style::default(),
        });
        let slice = |start, width| -> String {
            slice_columns(&spans, start, width)
                .iter()
                .map(|s| s.text.as_str())
                .collect()
        };
        assert_eq!(slice(1, 3), "b日");
        assert_eq!(slice(3, 4), " 本e\u{301}");
        assert_eq!(slice(0, 3), "ab ");
        assert_eq!(slice(7, 3), "x\u{1f469}\u{200d}\u{1f4bb}");
        assert_eq!(slice(20, 5), "");

        let total: usize = spans
            .iter()
            .map(|s| UnicodeWidthStr::width(s.text.as_str()))
            .sum();
        for start in 0..total {
            for width in 0..=total - start {
                let text = slice(start, width);
                assert_eq!(
                    UnicodeWidthStr::width(text.as_str()),
                    width,
                    "{start} {width} {text:?}"
                );
            }
        }
    }

    #[test]
    fn code_rows_still_wrap() {
        // Only diagrams are clipped. A code block is text, and its long lines
        // wrap as they always did.
        let mut line = plain_line("some very long code line content here");
        line.meta = LineMeta::CodeContent {
            block_id: 2,
            diagram: false,
        };
        let wrapped = wrap_lines(&[line], 10);
        assert!(wrapped.len() >= 2);
    }

    #[test]
    fn exact_width_line_not_wrapped() {
        let lines = vec![plain_line("12345")];
        let wrapped = wrap_lines(&lines, 5);
        assert_eq!(wrapped.len(), 1);
        assert_eq!(line_text(&wrapped[0]), "12345");
    }

    #[test]
    fn multiple_lines_wrapped_independently() {
        let lines = vec![plain_line("aaa bbb"), plain_line("ccc ddd")];
        let wrapped = wrap_lines(&lines, 4);
        assert!(
            wrapped.len() >= 4,
            "each input line should wrap into at least 2"
        );
        let texts: Vec<String> = wrapped
            .iter()
            .map(|l| line_text(l).trim().to_string())
            .collect();
        // "aaa" and "bbb" should appear before "ccc" and "ddd"
        let aaa_pos = texts
            .iter()
            .position(|t| t == "aaa")
            .expect("missing 'aaa'");
        let bbb_pos = texts
            .iter()
            .position(|t| t == "bbb")
            .expect("missing 'bbb'");
        let ccc_pos = texts
            .iter()
            .position(|t| t == "ccc")
            .expect("missing 'ccc'");
        let ddd_pos = texts
            .iter()
            .position(|t| t == "ddd")
            .expect("missing 'ddd'");
        assert!(aaa_pos < bbb_pos);
        assert!(bbb_pos < ccc_pos);
        assert!(ccc_pos < ddd_pos);
    }

    #[test]
    fn cjk_characters_count_as_double_width() {
        // Each CJK character is 2 columns wide; with width=6, at most 3 CJK chars fit per line
        let lines = vec![plain_line("你好世界测试")]; // 6 chars, 12 columns
        let wrapped = wrap_lines(&lines, 6);
        assert!(
            wrapped.len() >= 2,
            "CJK text should wrap based on display width, not char count"
        );
        for line in &wrapped {
            assert!(
                line.display_width() <= 6,
                "each line should be at most 6 columns, got {}",
                line.display_width()
            );
        }
        let all: String = wrapped.iter().map(line_text).collect();
        assert_eq!(all, "你好世界测试");
    }

    #[test]
    fn emoji_display_width_respected() {
        // Emoji are typically 2 columns wide
        let lines = vec![plain_line("🎉🎊🎈")]; // 3 emoji, 6 columns
        let wrapped = wrap_lines(&lines, 4);
        assert!(
            wrapped.len() >= 2,
            "emoji text should wrap based on display width"
        );
        for line in &wrapped {
            assert!(line.display_width() <= 4);
        }
        let all: String = wrapped.iter().map(line_text).collect();
        assert_eq!(all, "🎉🎊🎈");
    }

    #[test]
    fn multi_span_line_wraps_preserving_styles() {
        let bold_style = Style {
            bold: true,
            ..Style::default()
        };
        let line = Line {
            spans: vec![
                StyledSpan {
                    text: "bold ".to_string(),
                    style: bold_style.clone(),
                },
                StyledSpan {
                    text: "normal text here".to_string(),
                    style: Style::default(),
                },
            ],
            meta: LineMeta::None,
            ..Default::default()
        };
        // Width 10 should force a wrap within the second span
        let wrapped = wrap_lines(&[line], 10);
        assert!(wrapped.len() >= 2, "multi-span line should wrap");
        // First wrapped line should start with the bold span
        assert!(
            wrapped[0].spans[0].style.bold,
            "first span should preserve bold style"
        );
        // All text should be preserved across wrapped lines
        let all_text: String = wrapped.iter().map(line_text).collect();
        assert!(all_text.contains("bold"));
        assert!(all_text.contains("normal"));
        assert!(all_text.contains("text"));
        assert!(all_text.contains("here"));
    }

    #[test]
    fn blockquote_wrapping_preserves_prefix_on_all_lines() {
        let line = Line {
            spans: vec![
                StyledSpan {
                    text: BLOCKQUOTE_PREFIX.to_string(),
                    style: Style {
                        fg: Some(Color::Rgb {
                            r: 100,
                            g: 100,
                            b: 200,
                        }),
                        ..Default::default()
                    },
                },
                StyledSpan {
                    text: "this is a long blockquote that should wrap to multiple lines easily"
                        .to_string(),
                    style: Style {
                        italic: true,
                        ..Default::default()
                    },
                },
            ],
            meta: LineMeta::None,
            ..Default::default()
        };
        let wrapped = wrap_lines(&[line], 30);
        assert!(wrapped.len() >= 2, "blockquote should wrap");
        for l in &wrapped {
            assert_eq!(
                l.spans[0].text, BLOCKQUOTE_PREFIX,
                "all wrapped lines should start with prefix"
            );
            assert!(
                l.display_width() <= 30,
                "line too wide: {}",
                l.display_width()
            );
        }
    }

    #[test]
    fn blockquote_wrapping_preserves_structural_meta() {
        let line = Line {
            spans: vec![
                StyledSpan {
                    text: BLOCKQUOTE_PREFIX.to_string(),
                    style: Style {
                        fg: Some(Color::Rgb {
                            r: 100,
                            g: 100,
                            b: 200,
                        }),
                        ..Default::default()
                    },
                },
                StyledSpan {
                    text: "a heading inside a blockquote that is long enough to wrap around"
                        .to_string(),
                    style: Style::default(),
                },
            ],
            meta: LineMeta::Heading {
                level: 2,
                text: "a heading inside a blockquote that is long enough to wrap around"
                    .to_string(),
            },
            ..Default::default()
        };
        let wrapped = wrap_lines(&[line], 30);
        assert!(wrapped.len() >= 2, "blockquote heading should wrap");
        for l in &wrapped {
            assert_eq!(l.spans[0].text, BLOCKQUOTE_PREFIX);
            assert!(
                matches!(l.meta, LineMeta::Heading { .. }),
                "structural meta should be preserved on all wrapped lines"
            );
        }
    }

    #[test]
    fn blockquote_short_line_passes_through() {
        let line = Line {
            spans: vec![
                StyledSpan {
                    text: BLOCKQUOTE_PREFIX.to_string(),
                    style: Style {
                        fg: Some(Color::Rgb {
                            r: 100,
                            g: 100,
                            b: 200,
                        }),
                        ..Default::default()
                    },
                },
                StyledSpan {
                    text: "short".to_string(),
                    style: Style::default(),
                },
            ],
            meta: LineMeta::None,
            ..Default::default()
        };
        let wrapped = wrap_lines(&[line], 80);
        assert_eq!(wrapped.len(), 1);
    }

    #[test]
    fn char_offset_at_col_ascii_is_identity() {
        let line = plain_line("hello");
        for col in 0..5 {
            assert_eq!(line.char_offset_at_col(col), col);
        }
    }

    #[test]
    fn char_offset_at_col_past_end_returns_char_len() {
        let line = plain_line("hello");
        assert_eq!(line.char_offset_at_col(5), 5);
        assert_eq!(line.char_offset_at_col(99), 5);
    }

    #[test]
    fn char_offset_at_col_empty_line_is_zero() {
        assert_eq!(Line::empty().char_offset_at_col(0), 0);
        assert_eq!(Line::empty().char_offset_at_col(40), 0);
    }

    #[test]
    fn char_offset_at_col_wide_chars() {
        // "日本語" is 3 chars occupying 6 columns (2 each).
        let line = plain_line("日本語");
        assert_eq!(line.display_width(), 6);
        assert_eq!(line.char_len(), 3);
        // Both cells of each wide char resolve to that char's offset.
        assert_eq!(line.char_offset_at_col(0), 0);
        assert_eq!(line.char_offset_at_col(1), 0);
        assert_eq!(line.char_offset_at_col(2), 1);
        assert_eq!(line.char_offset_at_col(3), 1);
        assert_eq!(line.char_offset_at_col(4), 2);
        assert_eq!(line.char_offset_at_col(5), 2);
        assert_eq!(line.char_offset_at_col(6), 3);
    }

    #[test]
    fn char_offset_at_col_mixed_widths_within_one_span() {
        // "a日b" — 3 chars, 4 columns: a@0, 日@1-2, b@3
        let line = plain_line("a日b");
        assert_eq!(line.display_width(), 4);
        assert_eq!(line.char_offset_at_col(0), 0);
        assert_eq!(line.char_offset_at_col(1), 1);
        assert_eq!(line.char_offset_at_col(2), 1);
        assert_eq!(line.char_offset_at_col(3), 2);
    }

    #[test]
    fn char_offset_at_col_spans_multiple_spans() {
        let line = Line {
            spans: vec![
                StyledSpan {
                    text: "ab".to_string(),
                    style: Style::default(),
                },
                StyledSpan {
                    text: "日".to_string(),
                    style: Style::default(),
                },
                StyledSpan {
                    text: "cd".to_string(),
                    style: Style::default(),
                },
            ],
            meta: LineMeta::None,
            ..Default::default()
        };
        assert_eq!(line.char_len(), 5);
        assert_eq!(line.display_width(), 6);
        assert_eq!(line.char_offset_at_col(1), 1); // 'b'
        assert_eq!(line.char_offset_at_col(2), 2); // 日, first cell
        assert_eq!(line.char_offset_at_col(3), 2); // 日, second cell
        assert_eq!(line.char_offset_at_col(4), 3); // 'c'
        assert_eq!(line.char_offset_at_col(5), 4); // 'd'
    }

    #[test]
    fn char_offset_at_col_matches_rendered_emoji_width() {
        // Sequences are narrower or wider than the sum of their characters:
        // a variation selector widens its base, a joiner merges two emoji.
        for (text, next) in [("⚠\u{fe0f}x", 2), ("👩\u{200d}💻x", 3)] {
            let line = plain_line(text);
            assert_eq!(line.display_width(), 3, "{text}");
            assert_eq!(line.char_offset_at_col(0), 0, "{text}");
            assert_eq!(line.char_offset_at_col(1), 0, "{text}");
            assert_eq!(line.char_offset_at_col(2), next, "{text}");
        }
    }

    #[test]
    fn char_offset_at_col_zero_width_marks_stay_with_base_char() {
        // "e" + combining acute accent: 2 chars, 1 column.
        let line = plain_line("e\u{0301}x");
        assert_eq!(line.char_len(), 3);
        assert_eq!(line.display_width(), 2);
        // Column 0 resolves to the base 'e', not the combining mark.
        assert_eq!(line.char_offset_at_col(0), 0);
        // Column 1 is 'x', which is char offset 2 (past the mark).
        assert_eq!(line.char_offset_at_col(1), 2);
    }
}
