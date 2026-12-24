use crossterm::style::Color;
use pulldown_cmark::{
    Alignment, CodeBlockKind, Event, HeadingLevel, MetadataBlockKind, Options, Parser, Tag, TagEnd,
};
use std::ops::Range;
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Style as SynStyle, ThemeSet};
use syntect::parsing::SyntaxSet;
use syntect::util::LinesWithEndings;
use unicode_width::UnicodeWidthStr;

use crate::ansi::{self, Sgr};
use crate::definition;
use crate::diagram;
use crate::highlight::{self, Marker};
use crate::label::{self, LabelSet, Mark};
use crate::style::{
    BLOCKQUOTE_PREFIX, BLOCKQUOTE_PREFIX_TRIMMED, CodeBlockContent, DocumentInfo, Line, LineMeta,
    Overflow, Reminder, Style, StyledSpan,
};
use crate::theme::Theme;

struct Renderer<'a> {
    theme: &'a Theme,
    lines: Vec<Line>,
    current_spans: Vec<StyledSpan>,
    width: usize,
    line_numbers: bool,
    overflow: Overflow,

    // Inline style state
    bold: bool,
    italic: bool,
    strikethrough: bool,
    /// Number of `==highlight==` spans we are inside of; they can nest
    highlight_depth: usize,
    /// Highlight delimiters not reached yet, in source order
    highlight_markers: std::iter::Peekable<std::vec::IntoIter<Marker>>,
    labels: &'a LabelSet,
    /// Labels not reached yet, in source order
    label_marks: std::iter::Peekable<std::vec::IntoIter<Mark>>,
    /// The label the text being added is part of, as its index in `reminders`
    label: Option<usize>,
    reminders: Vec<Reminder>,
    /// Whether text still belongs to the last of the reminders
    reminder_open: bool,
    /// Where the source had ANSI escape sequences, and the ones not reached yet
    ansi_changes: &'a [ansi::Change],
    ansi_pending: &'a [ansi::Change],
    /// Colors and attributes set by the escape sequences so far
    ansi: Sgr,

    // Block state
    heading_level: Option<HeadingLevel>,
    heading_text: String,
    in_blockquote: bool,
    in_code_block: bool,
    code_block_fenced: bool,
    code_block_lang: String,
    code_block_content: String,
    /// Offsets in `code_block_content` where the escape sequences change style
    code_block_ansi: Vec<(usize, Sgr)>,
    code_block_id: usize,

    // List state
    list_stack: Vec<ListKind>,
    item_has_nested_list: bool,
    list_id: usize,
    /// Text column of each open list item or definition, innermost last
    item_hangs: Vec<usize>,
    /// The marker of the innermost item is in `current_spans`, not flushed yet
    item_marker_pending: bool,
    /// Number of list items and definitions open around the current blockquote
    blockquote_item_depth: usize,

    // Definition list state
    in_definition_term: bool,
    /// The next term is the first one of its list
    first_term: bool,
    /// Text column of each open definition and the number of lists around it,
    /// innermost last
    definitions: Vec<(usize, usize)>,

    // Task list state
    source: &'a str,
    /// Byte offset where each line of `source` starts
    line_starts: Vec<usize>,
    /// The source lines of what is in `current_spans`
    current_source: Option<Range<usize>>,
    current_task_checked: Option<bool>,
    current_task_bracket_pos: Option<usize>,

    // Table state
    in_table: bool,
    table_alignments: Vec<Alignment>,
    table_head: Vec<Vec<StyledSpan>>,
    table_rows: Vec<Vec<Vec<StyledSpan>>>,
    /// The source lines of the header and then of each row
    table_sources: Vec<Range<usize>>,
    table_cell_spans: Vec<StyledSpan>,
    in_table_head: bool,
    table_current_row: Vec<Vec<StyledSpan>>,

    // Link state
    in_link: bool,
    link_url: String,

    // Frontmatter state
    in_metadata: bool,
    metadata_content: String,

    // Image state
    in_image: bool,
    image_url: String,
    image_alt: String,

    // Document info
    code_blocks: Vec<CodeBlockContent>,

    // Syntect (shared reference)
    syntax_set: &'a SyntaxSet,
    theme_set: &'a ThemeSet,
}

#[derive(Clone)]
enum ListKind {
    Unordered,
    Ordered(u64),
}

impl<'a> Renderer<'a> {
    fn new(
        source: &'a str,
        width: usize,
        theme: &'a Theme,
        options: &'a RenderOptions,
        syntax_set: &'a SyntaxSet,
        theme_set: &'a ThemeSet,
    ) -> Self {
        Renderer {
            theme,
            lines: Vec::new(),
            current_spans: Vec::new(),
            width,
            line_numbers: options.line_numbers,
            overflow: options.overflow,
            bold: false,
            italic: false,
            strikethrough: false,
            highlight_depth: 0,
            highlight_markers: Vec::new().into_iter().peekable(),
            labels: &options.labels,
            label_marks: Vec::new().into_iter().peekable(),
            label: None,
            reminders: Vec::new(),
            reminder_open: false,
            ansi_changes: &[],
            ansi_pending: &[],
            ansi: Sgr::default(),
            heading_level: None,
            heading_text: String::new(),
            in_blockquote: false,
            in_code_block: false,
            code_block_fenced: false,
            code_block_lang: String::new(),
            code_block_content: String::new(),
            code_block_ansi: Vec::new(),
            code_block_id: 0,
            list_stack: Vec::new(),
            item_has_nested_list: false,
            list_id: 0,
            item_hangs: Vec::new(),
            item_marker_pending: false,
            blockquote_item_depth: 0,
            in_definition_term: false,
            first_term: false,
            definitions: Vec::new(),
            source,
            line_starts: std::iter::once(0)
                .chain(source.match_indices('\n').map(|(i, _)| i + 1))
                .collect(),
            current_source: None,
            current_task_checked: None,
            current_task_bracket_pos: None,
            in_table: false,
            table_alignments: Vec::new(),
            table_head: Vec::new(),
            table_rows: Vec::new(),
            table_sources: Vec::new(),
            table_cell_spans: Vec::new(),
            in_table_head: false,
            table_current_row: Vec::new(),
            in_link: false,
            link_url: String::new(),
            in_metadata: false,
            metadata_content: String::new(),
            in_image: false,
            image_url: String::new(),
            image_alt: String::new(),
            code_blocks: Vec::new(),
            syntax_set,
            theme_set,
        }
    }

    /// The source lines that the bytes in `range` are on, leaving out line
    /// breaks at the end. Taking out escape sequences keeps every line break,
    /// so these are also the lines of the file.
    fn source_lines(&self, range: &Range<usize>) -> Range<usize> {
        let line_at = |offset| self.line_starts.partition_point(|&start| start <= offset) - 1;
        let len = self.source[range.clone()].trim_end().len();
        let first = line_at(range.start);
        first..line_at(range.start + len.saturating_sub(1)) + 1
    }

    /// Adds to the source lines of the current line.
    fn extend_source(&mut self, range: &Range<usize>) {
        let lines = self.source_lines(range);
        self.current_source = Some(match self.current_source.take() {
            Some(current) => current.start.min(lines.start)..current.end.max(lines.end),
            None => lines,
        });
    }

    /// Sets the source lines of the frame and rows of the code block that was
    /// rendered to the lines from `first` on.
    fn set_code_source(&mut self, first: usize, range: &Range<usize>, fenced: bool) {
        let block = self.source_lines(range);
        for (row, line) in self.lines[first..].iter_mut().enumerate() {
            line.source = if line.is_grid() {
                Some(block.clone())
            } else {
                // The borders stand for the fences, if there are any
                (block.start + row)
                    .checked_sub(usize::from(!fenced))
                    .filter(|at| block.contains(at))
                    .map(|at| at..at + 1)
            };
        }
    }

    fn current_style(&self) -> Style {
        let mut style = Style {
            fg: Some(self.theme.fg),
            ..Default::default()
        };

        if let Some(level) = self.heading_level {
            style.bold = true;
            match level {
                HeadingLevel::H1 => {
                    style.fg = Some(self.theme.h1);
                }
                HeadingLevel::H2 => {
                    style.fg = Some(self.theme.h2);
                }
                HeadingLevel::H3 => {
                    style.fg = Some(self.theme.h3);
                }
                HeadingLevel::H4 => {
                    style.fg = Some(self.theme.h4);
                    style.bold = false;
                }
                HeadingLevel::H5 => {
                    style.fg = Some(self.theme.h5);
                    style.bold = false;
                }
                HeadingLevel::H6 => {
                    style.fg = Some(self.theme.h6);
                    style.bold = false;
                    style.dim = true;
                }
            }
        }

        if self.bold || self.in_definition_term {
            style.bold = true;
        }
        if self.italic {
            style.italic = true;
        }
        if self.strikethrough {
            style.strikethrough = true;
        }
        if self.in_blockquote {
            style.italic = true;
        }
        style.bg = self.highlight_bg();
        self.ansi.apply(&mut style, self.theme);

        style
    }

    /// Takes on the escape sequences the source had up to `offset`.
    fn advance_ansi(&mut self, offset: usize) {
        while let Some((change, rest)) = self.ansi_pending.split_first()
            && change.offset <= offset
        {
            self.ansi = change.sgr;
            self.ansi_pending = rest;
        }
    }

    /// Offset of the next escape sequences if they are before `end`.
    fn next_ansi_change(&self, end: usize) -> Option<usize> {
        let offset = self.ansi_pending.first()?.offset;
        (offset < end).then_some(offset)
    }

    /// Adds the text of a code block, noting where escape sequences style it.
    fn push_code_text(&mut self, text: &str, source_range: Range<usize>) {
        let base = self.code_block_content.len();
        fn note(at: usize, sgr: Sgr, noted: &mut Vec<(usize, Sgr)>) {
            if noted.last().map_or(Sgr::default(), |&(_, last)| last) != sgr {
                noted.push((at, sgr));
            }
        }
        note(base, self.ansi, &mut self.code_block_ansi);
        // Offsets in the text are offsets in the source only if the two match
        if self.source.get(source_range.clone()) == Some(text) {
            while let Some(offset) = self.next_ansi_change(source_range.end) {
                self.advance_ansi(offset);
                note(
                    base + offset.saturating_sub(source_range.start),
                    self.ansi,
                    &mut self.code_block_ansi,
                );
            }
        }
        self.code_block_content.push_str(text);
    }

    fn highlight_bg(&self) -> Option<Color> {
        (self.highlight_depth > 0).then_some(self.theme.highlight_bg)
    }

    /// Renders a frontmatter block, one source line per output line.
    ///
    /// This only styles: apart from the `-` of a YAML list element becoming a
    /// bullet, every emitted line reads exactly like its source, so a
    /// misjudged key costs a color and never corrupts a value.
    fn render_metadata(&mut self, kind: MetadataBlockKind, source_range: &Range<usize>) {
        let content = std::mem::take(&mut self.metadata_content);
        // Frontmatter is key/value data like JSON, so it shares those colors
        let key_style = Style {
            fg: Some(self.theme.json_key),
            bold: true,
            ..Default::default()
        };
        let value_style = Style {
            fg: Some(self.theme.json_string),
            ..Default::default()
        };
        let separator_style = Style {
            fg: Some(self.theme.overlay_muted),
            ..Default::default()
        };
        let bullet_style = Style {
            fg: Some(self.theme.bullet),
            ..Default::default()
        };

        // The content starts after the opening delimiter
        let first = self.source_lines(source_range).start + 1;
        for (at, raw) in (first..).zip(content.lines()) {
            self.current_source = Some(at..at + 1);
            let body = raw.trim_start();
            if body.is_empty() {
                // Not push_empty_line(), which would collapse runs of them
                self.lines.push(Line::empty());
                continue;
            }

            let indent = &raw[..raw.len() - body.len()];
            if !indent.is_empty() {
                self.push_span(indent, value_style.clone());
            }

            let entry = match kind {
                MetadataBlockKind::YamlStyle => {
                    // What follows a list marker may still be a `key: value` pair
                    let (rest, top_level) = match strip_yaml_list_marker(body) {
                        Some(item) => {
                            let rest = item.trim_start();
                            let padding = &item[..item.len() - rest.len()];
                            self.push_span(&format!("•{}", padding), bullet_style.clone());
                            (rest, false)
                        }
                        None => (body, indent.is_empty()),
                    };
                    split_yaml_entry(rest, top_level).ok_or(rest)
                }
                MetadataBlockKind::PlusesStyle => split_toml_entry(body).ok_or(body),
            };

            match entry {
                Ok((key, separator, value)) => {
                    self.push_span(key, key_style.clone());
                    self.push_span(separator, separator_style.clone());
                    if !value.is_empty() {
                        self.push_span(value, value_style.clone());
                    }
                }
                // Nothing follows the marker of an empty list element
                Err("") => {}
                Err(text) => self.push_span(text, value_style.clone()),
            }

            self.flush_line();
        }

        self.push_empty_line();
    }

    fn push_span(&mut self, text: &str, style: Style) {
        self.current_spans.push(StyledSpan {
            text: text.to_string(),
            style,
        });
    }

    fn flush_line(&mut self) {
        self.flush_line_with_meta(LineMeta::None);
    }

    fn flush_line_with_meta(&mut self, meta: LineMeta) {
        let source = self.current_source.take();
        if !self.current_spans.is_empty() {
            let mut spans = Vec::new();
            if self.in_blockquote {
                spans.push(StyledSpan {
                    text: BLOCKQUOTE_PREFIX.to_string(),
                    style: Style {
                        fg: Some(self.theme.blockquote_bar),
                        ..Style::frame()
                    },
                });
            }
            // Text after the first line of a list item (a hard break or another
            // paragraph) lines up with the text after the marker.
            let has_marker = std::mem::take(&mut self.item_marker_pending);
            let meta = match meta {
                LineMeta::None if self.in_item_text() => self.item_meta(has_marker),
                meta => meta,
            };
            let hang = match self.item_hangs.last() {
                Some(&hang) if has_marker => hang,
                _ => self.text_column(),
            };
            if hang > 0 && !has_marker {
                spans.push(StyledSpan::indent(hang));
            }
            spans.append(&mut self.current_spans);
            self.lines.push(Line {
                spans,
                meta,
                hang,
                source,
                ..Default::default()
            });
        }
    }

    /// Column where a line without a marker starts. A blockquote inside a list
    /// item has its own bar at the left margin instead of lining up with it.
    fn text_column(&self) -> usize {
        if self.in_blockquote && self.item_hangs.len() <= self.blockquote_item_depth {
            return 0;
        }
        self.item_hangs.last().copied().unwrap_or(0)
    }

    /// Whether the current line has the marker of an item and nothing else yet.
    fn only_marker_pending(&self) -> bool {
        let width: usize = self
            .current_spans
            .iter()
            .map(|s| UnicodeWidthStr::width(s.text.as_str()))
            .sum();
        self.item_marker_pending && self.item_hangs.last() == Some(&width)
    }

    /// Whether the current line has text of an item. Adds up the whole line, so
    /// call it only where a block starts, not for every event.
    fn has_item_text(&self) -> bool {
        !self.item_hangs.is_empty() && !self.only_marker_pending()
    }

    /// Whether the current line is text of a list item itself, not of a
    /// definition or blockquote inside it.
    fn in_item_text(&self) -> bool {
        let outer_lists = self.definitions.last().map_or(0, |&(_, lists)| lists);
        let in_inner_quote =
            self.in_blockquote && self.item_hangs.len() <= self.blockquote_item_depth;
        self.list_stack.len() > outer_lists && !in_inner_quote
    }

    /// The metadata for a line of the current list item. The checkbox of a task
    /// is on the line with the marker.
    fn item_meta(&mut self, has_marker: bool) -> LineMeta {
        let list_id = self.list_id;
        if has_marker && let Some(checked) = self.current_task_checked.take() {
            LineMeta::TaskItem {
                list_id,
                checked,
                bracket_offset: self.current_task_bracket_pos.take().unwrap_or(0),
            }
        } else {
            LineMeta::ListItem { list_id }
        }
    }

    fn push_empty_line(&mut self) {
        if let Some(last) = self.lines.last()
            && last.spans.is_empty()
        {
            return;
        }
        if self.in_blockquote {
            self.lines.push(Line {
                spans: vec![
                    StyledSpan {
                        text: BLOCKQUOTE_PREFIX_TRIMMED.to_string(),
                        style: Style {
                            fg: Some(self.theme.blockquote_bar),
                            ..Style::frame()
                        },
                    },
                    // Zero-width content, so a copy keeps the blank line instead
                    // of dropping the row as pure frame.
                    StyledSpan {
                        text: String::new(),
                        style: Style::default(),
                    },
                ],
                meta: LineMeta::None,
                ..Default::default()
            });
        } else {
            self.lines.push(Line::empty());
        }
    }

    fn emit_code_block(&mut self) {
        let lang = self.code_block_lang.trim().to_string();
        let code = std::mem::take(&mut self.code_block_content);
        let code_ansi = std::mem::take(&mut self.code_block_ansi);
        let mut overlay = ansi::Overlay::new(&code_ansi);
        let mut code_offset = 0;
        let code_bg = self.theme.code_bg;
        let border_fg = self.theme.code_border;
        let label_fg = self.theme.code_label;
        let block_id = self.code_block_id;
        self.code_block_id += 1;

        // Save raw content for clipboard copy
        self.code_blocks.push(CodeBlockContent {
            language: lang.clone(),
            content: code.clone(),
        });

        // Check for special diagram blocks
        let is_diagram = matches!(lang.as_str(), "mermaid" | "plantuml" | "dot" | "graphviz");

        // Try to render mermaid diagrams visually
        if lang == "mermaid"
            && let Some((diagram_rows, diagram_width)) = diagram::render_mermaid(&code, self.theme)
        {
            self.emit_diagram_block(block_id, &diagram_rows, diagram_width);
            return;
        }

        let syntax = if lang.is_empty() {
            self.syntax_set.find_syntax_plain_text()
        } else {
            self.syntax_set
                .find_syntax_by_token(&lang)
                .unwrap_or_else(|| self.syntax_set.find_syntax_plain_text())
        };

        let syntect_theme = self
            .theme_set
            .themes
            .get(self.theme.syntect_theme)
            .unwrap_or_else(|| &self.theme_set.themes["base16-ocean.dark"]);
        let mut highlighter = HighlightLines::new(syntax, syntect_theme);

        let code_lines: Vec<&str> = code.lines().collect();
        let line_num_width = if self.line_numbers {
            code_lines.len().to_string().len()
        } else {
            0
        };
        let max_line_len = code_lines
            .iter()
            .map(|l| UnicodeWidthStr::width(*l))
            .max()
            .unwrap_or(0);
        let content_width = (max_line_len
            + if self.line_numbers {
                line_num_width + 3
            } else {
                0
            })
        .max(40);
        let inner_width = content_width + 2;

        // Diagram label or language label
        let label = if is_diagram {
            format!(" {} (diagram) ", lang)
        } else if lang.is_empty() {
            String::new()
        } else {
            format!(" {} ", lang)
        };
        let label_len = UnicodeWidthStr::width(label.as_str());

        // Top border
        let dashes_after = inner_width.saturating_sub(1 + label_len);
        let mut top_spans = vec![StyledSpan {
            text: "  ╭─".to_string(),
            style: Style {
                fg: Some(border_fg),
                ..Style::frame()
            },
        }];
        if !label.is_empty() {
            top_spans.push(StyledSpan {
                text: label,
                style: Style {
                    fg: Some(label_fg),
                    ..Style::frame()
                },
            });
        }
        top_spans.push(StyledSpan {
            text: format!("{}╮", "─".repeat(dashes_after)),
            style: Style {
                fg: Some(border_fg),
                ..Style::frame()
            },
        });
        self.lines.push(Line {
            spans: top_spans,
            meta: LineMeta::CodeContent {
                block_id,
                diagram: false,
            },
            ..Default::default()
        });

        // Code lines
        for (line_num, line_str) in LinesWithEndings::from(&code).enumerate() {
            let mut spans = vec![
                StyledSpan {
                    text: "  │".to_string(),
                    style: Style {
                        fg: Some(border_fg),
                        ..Style::frame()
                    },
                },
                StyledSpan {
                    text: " ".to_string(),
                    style: Style {
                        bg: Some(code_bg),
                        ..Style::frame()
                    },
                },
            ];

            // Line numbers
            let mut char_count = 0;
            if self.line_numbers {
                let num_str = format!("{:>width$} │ ", line_num + 1, width = line_num_width);
                char_count += UnicodeWidthStr::width(num_str.as_str());
                spans.push(StyledSpan {
                    text: num_str,
                    style: Style {
                        fg: Some(self.theme.line_number),
                        bg: Some(code_bg),
                        ..Style::frame()
                    },
                });
            }

            let mut has_content = false;
            let ranges = match highlighter.highlight_line(line_str, self.syntax_set) {
                Ok(ranges) => ranges.into_iter().map(|(s, t)| (Some(s), t)).collect(),
                Err(_) => vec![(None, line_str)],
            };
            let mut range_offset = code_offset;
            code_offset += line_str.len();
            for (syn_style, text) in ranges {
                let mut base = syn_style.map(syntect_to_style).unwrap_or_default();
                base.bg = Some(code_bg);
                let trimmed = text.trim_end_matches('\n').trim_end_matches('\r');
                // Colors from escape sequences go over the syntax highlighting
                for (piece, sgr) in overlay.split(range_offset, trimmed) {
                    char_count += UnicodeWidthStr::width(piece);
                    let mut style = base.clone();
                    sgr.apply(&mut style, self.theme);
                    spans.push(StyledSpan {
                        text: piece.to_string(),
                        style,
                    });
                    has_content = true;
                }
                range_offset += text.len();
            }
            if !has_content {
                spans.push(empty_code_content(code_bg));
            }

            let padding = content_width.saturating_sub(char_count) + 1;
            spans.push(StyledSpan {
                text: " ".repeat(padding),
                style: Style {
                    bg: Some(code_bg),
                    ..Style::frame()
                },
            });
            spans.push(StyledSpan {
                text: "│".to_string(),
                style: Style {
                    fg: Some(border_fg),
                    ..Style::frame()
                },
            });

            self.lines.push(Line {
                spans,
                meta: LineMeta::CodeContent {
                    block_id,
                    diagram: false,
                },
                ..Default::default()
            });
        }

        // Bottom border
        self.lines.push(Line {
            spans: vec![StyledSpan {
                text: format!("  ╰{}╯", "─".repeat(inner_width)),
                style: Style {
                    fg: Some(border_fg),
                    ..Style::frame()
                },
            }],
            meta: LineMeta::CodeContent {
                block_id,
                diagram: false,
            },
            ..Default::default()
        });
    }

    fn emit_diagram_block(
        &mut self,
        block_id: usize,
        diagram_rows: &[Vec<StyledSpan>],
        diagram_width: usize,
    ) {
        let border_fg = self.theme.code_border;
        let label_fg = self.theme.code_label;
        let code_bg = self.theme.code_bg;

        let content_width = diagram_width.max(40);
        let inner_width = content_width + 2;

        // Top border with label
        let label = " mermaid (diagram) ";
        let label_len = UnicodeWidthStr::width(label);
        let dashes_after = inner_width.saturating_sub(1 + label_len);
        self.lines.push(Line {
            spans: vec![
                StyledSpan {
                    text: "  ╭─".to_string(),
                    style: Style {
                        fg: Some(border_fg),
                        ..Style::frame()
                    },
                },
                StyledSpan {
                    text: label.to_string(),
                    style: Style {
                        fg: Some(label_fg),
                        ..Style::frame()
                    },
                },
                StyledSpan {
                    text: format!("{}╮", "─".repeat(dashes_after)),
                    style: Style {
                        fg: Some(border_fg),
                        ..Style::frame()
                    },
                },
            ],
            meta: LineMeta::CodeContent {
                block_id,
                diagram: true,
            },
            ..Default::default()
        });

        // Diagram content rows
        for row_spans in diagram_rows {
            let mut spans = vec![
                StyledSpan {
                    text: "  │".to_string(),
                    style: Style {
                        fg: Some(border_fg),
                        ..Style::frame()
                    },
                },
                StyledSpan {
                    text: " ".to_string(),
                    style: Style {
                        bg: Some(code_bg),
                        ..Style::frame()
                    },
                },
            ];

            let row_width: usize = row_spans
                .iter()
                .map(|s| UnicodeWidthStr::width(s.text.as_str()))
                .sum();
            if row_spans.is_empty() {
                spans.push(empty_code_content(code_bg));
            } else {
                spans.extend(row_spans.iter().cloned());
            }

            let padding = content_width.saturating_sub(row_width) + 1;
            spans.push(StyledSpan {
                text: " ".repeat(padding),
                style: Style {
                    bg: Some(code_bg),
                    ..Style::frame()
                },
            });
            spans.push(StyledSpan {
                text: "│".to_string(),
                style: Style {
                    fg: Some(border_fg),
                    ..Style::frame()
                },
            });

            self.lines.push(Line {
                spans,
                meta: LineMeta::CodeContent {
                    block_id,
                    diagram: true,
                },
                ..Default::default()
            });
        }

        // Bottom border
        self.lines.push(Line {
            spans: vec![StyledSpan {
                text: format!("  ╰{}╯", "─".repeat(inner_width)),
                style: Style {
                    fg: Some(border_fg),
                    ..Style::frame()
                },
            }],
            meta: LineMeta::CodeContent {
                block_id,
                diagram: true,
            },
            ..Default::default()
        });
    }

    fn emit_table(&mut self) {
        const MIN_COLUMN_WIDTH: usize = 3;

        let border_fg = self.theme.table_border;
        let header_fg = self.theme.table_header;

        let all_rows: Vec<&Vec<Vec<StyledSpan>>> = std::iter::once(&self.table_head)
            .chain(self.table_rows.iter())
            .collect();

        let num_cols = self.table_alignments.len();
        if num_cols == 0 {
            return;
        }

        let mut col_widths = vec![MIN_COLUMN_WIDTH; num_cols];
        for row in &all_rows {
            for (i, cell) in row.iter().enumerate() {
                if i < num_cols {
                    let w: usize = cell
                        .iter()
                        .map(|s| UnicodeWidthStr::width(s.text.as_str()))
                        .sum();
                    col_widths[i] = col_widths[i].max(w);
                }
            }
        }

        let overhead = 3 + 3 * num_cols;
        let total_natural: usize = col_widths.iter().sum();
        let available = self.width.saturating_sub(overhead);

        if self.overflow == Overflow::Scroll {
            col_widths = scrolling_column_widths(&col_widths, self.width);
        } else if available > 0 && total_natural > available {
            let available = available.max(MIN_COLUMN_WIDTH * num_cols);
            let fair_share = available / num_cols;
            let mut fixed_width = 0usize;
            let flex_natural: usize = col_widths.iter().filter(|&&w| w > fair_share).sum();

            for &w in col_widths.iter() {
                if w <= fair_share {
                    fixed_width += w;
                }
            }

            let flex_available = available.saturating_sub(fixed_width);
            let mut remaining = flex_available;
            let mut flex_remaining = col_widths.iter().filter(|&&w| w > fair_share).count();

            for w in col_widths.iter_mut() {
                if *w > fair_share {
                    flex_remaining -= 1;
                    if flex_remaining == 0 {
                        *w = remaining;
                    } else if let Some(share) = (*w * flex_available).checked_div(flex_natural) {
                        // Reserve enough room for the remaining columns' minimum widths.
                        let max_width = remaining - MIN_COLUMN_WIDTH * flex_remaining;
                        let share = share.clamp(MIN_COLUMN_WIDTH, max_width);
                        *w = share;
                        remaining -= share;
                    }
                }
            }
        }

        // Frame, not content: the rules and column separators are stripped from
        // copied text. Cell padding deliberately stays content so a pasted table
        // keeps its column alignment instead of collapsing to "ab".
        let border_style = Style {
            fg: Some(border_fg),
            ..Style::frame()
        };

        let make_rule = |left: &str, mid: &str, right: &str, widths: &[usize]| -> Line {
            let mut s = format!("  {}", left);
            for (i, &w) in widths.iter().enumerate() {
                s.push_str(&"─".repeat(w + 2));
                if i + 1 < widths.len() {
                    s.push_str(mid);
                }
            }
            s.push_str(right);
            Line {
                spans: vec![StyledSpan {
                    text: s,
                    style: border_style.clone(),
                }],
                meta: LineMeta::Table,
                ..Default::default()
            }
        };

        self.lines.push(make_rule("╭", "┬", "╮", &col_widths));

        for (row_idx, row) in all_rows.iter().enumerate() {
            let is_header = row_idx == 0;

            let wrapped_cells: Vec<Vec<Vec<StyledSpan>>> = row
                .iter()
                .enumerate()
                .map(|(col_idx, cell)| {
                    let cw = col_widths.get(col_idx).copied().unwrap_or(MIN_COLUMN_WIDTH);
                    wrap_cell(cell, cw)
                })
                .collect();

            let num_visual_lines = wrapped_cells.iter().map(|c| c.len()).max().unwrap_or(1);

            for vline in 0..num_visual_lines {
                let mut spans = Vec::new();
                spans.push(StyledSpan {
                    text: "  │".to_string(),
                    style: border_style.clone(),
                });

                for (col_idx, &cw) in col_widths.iter().enumerate() {
                    let cell_lines = wrapped_cells.get(col_idx);
                    let cell_line = cell_lines.and_then(|cl| cl.get(vline));

                    let alignment = self
                        .table_alignments
                        .get(col_idx)
                        .unwrap_or(&Alignment::None);

                    if let Some(spans_in_line) = cell_line {
                        let content_width: usize = spans_in_line
                            .iter()
                            .map(|s| UnicodeWidthStr::width(s.text.as_str()))
                            .sum();
                        let pad = cw.saturating_sub(content_width);

                        let (pad_left, pad_right) = match alignment {
                            Alignment::Center => (pad / 2, pad - pad / 2),
                            Alignment::Right => (pad, 0),
                            _ => (0, pad),
                        };

                        spans.push(StyledSpan {
                            text: format!(" {}", " ".repeat(pad_left)),
                            style: Style::default(),
                        });

                        for span in spans_in_line {
                            let mut style = span.style.clone();
                            if is_header {
                                style.bold = true;
                                // A label has a background to stay readable on
                                if style.label.is_none() {
                                    style.fg = Some(header_fg);
                                }
                            }
                            spans.push(StyledSpan {
                                text: span.text.clone(),
                                style,
                            });
                        }

                        spans.push(StyledSpan {
                            text: format!("{} ", " ".repeat(pad_right)),
                            style: Style::default(),
                        });
                    } else {
                        spans.push(StyledSpan {
                            text: format!(" {} ", " ".repeat(cw)),
                            style: Style::default(),
                        });
                    }

                    spans.push(StyledSpan {
                        text: "│".to_string(),
                        style: border_style.clone(),
                    });
                }
                self.lines.push(Line {
                    spans,
                    meta: LineMeta::Table,
                    source: self.table_sources.get(row_idx).cloned(),
                    ..Default::default()
                });
            }

            if row_idx + 1 < all_rows.len() {
                self.lines.push(make_rule("├", "┼", "┤", &col_widths));
            }
        }

        self.lines.push(make_rule("╰", "┴", "╯", &col_widths));
    }

    /// Renders a text event, turning the highlight delimiters and labels in it
    /// into style.
    fn process_text(&mut self, text: &str, source_range: Range<usize>) {
        if self.in_code_block {
            self.push_code_text(text, source_range);
            return;
        }
        // Offsets in the text are offsets in the source only if the two match
        let verbatim = self.source.get(source_range.clone()) == Some(text);
        let mut rest = text;
        let mut pos = source_range.start;
        loop {
            let marker = self
                .highlight_markers
                .peek()
                .map(|m| m.offset)
                .filter(|&offset| offset < source_range.end);
            let label = self
                .label_marks
                .peek()
                .map(|mark| mark.range.start)
                .filter(|&start| start < source_range.end);
            let change = self.next_ansi_change(source_range.end).filter(|_| verbatim);
            // Escape sequences in front of a delimiter or label come before it
            if let Some(offset) = change
                && marker.is_none_or(|marker| offset <= marker)
                && label.is_none_or(|label| offset <= label)
            {
                let split = offset
                    .checked_sub(pos)
                    .and_then(|at| rest.split_at_checked(at));
                if let Some((before, after)) = split {
                    self.push_text(before);
                    rest = after;
                    pos = offset;
                }
                self.advance_ansi(offset);
                continue;
            }
            if let Some(start) = label
                && marker.is_none_or(|marker| start < marker)
                && let Some(mark) = self.label_marks.next()
            {
                // Text that contains a label is identical to its source
                let split = start
                    .checked_sub(pos)
                    .and_then(|at| rest.split_at_checked(at))
                    .and_then(|(before, after)| {
                        Some((before, after.split_at_checked(mark.range.len())?))
                    });
                let Some((before, (word, after))) = split else {
                    debug_assert!(false, "{mark:?} is not in the text at {source_range:?}");
                    continue;
                };
                self.push_text(before);
                self.label = Some(self.reminders.len());
                self.reminders.push(Reminder {
                    label: mark.label,
                    text: String::new(),
                });
                self.reminder_open = true;
                self.push_text(word);
                self.label = None;
                rest = after;
                pos = mark.range.end;
                continue;
            }
            let Some(marker) = self
                .highlight_markers
                .next_if(|m| m.offset < source_range.end)
            else {
                break;
            };
            // Text that contains a marker is identical to its source
            let split = marker
                .offset
                .checked_sub(pos)
                .and_then(|at| rest.split_at_checked(at))
                .and_then(|(before, after)| {
                    Some((before, after.strip_prefix(highlight::DELIMITER)?))
                });
            let Some((before, after)) = split else {
                debug_assert!(false, "{marker:?} is not in the text at {source_range:?}");
                continue;
            };
            self.push_text(before);
            if marker.opens {
                self.highlight_depth += 1;
            } else {
                self.highlight_depth = self.highlight_depth.saturating_sub(1);
            }
            rest = after;
            pos = marker.end();
        }
        self.push_text(rest);
    }

    fn push_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if self.in_metadata {
            self.metadata_content.push_str(text);
            return;
        }
        if self.in_image {
            self.image_alt.push_str(text);
            return;
        }
        if self.label.is_none() {
            self.push_reminder_text(text);
        }
        if self.in_table {
            self.table_cell_spans.push(StyledSpan {
                text: text.to_string(),
                style: self.text_style(),
            });
        } else {
            if self.heading_level.is_some() {
                self.heading_text.push_str(text);
            }
            let style = self.text_style();
            self.push_span(text, style);
        }
    }

    /// Adds to the text of the last label, unless its paragraph has ended.
    fn push_reminder_text(&mut self, text: &str) {
        if self.reminder_open
            && let Some(reminder) = self.reminders.last_mut()
        {
            reminder.text.push_str(text);
        }
    }

    /// The style of text, which a link and a label add to.
    fn text_style(&self) -> Style {
        let mut style = self.current_style();
        if self.in_link {
            style.fg = Some(self.theme.link);
            style.underline = true;
            style.link_url = Some(self.link_url.clone());
        }
        if let Some(label) = self.label {
            let (fg, bg) = self.labels.colors(self.reminders[label].label, self.theme);
            style.fg = Some(fg);
            style.bg = Some(bg);
            style.bold = true;
            style.dim = false;
            style.label = Some(label);
        }
        style
    }

    fn process(&mut self, event: Event, source_range: Range<usize>) {
        self.advance_ansi(source_range.start);

        // A label's text ends with the block it is in, or where another starts
        let is_inline = match &event {
            Event::Start(tag) => is_inline_tag(&tag.to_end()),
            Event::End(tag) => is_inline_tag(tag),
            Event::Rule => false,
            _ => true,
        };
        if !is_inline {
            self.reminder_open = false;
        }

        // A tight definition or list item has no paragraph events to end the
        // text in front of a block that emits its own lines
        let is_block = matches!(
            event,
            Event::Rule
                | Event::Start(
                    Tag::Heading { .. } | Tag::BlockQuote(_) | Tag::CodeBlock(_) | Tag::Table(_)
                )
        );
        if is_block && (!self.definitions.is_empty() || self.has_item_text()) {
            self.flush_line();
        }

        match &event {
            // The line with the marker, in case the item has no text
            Event::Start(Tag::Item | Tag::DefinitionListDefinition) => {
                self.extend_source(&(source_range.start..source_range.start));
            }
            // All of it, as the underline of a heading sets its level
            Event::Start(Tag::Heading { .. }) => self.extend_source(&source_range),
            Event::Text(_) | Event::Code(_) | Event::InlineMath(_)
                if !self.in_table && !self.in_image && !self.in_code_block =>
            {
                self.extend_source(&source_range);
            }
            _ => {}
        }

        match event {
            Event::Start(Tag::Paragraph) => {}
            Event::End(TagEnd::Paragraph) => {
                self.flush_line();
                self.push_empty_line();
            }

            Event::Start(Tag::Heading { level, .. }) => {
                if !self.lines.is_empty() {
                    if matches!(level, HeadingLevel::H1 | HeadingLevel::H2) {
                        self.push_empty_line();
                        self.lines.push(Line {
                            spans: vec![StyledSpan {
                                text: "─".repeat(self.width.min(60)),
                                // Invented by the renderer — there is no rule in
                                // the source, so it must not reach the clipboard.
                                // `Event::Rule` below is the opposite case: that
                                // one is a real `---` and stays content.
                                style: Style {
                                    fg: Some(self.theme.heading_separator),
                                    dim: true,
                                    ..Style::frame()
                                },
                            }],
                            meta: LineMeta::None,
                            ..Default::default()
                        });
                        self.push_empty_line();
                    } else {
                        self.push_empty_line();
                    }
                }
                self.heading_level = Some(level);
                self.heading_text.clear();
                match level {
                    HeadingLevel::H3 => {
                        self.push_span(
                            "▸ ",
                            Style {
                                fg: Some(self.theme.h3),
                                dim: true,
                                ..Default::default()
                            },
                        );
                    }
                    HeadingLevel::H4 => {
                        self.push_span(
                            "  ▸ ",
                            Style {
                                fg: Some(self.theme.h4),
                                dim: true,
                                ..Default::default()
                            },
                        );
                    }
                    HeadingLevel::H5 => {
                        self.push_span(
                            "    ▸ ",
                            Style {
                                fg: Some(self.theme.h5),
                                dim: true,
                                ..Default::default()
                            },
                        );
                    }
                    HeadingLevel::H6 => {
                        self.push_span(
                            "      ▸ ",
                            Style {
                                fg: Some(self.theme.h6),
                                dim: true,
                                ..Default::default()
                            },
                        );
                    }
                    _ => {}
                }
            }
            Event::End(TagEnd::Heading(level)) => {
                let heading_text = std::mem::take(&mut self.heading_text);
                let lvl = match level {
                    HeadingLevel::H1 => 1,
                    HeadingLevel::H2 => 2,
                    HeadingLevel::H3 => 3,
                    HeadingLevel::H4 => 4,
                    HeadingLevel::H5 => 5,
                    HeadingLevel::H6 => 6,
                };
                self.flush_line_with_meta(LineMeta::Heading {
                    level: lvl,
                    text: heading_text,
                });
                if matches!(level, HeadingLevel::H1) {
                    let (last_w, hang) = self
                        .lines
                        .last()
                        .map(|l| (l.display_width().min(self.width), l.hang))
                        .unwrap_or((0, 0));
                    if last_w > hang {
                        self.lines.push(Line {
                            spans: vec![
                                StyledSpan::indent(hang),
                                StyledSpan {
                                    text: "━".repeat(last_w - hang),
                                    style: Style {
                                        fg: Some(self.theme.h1),
                                        dim: true,
                                        ..Style::frame()
                                    },
                                },
                            ],
                            meta: LineMeta::None,
                            ..Default::default()
                        });
                    }
                }
                self.heading_level = None;
                self.push_empty_line();
            }

            Event::Start(Tag::Strong) => self.bold = true,
            Event::End(TagEnd::Strong) => self.bold = false,
            Event::Start(Tag::Emphasis) => self.italic = true,
            Event::End(TagEnd::Emphasis) => self.italic = false,
            Event::Start(Tag::Strikethrough) => self.strikethrough = true,
            Event::End(TagEnd::Strikethrough) => self.strikethrough = false,

            Event::Start(Tag::BlockQuote(_)) => {
                self.in_blockquote = true;
                self.blockquote_item_depth = self.item_hangs.len();
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                self.in_blockquote = false;
                // Remove trailing bar-only empty line left by paragraph end
                if let Some(last) = self.lines.last() {
                    // The bar may be followed by the zero-width content marker
                    // that `push_empty_line` adds.
                    let is_bar_only = last.spans.split_first().is_some_and(|(bar, rest)| {
                        (bar.text == BLOCKQUOTE_PREFIX_TRIMMED || bar.text == BLOCKQUOTE_PREFIX)
                            && rest.iter().all(|s| s.text.is_empty())
                    });
                    if is_bar_only {
                        self.lines.pop();
                    }
                }
                self.push_empty_line();
            }

            Event::Start(Tag::CodeBlock(kind)) => {
                self.in_code_block = true;
                self.code_block_fenced = matches!(kind, CodeBlockKind::Fenced(_));
                self.code_block_lang = match kind {
                    CodeBlockKind::Fenced(lang) => lang.to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.code_block_content.clear();
                self.code_block_ansi.clear();
            }
            Event::End(TagEnd::CodeBlock) => {
                let first = self.lines.len();
                self.emit_code_block();
                self.set_code_source(first, &source_range, self.code_block_fenced);
                self.in_code_block = false;
                self.push_empty_line();
            }

            Event::Start(Tag::List(ordered)) => {
                self.flush_line();
                if self.list_stack.is_empty() {
                    // Top-level list: assign a new list_id
                    self.list_id += 1;
                } else {
                    self.item_has_nested_list = true;
                }
                match ordered {
                    Some(start) => self.list_stack.push(ListKind::Ordered(start)),
                    None => self.list_stack.push(ListKind::Unordered),
                }
            }
            Event::End(TagEnd::List(_)) => {
                self.list_stack.pop();
                if self.list_stack.is_empty() {
                    self.push_empty_line();
                }
            }

            Event::Start(Tag::Item) => {
                self.item_has_nested_list = false;
                self.current_task_checked = None;
                self.current_task_bracket_pos = None;
                // Lists inside a definition are indented from its text
                let (column, outer_lists) = self.definitions.last().copied().unwrap_or((0, 0));
                let depth = self.list_stack.len().saturating_sub(outer_lists + 1);
                let indent = " ".repeat(column + 4 * depth);
                let bullet = match self.list_stack.last_mut() {
                    Some(ListKind::Unordered) => format!("{}  • ", indent),
                    Some(ListKind::Ordered(n)) => {
                        let num = *n;
                        *n += 1;
                        format!("{}  {}. ", indent, num)
                    }
                    None => String::new(),
                };
                self.item_hangs
                    .push(UnicodeWidthStr::width(bullet.as_str()));
                self.item_marker_pending = true;
                self.push_span(
                    &bullet,
                    Style {
                        fg: Some(self.theme.bullet),
                        ..Default::default()
                    },
                );
            }
            Event::End(TagEnd::Item) => {
                self.flush_line();
                self.item_hangs.pop();
                if self.list_stack.len() <= 1 && self.item_has_nested_list {
                    self.push_empty_line();
                }
            }

            Event::Start(Tag::DefinitionList) => {
                // Unless it starts right after a marker, next to which it goes
                if !self.only_marker_pending() {
                    self.flush_line();
                }
                self.first_term = true;
            }
            Event::End(TagEnd::DefinitionList) => {
                if self.item_hangs.is_empty() {
                    self.push_empty_line();
                }
            }
            Event::Start(Tag::DefinitionListTitle) => {
                // Tight lists have no other space between their entries
                if !std::mem::take(&mut self.first_term) {
                    self.push_empty_line();
                }
                self.in_definition_term = true;
            }
            Event::End(TagEnd::DefinitionListTitle) => {
                self.flush_line();
                self.in_definition_term = false;
            }
            Event::Start(Tag::DefinitionListDefinition) => {
                let marker = format!("{}  : ", " ".repeat(self.text_column()));
                let column = marker.len();
                self.item_hangs.push(column);
                self.definitions.push((column, self.list_stack.len()));
                self.item_marker_pending = true;
                self.push_span(
                    &marker,
                    Style {
                        fg: Some(self.theme.bullet),
                        ..Default::default()
                    },
                );
            }
            Event::End(TagEnd::DefinitionListDefinition) => {
                self.flush_line();
                self.item_hangs.pop();
                self.definitions.pop();
            }

            Event::Start(Tag::Link { dest_url, .. }) => {
                self.in_link = true;
                self.link_url = dest_url.to_string();
            }
            Event::End(TagEnd::Link) => {
                self.link_url.clear();
                self.in_link = false;
            }

            Event::Start(Tag::MetadataBlock(_)) => {
                self.in_metadata = true;
                self.metadata_content.clear();
            }
            Event::End(TagEnd::MetadataBlock(kind)) => {
                self.in_metadata = false;
                self.render_metadata(kind, &source_range);
            }

            // Image handling
            Event::Start(Tag::Image { dest_url, .. }) => {
                self.in_image = true;
                self.image_url = dest_url.to_string();
                self.image_alt.clear();
            }
            Event::End(TagEnd::Image) => {
                let alt = if self.image_alt.is_empty() {
                    "image".to_string()
                } else {
                    std::mem::take(&mut self.image_alt)
                };
                let url = std::mem::take(&mut self.image_url);
                self.push_reminder_text(&format!(" {alt} "));

                // Flush any pending content
                self.flush_line();

                let total_rows = crate::image::IMAGE_ROWS;

                // Push placeholder lines for the image
                let source = Some(self.source_lines(&source_range));
                for row in 0..total_rows {
                    self.lines.push(Line {
                        spans: vec![],
                        meta: LineMeta::Image {
                            url: url.clone(),
                            alt: alt.clone(),
                            row,
                            total_rows,
                        },
                        source: source.clone(),
                        ..Default::default()
                    });
                }

                // Caption line below the image
                self.current_source = source;
                self.push_span(
                    &format!("  {}", alt),
                    Style {
                        fg: Some(self.theme.image_fg),
                        dim: true,
                        italic: true,
                        link_url: if url.is_empty() {
                            None
                        } else {
                            Some(url.clone())
                        },
                        ..Default::default()
                    },
                );
                self.flush_line();

                self.in_image = false;
            }

            Event::Start(Tag::Table(alignments)) => {
                self.in_table = true;
                self.table_alignments = alignments;
                self.table_head.clear();
                self.table_rows.clear();
                self.table_sources.clear();
            }
            Event::End(TagEnd::Table) => {
                self.emit_table();
                self.in_table = false;
                self.table_alignments.clear();
                self.table_head.clear();
                self.table_rows.clear();
                self.table_sources.clear();
                self.push_empty_line();
            }
            Event::Start(Tag::TableHead) => {
                self.in_table_head = true;
                self.table_current_row.clear();
            }
            Event::End(TagEnd::TableHead) => {
                self.in_table_head = false;
                // With the delimiter row below, which has the alignments
                let lines = self.source_lines(&source_range);
                self.table_sources.push(lines.start..lines.end + 1);
                self.table_head = std::mem::take(&mut self.table_current_row);
            }
            Event::Start(Tag::TableRow) => {
                self.table_current_row.clear();
            }
            Event::End(TagEnd::TableRow) => {
                self.table_sources.push(self.source_lines(&source_range));
                self.table_rows
                    .push(std::mem::take(&mut self.table_current_row));
            }
            Event::Start(Tag::TableCell) => {
                self.table_cell_spans.clear();
            }
            Event::End(TagEnd::TableCell) => {
                self.table_current_row
                    .push(std::mem::take(&mut self.table_cell_spans));
            }

            Event::Text(text) => self.process_text(&text, source_range),

            Event::Code(code) => {
                if self.heading_level.is_some() {
                    self.heading_text.push_str(&code);
                }
                self.push_reminder_text(&format!("`{code}`"));
                let code_bg = self.highlight_bg().unwrap_or(self.theme.inline_code_bg);
                let tick_style = Style {
                    fg: Some(self.theme.inline_code_tick),
                    bg: Some(code_bg),
                    ..Default::default()
                };
                let mut code_style = Style {
                    fg: Some(self.theme.inline_code_fg),
                    bg: Some(code_bg),
                    ..Default::default()
                };
                self.ansi.apply(&mut code_style, self.theme);
                if self.in_table {
                    self.table_cell_spans.push(StyledSpan {
                        text: "`".to_string(),
                        style: tick_style.clone(),
                    });
                    self.table_cell_spans.push(StyledSpan {
                        text: code.to_string(),
                        style: code_style,
                    });
                    self.table_cell_spans.push(StyledSpan {
                        text: "`".to_string(),
                        style: tick_style,
                    });
                } else {
                    self.push_span("`", tick_style.clone());
                    self.push_span(&code, code_style);
                    self.push_span("`", tick_style);
                }
            }

            // Several terms can share a definition, each on a line of its own
            Event::SoftBreak if self.in_definition_term && !self.in_image => {
                self.reminder_open = false;
                self.flush_line();
            }

            Event::SoftBreak => {
                self.push_reminder_text(" ");
                // A `<br>` at the end of a source line has already broken it
                if self.in_table || !self.current_spans.is_empty() {
                    let style = self.current_style();
                    self.push_span(" ", style);
                }
            }

            Event::HardBreak => {
                self.push_reminder_text(" ");
                self.flush_line();
            }

            // A table cell or heading is a single line until it is wrapped
            Event::InlineHtml(html) if is_line_break(&html) && !self.in_image => {
                if self.in_table || self.heading_level.is_some() {
                    self.push_text(" ");
                } else {
                    self.push_reminder_text(" ");
                    self.flush_line();
                }
            }

            Event::Rule => {
                self.lines.push(Line {
                    spans: vec![StyledSpan {
                        text: "─".repeat(40),
                        style: Style {
                            fg: Some(self.theme.rule),
                            ..Default::default()
                        },
                    }],
                    meta: LineMeta::SlideBreak,
                    source: Some(self.source_lines(&source_range)),
                    ..Default::default()
                });
                self.push_empty_line();
            }

            Event::TaskListMarker(checked) => {
                // Strip the bullet ("• ") from the span that was just pushed
                // by Event::Start(Tag::Item), keeping only the indentation.
                if let Some(last) = self.current_spans.last_mut()
                    && let Some(pos) = last.text.rfind("• ")
                {
                    last.text.truncate(pos);
                }

                // Record the byte offset of `[` in the source so toggle_task
                // can modify the file at the exact position without re-parsing.
                // The file still has the escape sequences taken out of `source`.
                let bracket_pos = self.source[source_range.clone()]
                    .find('[')
                    .map(|p| ansi::original_offset(self.ansi_changes, source_range.start + p));
                self.current_task_bracket_pos = bracket_pos;
                self.current_task_checked = Some(checked);

                let (marker, color) = if checked {
                    ("✓ ", self.theme.task_done)
                } else {
                    ("○ ", self.theme.task_pending)
                };
                self.push_span(
                    marker,
                    Style {
                        fg: Some(color),
                        ..Default::default()
                    },
                );
                // The checkbox is part of the marker, also after "1. "
                if let Some(hang) = self.item_hangs.last_mut() {
                    *hang = self
                        .current_spans
                        .iter()
                        .map(|s| UnicodeWidthStr::width(s.text.as_str()))
                        .sum();
                }
            }

            // Math rendering
            Event::InlineMath(math) => {
                let rendered = render_math(&math);
                self.push_reminder_text(&rendered);
                self.push_span(
                    &rendered,
                    Style {
                        fg: Some(self.theme.math_fg),
                        bg: self.highlight_bg(),
                        ..Default::default()
                    },
                );
            }
            Event::DisplayMath(math) => {
                self.flush_line();
                let rendered = render_math(&math);
                self.push_reminder_text(&format!(" {rendered} "));
                let source = self.source_lines(&source_range);
                for math_line in rendered.lines() {
                    self.current_source = Some(source.clone());
                    self.push_span(
                        &format!("    {}", math_line),
                        Style {
                            fg: Some(self.theme.math_fg),
                            ..Default::default()
                        },
                    );
                    self.flush_line();
                }
                self.push_empty_line();
            }

            _ => {}
        }
    }
}

/// Whether an element is part of the text of a paragraph.
fn is_inline_tag(tag: &TagEnd) -> bool {
    matches!(
        tag,
        TagEnd::Emphasis
            | TagEnd::Strong
            | TagEnd::Strikethrough
            | TagEnd::Superscript
            | TagEnd::Subscript
            | TagEnd::Link
            | TagEnd::Image
    )
}

/// Whether inline HTML is a `<br>`, with or without a slash.
fn is_line_break(html: &str) -> bool {
    html.strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
        .map(|tag| tag.trim_end_matches('/').trim_end())
        .is_some_and(|name| name.eq_ignore_ascii_case("br"))
}

/// Column widths of a table that can be scrolled sideways.
///
/// Columns keep their natural width, so that the cells don't wrap. Only text
/// longer than about half the display does, as reading that would take scrolling
/// back and forth on every line. Such columns share the space that is left, so
/// a table of two columns always fits, except on very narrow displays.
fn scrolling_column_widths(natural: &[usize], width: usize) -> Vec<usize> {
    const MIN_WRAP_WIDTH: usize = 20;
    // Indentation, borders and padding
    let overhead = |cols: usize| 3 + 3 * cols;
    let limit = (width.saturating_sub(overhead(2)) / 2)
        .max(MIN_WRAP_WIDTH)
        .min(width.saturating_sub(overhead(1)))
        .max(3);

    let mut widths: Vec<usize> = natural.iter().map(|&w| w.min(limit)).collect();
    let used = overhead(widths.len()) + widths.iter().sum::<usize>();
    let mut spare = width.saturating_sub(used);

    // Shortest first, so that what a column doesn't need goes to the others
    let mut long: Vec<usize> = (0..natural.len()).filter(|&i| natural[i] > limit).collect();
    long.sort_by_key(|&i| natural[i]);
    for (done, &i) in long.iter().enumerate() {
        let extra = (spare / (long.len() - done)).min(natural[i] - limit);
        widths[i] += extra;
        spare -= extra;
    }
    widths
}

/// Word-wrap a table cell
fn wrap_cell(spans: &[StyledSpan], width: usize) -> Vec<Vec<StyledSpan>> {
    if width == 0 {
        return vec![spans.to_vec()];
    }

    let total: usize = spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.text.as_str()))
        .sum();
    if total <= width {
        return vec![spans.to_vec()];
    }

    let mut segments: Vec<StyledSpan> = Vec::new();
    for span in spans {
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

    enum WrapUnit {
        Whitespace(StyledSpan),
        Word(Vec<StyledSpan>, usize),
    }

    let mut units: Vec<WrapUnit> = Vec::new();
    let mut word_segs: Vec<StyledSpan> = Vec::new();
    let mut word_width: usize = 0;

    for seg in segments {
        let is_ws = seg.text.starts_with(|c: char| c.is_whitespace());
        if is_ws {
            if !word_segs.is_empty() {
                units.push(WrapUnit::Word(std::mem::take(&mut word_segs), word_width));
                word_width = 0;
            }
            units.push(WrapUnit::Whitespace(seg));
        } else {
            word_width += UnicodeWidthStr::width(seg.text.as_str());
            word_segs.push(seg);
        }
    }
    if !word_segs.is_empty() {
        units.push(WrapUnit::Word(word_segs, word_width));
    }

    let mut lines: Vec<Vec<StyledSpan>> = Vec::new();
    let mut current: Vec<StyledSpan> = Vec::new();
    let mut col = 0;

    for unit in &units {
        match unit {
            WrapUnit::Whitespace(seg) => {
                if col == 0 && !lines.is_empty() {
                    continue;
                }
                col += UnicodeWidthStr::width(seg.text.as_str());
                current.push(seg.clone());
            }
            WrapUnit::Word(segs, ww) => {
                if col + ww > width && col > 0 {
                    if let Some(last) = current.last()
                        && last.text.chars().all(|c| c.is_whitespace())
                    {
                        current.pop();
                    }
                    lines.push(std::mem::take(&mut current));
                    col = 0;
                }

                if *ww <= width {
                    for seg in segs {
                        col += UnicodeWidthStr::width(seg.text.as_str());
                        current.push(seg.clone());
                    }
                } else {
                    for seg in segs {
                        let chars: Vec<char> = seg.text.chars().collect();
                        let mut i = 0;
                        while i < chars.len() {
                            if col >= width {
                                lines.push(std::mem::take(&mut current));
                                col = 0;
                                continue;
                            }
                            let mut chunk = String::new();
                            let mut chunk_w = 0;
                            while i < chars.len() {
                                let cw =
                                    unicode_width::UnicodeWidthChar::width(chars[i]).unwrap_or(0);
                                if chunk_w + cw > width - col && col + chunk_w > 0 {
                                    break;
                                }
                                chunk.push(chars[i]);
                                chunk_w += cw;
                                i += 1;
                            }
                            if chunk.is_empty() {
                                // A wide character does not fit in the last cell.
                                lines.push(std::mem::take(&mut current));
                                col = 0;
                                continue;
                            }
                            col += chunk_w;
                            current.push(StyledSpan {
                                text: chunk,
                                style: seg.style.clone(),
                            });
                        }
                    }
                }
            }
        }
    }

    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }

    lines
}

/// A zero-width content span for a code-block row that has no text of its own.
///
/// A blank line inside a fenced block produces no highlighted spans, which would
/// leave the row built entirely from `Style::frame()` — indistinguishable from
/// the block's top and bottom borders, so a copied selection would drop the
/// blank line rather than preserve it. This marks the row as content without
/// drawing anything or contributing a character to the copy.
fn empty_code_content(code_bg: Color) -> StyledSpan {
    StyledSpan {
        text: String::new(),
        style: Style {
            bg: Some(code_bg),
            ..Default::default()
        },
    }
}

fn syntect_to_style(syn: SynStyle) -> Style {
    Style {
        fg: Some(Color::Rgb {
            r: syn.foreground.r,
            g: syn.foreground.g,
            b: syn.foreground.b,
        }),
        bold: syn.font_style.contains(FontStyle::BOLD),
        italic: syn.font_style.contains(FontStyle::ITALIC),
        underline: syn.font_style.contains(FontStyle::UNDERLINE),
        ..Default::default()
    }
}

/// Byte length of the quoted string `text` starts with, quotes included.
/// `None` when it does not start with a quote or the quote never closes.
fn quoted_len(text: &str) -> Option<usize> {
    let quote = text.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let mut escaped = false;
    for (i, c) in text.char_indices().skip(1) {
        if escaped {
            escaped = false;
        } else if c == '\\' && quote == '"' {
            escaped = true;
        } else if c == quote {
            return Some(i + 1);
        }
    }
    None
}

/// What follows the `-` of a YAML list element, leading whitespace included.
/// As in YAML, the dash only counts when whitespace or the end of the line
/// follows it, so `-5` and `--flag` are plain values.
fn strip_yaml_list_marker(text: &str) -> Option<&str> {
    text.strip_prefix('-')
        .filter(|rest| rest.is_empty() || rest.starts_with([' ', '\t']))
}

/// Splits a YAML `key: value` line into key, separator and value, which
/// concatenate back to `text`. The value keeps its leading whitespace.
///
/// As in YAML, a colon only separates when whitespace or the end of the line
/// follows it, so `https://…` and `12:30` stay whole. An unquoted key with
/// spaces is only accepted at the `top_level`: anywhere deeper the line may be
/// the continuation of a wrapped value.
fn split_yaml_entry(text: &str, top_level: bool) -> Option<(&str, &str, &str)> {
    let separates = |i: usize| {
        text[i..]
            .strip_prefix(':')
            .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t']))
    };

    let colon = if text.starts_with(['"', '\'']) {
        quoted_len(text).filter(|&i| separates(i))?
    } else if text.starts_with(['#', '{', '[']) {
        // Comments and flow collections
        return None;
    } else {
        let colon = text
            .match_indices(':')
            .map(|(i, _)| i)
            .find(|&i| separates(i))?;
        if colon == 0 || (!top_level && text[..colon].contains(' ')) {
            return None;
        }
        colon
    };

    Some((&text[..colon], &text[colon..=colon], &text[colon + 1..]))
}

/// Splits a TOML `key = value` line into key, separator and value, which
/// concatenate back to `text`. The separator carries the whitespace before the
/// `=`, the value the whitespace after it.
fn split_toml_entry(text: &str) -> Option<(&str, &str, &str)> {
    let key_len = quoted_len(text).unwrap_or_else(|| {
        text.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
            .unwrap_or(text.len())
    });
    if key_len == 0 {
        return None;
    }
    let (key, rest) = text.split_at(key_len);
    let value = rest.trim_start().strip_prefix('=')?;
    Some((key, &rest[..rest.len() - value.len()], value))
}

/// Convert basic LaTeX math to Unicode approximation
pub fn render_math(latex: &str) -> String {
    let mut s = latex.to_string();

    let replacements = [
        // Greek lowercase
        ("\\alpha", "α"),
        ("\\beta", "β"),
        ("\\gamma", "γ"),
        ("\\delta", "δ"),
        ("\\epsilon", "ε"),
        ("\\varepsilon", "ε"),
        ("\\zeta", "ζ"),
        ("\\eta", "η"),
        ("\\theta", "θ"),
        ("\\iota", "ι"),
        ("\\kappa", "κ"),
        ("\\lambda", "λ"),
        ("\\mu", "μ"),
        ("\\nu", "ν"),
        ("\\xi", "ξ"),
        ("\\pi", "π"),
        ("\\rho", "ρ"),
        ("\\sigma", "σ"),
        ("\\tau", "τ"),
        ("\\upsilon", "υ"),
        ("\\phi", "φ"),
        ("\\varphi", "φ"),
        ("\\chi", "χ"),
        ("\\psi", "ψ"),
        ("\\omega", "ω"),
        // Greek uppercase
        ("\\Gamma", "Γ"),
        ("\\Delta", "Δ"),
        ("\\Theta", "Θ"),
        ("\\Lambda", "Λ"),
        ("\\Xi", "Ξ"),
        ("\\Pi", "Π"),
        ("\\Sigma", "Σ"),
        ("\\Phi", "Φ"),
        ("\\Psi", "Ψ"),
        ("\\Omega", "Ω"),
        // Operators
        ("\\sum", "∑"),
        ("\\prod", "∏"),
        ("\\int", "∫"),
        ("\\iint", "∬"),
        ("\\iiint", "∭"),
        ("\\oint", "∮"),
        ("\\infty", "∞"),
        ("\\partial", "∂"),
        ("\\nabla", "∇"),
        ("\\pm", "±"),
        ("\\mp", "∓"),
        ("\\times", "×"),
        ("\\div", "÷"),
        ("\\cdot", "·"),
        ("\\circ", "∘"),
        ("\\bullet", "•"),
        ("\\star", "⋆"),
        // Relations
        ("\\leq", "≤"),
        ("\\geq", "≥"),
        ("\\neq", "≠"),
        ("\\approx", "≈"),
        ("\\equiv", "≡"),
        ("\\sim", "∼"),
        ("\\simeq", "≃"),
        ("\\cong", "≅"),
        ("\\propto", "∝"),
        ("\\ll", "≪"),
        ("\\gg", "≫"),
        // Set theory
        ("\\subset", "⊂"),
        ("\\supset", "⊃"),
        ("\\subseteq", "⊆"),
        ("\\supseteq", "⊇"),
        ("\\in", "∈"),
        ("\\notin", "∉"),
        ("\\cup", "∪"),
        ("\\cap", "∩"),
        ("\\emptyset", "∅"),
        ("\\varnothing", "∅"),
        // Logic
        ("\\forall", "∀"),
        ("\\exists", "∃"),
        ("\\nexists", "∄"),
        ("\\neg", "¬"),
        ("\\land", "∧"),
        ("\\lor", "∨"),
        ("\\implies", "⟹"),
        ("\\iff", "⟺"),
        // Arrows
        ("\\rightarrow", "→"),
        ("\\leftarrow", "←"),
        ("\\Rightarrow", "⇒"),
        ("\\Leftarrow", "⇐"),
        ("\\leftrightarrow", "↔"),
        ("\\Leftrightarrow", "⇔"),
        ("\\uparrow", "↑"),
        ("\\downarrow", "↓"),
        ("\\mapsto", "↦"),
        ("\\to", "→"),
        // Misc
        ("\\sqrt", "√"),
        ("\\ldots", "…"),
        ("\\cdots", "⋯"),
        ("\\vdots", "⋮"),
        ("\\ddots", "⋱"),
        ("\\langle", "⟨"),
        ("\\rangle", "⟩"),
        ("\\lfloor", "⌊"),
        ("\\rfloor", "⌋"),
        ("\\lceil", "⌈"),
        ("\\rceil", "⌉"),
        ("\\|", "‖"),
        ("\\{", "{"),
        ("\\}", "}"),
        ("\\,", " "),
        ("\\;", " "),
        ("\\!", ""),
        ("\\quad", "  "),
        ("\\qquad", "    "),
    ];

    // Apply longest matches first (already sorted by length within groups)
    for (from, to) in &replacements {
        s = s.replace(from, to);
    }

    // Superscript digits
    s = s
        .replace("^{0}", "⁰")
        .replace("^{1}", "¹")
        .replace("^{2}", "²")
        .replace("^{3}", "³")
        .replace("^{4}", "⁴")
        .replace("^{5}", "⁵")
        .replace("^{6}", "⁶")
        .replace("^{7}", "⁷")
        .replace("^{8}", "⁸")
        .replace("^{9}", "⁹")
        .replace("^{n}", "ⁿ")
        .replace("^{i}", "ⁱ")
        .replace("^{+}", "⁺")
        .replace("^{-}", "⁻")
        .replace("^{=}", "⁼")
        .replace("^{(}", "⁽")
        .replace("^{)}", "⁾");

    // Single-char superscripts
    s = s
        .replace("^0", "⁰")
        .replace("^1", "¹")
        .replace("^2", "²")
        .replace("^3", "³")
        .replace("^4", "⁴")
        .replace("^5", "⁵")
        .replace("^6", "⁶")
        .replace("^7", "⁷")
        .replace("^8", "⁸")
        .replace("^9", "⁹")
        .replace("^n", "ⁿ")
        .replace("^i", "ⁱ");

    // Subscript digits
    s = s
        .replace("_{0}", "₀")
        .replace("_{1}", "₁")
        .replace("_{2}", "₂")
        .replace("_{3}", "₃")
        .replace("_{4}", "₄")
        .replace("_{5}", "₅")
        .replace("_{6}", "₆")
        .replace("_{7}", "₇")
        .replace("_{8}", "₈")
        .replace("_{9}", "₉")
        .replace("_{i}", "ᵢ")
        .replace("_{j}", "ⱼ")
        .replace("_{n}", "ₙ");

    // Single-char subscripts
    s = s
        .replace("_0", "₀")
        .replace("_1", "₁")
        .replace("_2", "₂")
        .replace("_3", "₃")
        .replace("_4", "₄")
        .replace("_5", "₅")
        .replace("_6", "₆")
        .replace("_7", "₇")
        .replace("_8", "₈")
        .replace("_9", "₉");

    // Simple \frac{a}{b} -> a/b
    while let Some(idx) = s.find("\\frac{") {
        let after = &s[idx + 6..];
        if let Some(close1) = after.find('}') {
            let numer = &after[..close1];
            let rest = &after[close1 + 1..];
            if rest.starts_with('{')
                && let Some(close2) = rest[1..].find('}')
            {
                let denom = &rest[1..1 + close2];
                let end_pos = idx + 6 + close1 + 1 + 1 + close2 + 1;
                s = format!("{}{}/{}{}", &s[..idx], numer, denom, &s[end_pos..]);
                continue;
            }
        }
        break;
    }

    // Clean up remaining \text{...} -> ...
    while let Some(idx) = s.find("\\text{") {
        let after = &s[idx + 6..];
        if let Some(close) = after.find('}') {
            let text = &after[..close];
            let end_pos = idx + 6 + close + 1;
            s = format!("{}{}{}", &s[..idx], text, &s[end_pos..]);
            continue;
        }
        break;
    }

    // Remove remaining curly braces that were just grouping
    s = s.replace(['{', '}'], "");

    s
}

/// Pre-loaded syntect resources to avoid re-loading on every render.
pub struct SyntectRes {
    pub syntax_set: SyntaxSet,
    pub theme_set: ThemeSet,
}

impl SyntectRes {
    pub fn load() -> Self {
        Self {
            syntax_set: SyntaxSet::load_defaults_newlines(),
            theme_set: ThemeSet::load_defaults(),
        }
    }
}

/// How a document is rendered, apart from its width and theme.
///
/// Build it from `default()` with struct update syntax, so a new option doesn't
/// change the callers that don't set it.
#[derive(Clone, Debug)]
pub struct RenderOptions {
    /// Number the lines of code blocks.
    pub line_numbers: bool,
    pub overflow: Overflow,
    /// The words to show as labels, such as `TODO:`.
    pub labels: LabelSet,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            line_numbers: false,
            overflow: Overflow::Fit,
            labels: LabelSet::default(),
        }
    }
}

pub fn render(
    input: &str,
    width: usize,
    theme: &Theme,
    options: &RenderOptions,
) -> (Vec<Line>, DocumentInfo) {
    let res = SyntectRes::load();
    render_with(input, width, theme, options, &res)
}

/// Processes the frontmatter `input` opens with, if any, and returns the offset
/// the document body starts at.
///
/// pulldown-cmark accepts metadata blocks anywhere in a document, which would
/// swallow the text between two `---` rules or slide separators. So its
/// metadata options are enabled only here, and only for a block at offset 0.
fn process_frontmatter(renderer: &mut Renderer, input: &str, mut options: Options) -> usize {
    if !input.starts_with("---") && !input.starts_with("+++") {
        return 0;
    }
    options.insert(Options::ENABLE_YAML_STYLE_METADATA_BLOCKS);
    options.insert(Options::ENABLE_PLUSES_DELIMITED_METADATA_BLOCKS);

    let mut events = Parser::new_ext(input, options)
        .into_offset_iter()
        .peekable();
    if !matches!(
        events.peek(),
        Some((Event::Start(Tag::MetadataBlock(_)), range)) if range.start == 0
    ) {
        return 0;
    }

    for (event, range) in events {
        let end = matches!(event, Event::End(TagEnd::MetadataBlock(_))).then_some(range.end);
        renderer.process(event, range);
        if let Some(end) = end {
            return end;
        }
    }
    input.len()
}

pub fn render_with(
    input: &str,
    width: usize,
    theme: &Theme,
    render_options: &RenderOptions,
    syntect_res: &SyntectRes,
) -> (Vec<Line>, DocumentInfo) {
    // Colored command output: the parser gets the text, the renderer the colors
    let stripped = ansi::strip(input);
    let input = stripped.text.as_ref();

    let mut renderer = Renderer::new(
        input,
        width,
        theme,
        render_options,
        &syntect_res.syntax_set,
        &syntect_res.theme_set,
    );

    renderer.ansi_changes = &stripped.changes;
    renderer.ansi_pending = &stripped.changes;

    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_MATH);

    let body_start = process_frontmatter(&mut renderer, input, options);

    let body = &input[body_start..];
    let masked = definition::mask(body);
    options.set(Options::ENABLE_DEFINITION_LIST, masked.is_some());

    // The renderer indexes into the whole source
    let events: Vec<_> = Parser::new_ext(masked.as_deref().unwrap_or(body), options)
        .into_offset_iter()
        .map(|(event, range)| {
            let range = range.start + body_start..range.end + body_start;
            let event = match masked {
                Some(_) => definition::unmask(event),
                None => event,
            };
            (event, range)
        })
        .collect();

    renderer.highlight_markers = highlight::find_markers(input, &events)
        .into_iter()
        .peekable();
    renderer.label_marks = label::find(input, &events, &render_options.labels)
        .into_iter()
        .peekable();

    for (event, range) in events {
        renderer.process(event, range);
    }

    renderer.flush_line();

    let doc_info = DocumentInfo {
        code_blocks: renderer.code_blocks,
        reminders: renderer.reminders,
    };

    (renderer.lines, doc_info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style::LineMeta;
    use crate::theme::Theme;

    fn render_test(input: &str) -> (Vec<Line>, DocumentInfo) {
        let theme = Theme::dark();
        render(input, 80, &theme, &RenderOptions::default())
    }

    fn line_text(line: &Line) -> String {
        line.spans.iter().map(|s| s.text.as_str()).collect()
    }

    // ── Source lines ────────────────────────────────────────────────────────

    /// The rendered lines that have a source, as `first-end text`.
    fn sources(input: &str) -> Vec<String> {
        let (lines, _) = render_test(input);
        lines
            .iter()
            .filter_map(|line| {
                let source = line.source.as_ref()?;
                let text: String = line
                    .spans
                    .iter()
                    .filter(|s| !s.style.decoration)
                    .map(|s| s.text.as_str())
                    .collect();
                Some(format!("{}-{} {}", source.start, source.end, text.trim()))
            })
            .collect()
    }

    #[test]
    fn source_of_text_blocks() {
        assert_eq!(
            sources("# One\n\ntwo\nthree `x`  \nfour\n\nFive\n====\n\n---\n\n> six\n> seven\n"),
            [
                "0-1 One",
                "2-4 two three `x`",
                "4-5 four",
                "6-8 Five",
                &format!("9-10 {}", "─".repeat(40)),
                "11-13 six seven",
            ]
        );
    }

    #[test]
    fn source_of_lists() {
        assert_eq!(
            sources("- a\n  b\n  - [x] c\n-\n\n  d\n1. e\n\n   f\n"),
            [
                "0-2 • a b",
                "2-3 ✓ c",
                "3-4 •",
                "5-6 d",
                "6-7 1. e",
                "8-9 f"
            ]
        );
        assert_eq!(
            sources("term\n: one\n: two\n"),
            ["0-1 term", "1-2 : one", "2-3 : two"]
        );
    }

    #[test]
    fn source_of_code_blocks() {
        // The borders are the fences
        assert_eq!(
            sources("```rust\nlet a;\n\nlet b;\n```\n"),
            ["0-1 ", "1-2 let a;", "2-3 ", "3-4 let b;", "4-5 "]
        );
        assert_eq!(
            sources("> ```\n> a\n> b\n> ```\n"),
            ["0-1 ", "1-2 a", "2-3 b", "3-4 "]
        );
        assert_eq!(sources("```\na\n"), ["0-1 ", "1-2 a"]);
        assert_eq!(sources("x\n\n    a\n    b\n"), ["0-1 x", "2-3 a", "3-4 b"]);
        assert!(
            sources("```mermaid\ngraph TD\nA-->B\n```\n")
                .iter()
                .all(|s| s.starts_with("0-4 "))
        );
    }

    #[test]
    fn source_of_tables() {
        let rows = sources("a\n\n| h |\n|---|\n| **x** |\n| `y` |\n\nb\n");
        let lines: Vec<_> = rows.iter().map(|r| r.split(' ').next().unwrap()).collect();
        assert_eq!(lines, ["0-1", "2-4", "4-5", "5-6", "7-8"]);
    }

    #[test]
    fn source_of_images_and_math() {
        let rows = sources("text\n![alt](a.png)\nmore\n\n$$\nx\n$$\n");
        assert_eq!(rows[0], "0-1 text");
        assert_eq!(rows[1], "1-2 ");
        let rest = &rows[rows.iter().position(|r| r == "1-2 alt").unwrap() + 1..];
        assert_eq!(rest[0], "2-3 more");
        assert!(rest[1..].iter().all(|r| r.starts_with("4-7 ")));
        assert!(rest.contains(&"4-7 x".to_string()));
    }

    #[test]
    fn sources_are_in_order() {
        // `diff::mark()` searches the lines by their source
        for input in [
            "a[^1] b\n\n[^1]: note\n    more\n\nafter\n",
            "- a\n\n  ```\n  code\n  ```\n\n  > q\n  > r\n- b\n  1. c\n     d\n\nend\n",
            "| a |\n|---|\n| 1 |\n\ntext ![i](x.png) more\nline\n\nterm\n: def\n  cont\n",
            "> - a\n>   b\n> - c\n>\n> para\n> two\n\n# H\n\n**bold\nacross** lines\n",
            "1. a\n\n   | t |\n   |---|\n   | r |\n\n2. b\n\n$$\nx\n$$\n",
            "text<br>more\nline\n\n<details>\n\ninner\n\n</details>\n\ntail\n",
        ] {
            let (lines, _) = render_test(input);
            let sources: Vec<_> = lines.iter().filter_map(|l| l.source.as_ref()).collect();
            assert!(!sources.is_empty());
            assert!(
                sources
                    .windows(2)
                    .all(|s| s[0].start <= s[1].start && s[0].end <= s[1].end),
                "{input:?}: {sources:?}"
            );
        }
    }

    #[test]
    fn source_counts_frontmatter_and_ignores_escape_sequences() {
        assert_eq!(
            sources("---\na: 1\n\nb: 2\n---\n\ntext\n"),
            ["1-2 a: 1", "3-4 b: 2", "6-7 text"]
        );
        assert_eq!(
            sources("\x1b[31mred\x1b[0m\n\n\x1b]0;open\nnext\r\n\r\nlast"),
            ["0-1 red", "3-4 next", "5-6 last"]
        );
    }

    // ── ANSI escape sequences ───────────────────────────────────────────────

    /// The style of the first span that has `text`.
    fn style_of(lines: &[Line], text: &str) -> Style {
        lines
            .iter()
            .flat_map(|l| &l.spans)
            .find(|s| s.text == text)
            .unwrap_or_else(|| panic!("no span {text:?}"))
            .style
            .clone()
    }

    fn ansi(index: u8) -> Option<Color> {
        Some(Color::AnsiValue(index))
    }

    #[test]
    fn ansi_sequences_style_text_and_are_not_shown() {
        let theme = Theme::dark();
        let (lines, _) = render_test(concat!(
            "# \x1b[35mTitle\x1b[0m\n\n",
            "plain \x1b[31mred\x1b[0m \x1b[1;4;38;5;208morange\x1b[m ",
            "**\x1b[32mgreen\x1b[39m strong** \x1b]0;title\x07\x1b[2Kend\n",
        ));
        let text: String = lines.iter().map(line_text).collect();
        assert!(!text.contains(['\x1b', '\x07']));
        assert!(text.contains("plain red orange green strong end"), "{text}");

        assert_eq!(style_of(&lines, "Title").fg, ansi(5));
        assert!(style_of(&lines, "Title").bold);
        assert_eq!(style_of(&lines, "plain ").fg, Some(theme.fg));
        assert_eq!(style_of(&lines, "red").fg, ansi(1));
        let orange = style_of(&lines, "orange");
        assert_eq!(orange.fg, ansi(208));
        assert!(orange.bold && orange.underline);
        let green = style_of(&lines, "green");
        assert_eq!(green.fg, ansi(2));
        assert!(green.bold);
        assert_eq!(style_of(&lines, " strong").fg, Some(theme.fg));
        assert_eq!(style_of(&lines, "end").fg, Some(theme.fg));
    }

    #[test]
    fn ansi_sequences_do_not_change_how_markdown_parses() {
        // Their brackets are not link text, and they don't split delimiters
        let (lines, _) = render_test("\x1b[1mbold\x1b[0m](x) *\x1b[31ma\x1b[0m* =\x1b[0m=b==");
        assert_eq!(line_text(&lines[0]), "bold](x) a b");
        assert!(style_of(&lines, "a").italic);
        assert!(style_of(&lines, "bold").link_url.is_none());
        assert_eq!(highlighted("=\x1b[0m=b=="), "[b]");
    }

    #[test]
    fn ansi_colors_last_until_reset() {
        let (lines, _) = render_test("a \x1b[31mb\nc\n\n- d\n\n> e\x1b[0m f\n");
        for text in ["b", "c", "d", "e"] {
            assert_eq!(style_of(&lines, text).fg, ansi(1), "{text}");
        }
        assert_ne!(style_of(&lines, " f").fg, ansi(1));
        // Frame such as list bullets and quote bars keeps its own color
        for span in lines.iter().flat_map(|l| &l.spans) {
            if span.style.decoration {
                assert_ne!(span.style.fg, ansi(1), "{:?}", span.text);
            }
        }
    }

    #[test]
    fn ansi_colors_go_over_code_highlighting() {
        let theme = Theme::dark();
        let source = "```rust\nlet a = 1;\n\x1b[31mlet\x1b[0m b = \x1b[42m2\x1b[0m;\n```\n\ntext";
        let (lines, info) = render_test(source);
        assert_eq!(info.code_blocks[0].content, "let a = 1;\nlet b = 2;\n");

        let lets: Vec<&StyledSpan> = lines
            .iter()
            .flat_map(|l| &l.spans)
            .filter(|s| s.text == "let")
            .collect();
        assert_eq!(lets.len(), 2);
        assert_ne!(lets[0].style.fg, ansi(1));
        assert_eq!(lets[1].style.fg, ansi(1));
        assert_eq!(lets[1].style.bg, Some(theme.code_bg));
        assert_eq!(style_of(&lines, "2").bg, ansi(2));
        assert_eq!(style_of(&lines, "1").bg, Some(theme.code_bg));
        // The escape sequences take no room in the box
        let widths: Vec<usize> = lines[..4].iter().map(Line::display_width).collect();
        assert!(widths.iter().all(|&w| w == widths[0]), "{widths:?}");
        assert_eq!(style_of(&lines, "text").fg, Some(theme.fg));
    }

    #[test]
    fn a_block_in_a_tight_list_item_comes_after_its_text() {
        let texts = |lines: &[Line]| -> Vec<String> {
            lines
                .iter()
                .map(|line| line.spans.iter().map(|s| s.text.as_str()).collect())
                .collect()
        };
        for block in [
            "> next",
            "```\n  next\n  ```",
            "# next",
            "| next |\n  |---|",
        ] {
            let (lines, _) = render_test(&format!("- [ ] item\n  {block}\n- last"));
            let lines_text = texts(&lines);
            let at = |text: &str| lines_text.iter().position(|line| line.contains(text));
            assert_eq!(at("item"), Some(0), "{lines_text:?}");
            assert!(at("next") > at("item"), "{lines_text:?}");
            assert!(at("last") > at("next"), "{lines_text:?}");
            // The checkbox can still be toggled
            assert!(matches!(
                lines[0].meta,
                LineMeta::TaskItem {
                    bracket_offset: 2,
                    ..
                }
            ));
        }
    }

    #[test]
    fn every_line_of_a_list_item_has_its_metadata() {
        // "T" is a line with a checkbox, "L" another line of an item
        for (doc, expected) in [
            ("- [ ] a<br>b<br>c\n- [ ] d", "T:a L:b L:c T:d"),
            ("- [ ] a  \n  b\n- d", "T:a L:b L:d"),
            ("- a<br>b\n  > c\n- d", "L:a L:b -:c L:d"),
            ("- [ ] a\n\n  b\n\n- [ ] c", "T:a L:b T:c"),
            ("- [ ] a\n  - b\n  - [ ] c", "T:a L:b T:c"),
            ("- # a\n- b", "-:a L:b"),
            ("> - [ ] a<br>b", "T:a L:b"),
            ("t\n: - [ ] a\n    > b\n  - c", "-:t T:a -:b L:c"),
            ("t\n: a<br>b", "-:t -:a -:b"),
        ] {
            let (lines, _) = render_test(doc);
            let found: Vec<String> = lines
                .iter()
                .filter_map(|line| {
                    let text = line_text(line);
                    let last = text.chars().last().filter(char::is_ascii_alphabetic)?;
                    let kind = match line.meta {
                        LineMeta::TaskItem { bracket_offset, .. } => {
                            assert_eq!(&doc[bracket_offset..bracket_offset + 3], "[ ]");
                            'T'
                        }
                        LineMeta::ListItem { .. } => 'L',
                        _ => '-',
                    };
                    Some(format!("{kind}:{last}"))
                })
                .collect();
            assert_eq!(found.join(" "), expected, "{doc:?}");
        }
    }

    #[test]
    fn br_tags_break_the_line() {
        for br in ["<br>", "<br/>", "<BR />"] {
            let (lines, _) = render_test(&format!("a{br}b"));
            assert_eq!(lines[0].spans[0].text, "a");
            assert_eq!(lines[1].spans[0].text, "b");
        }
        let (lines, _) = render_test("a<b>b</b>");
        assert_eq!(lines[0].spans.len(), 2);

        // The newline after the tag doesn't indent the next line
        for (doc, expected) in [
            ("a<br>\nb", ["a", "b"]),
            ("- a<br>\n  b", ["  • a", "    b"]),
            ("> a<br>\n> b", ["  ┃ a", "  ┃ b"]),
        ] {
            let (lines, _) = render_test(doc);
            let texts: Vec<String> = lines[..2].iter().map(line_text).collect();
            assert_eq!(texts, expected, "{doc:?}");
        }
    }

    #[test]
    fn long_list_items_render_in_linear_time() {
        // Compared with a paragraph, so that the speed of the machine doesn't
        // matter. Quadratic time makes the item hundreds of times slower.
        let text = "word *em* `c` more\n  ".repeat(10_000);
        let time = |doc: &str| {
            let start = std::time::Instant::now();
            render_test(doc);
            start.elapsed()
        };
        let paragraph = time(&text);
        let item = time(&format!("- {text}"));
        assert!(item < paragraph * 20, "{item:?}, paragraph {paragraph:?}");
    }

    #[test]
    fn ansi_color_set_before_a_code_block_reaches_into_it() {
        let (lines, _) = render_test("\x1b[31mred\n\n```\ncode\n```\n");
        assert_eq!(style_of(&lines, "code").fg, ansi(1));
    }

    #[test]
    fn ansi_reverse_swaps_colors() {
        let theme = Theme::dark();
        let (lines, _) = render_test("\x1b[7ma\x1b[27m b");
        assert_eq!(style_of(&lines, "a").fg, Some(theme.bg));
        assert_eq!(style_of(&lines, "a").bg, Some(theme.fg));
        assert_eq!(style_of(&lines, " b").bg, None);
    }

    #[test]
    fn task_offsets_point_into_the_source_with_its_ansi_sequences() {
        let source = "\x1b[1mTodo\x1b[0m\n\n- [ ] \x1b[31ma\x1b[0m\n- \x1b[32m[x]\x1b[0m b\n";
        let (lines, _) = render_test(source);
        let brackets: Vec<&str> = lines
            .iter()
            .filter_map(|l| match l.meta {
                LineMeta::TaskItem { bracket_offset, .. } => {
                    Some(&source[bracket_offset..bracket_offset + 3])
                }
                _ => None,
            })
            .collect();
        assert_eq!(brackets, ["[ ]", "[x]"]);
    }

    // ── Labels ──────────────────────────────────────────────────────────────

    /// Renders `input` and returns its visible text, with labels in braces.
    fn labelled_with(input: &str, labels: LabelSet) -> String {
        let theme = Theme::dark();
        let options = RenderOptions {
            labels,
            ..Default::default()
        };
        let (lines, info) = render(input, 80, &theme, &options);
        let mut out = String::new();
        for span in lines.iter().flat_map(|line| &line.spans) {
            match span.style.label {
                Some(label) => {
                    let (fg, bg) = options.labels.colors(info.reminders[label].label, &theme);
                    assert_eq!((span.style.fg, span.style.bg), (Some(fg), Some(bg)));
                    out.push_str(&format!("{{{}}}", span.text));
                }
                None => out.push_str(&span.text),
            }
        }
        out.trim().to_string()
    }

    fn labelled(input: &str) -> String {
        labelled_with(input, LabelSet::default())
    }

    #[test]
    fn labels_get_their_own_style() {
        assert_eq!(labelled("TODO: write this"), "{TODO:} write this");
        assert_eq!(labelled("a FIXME: b"), "a {FIXME:} b");
        assert_eq!(labelled("**LATER:** b"), "{LATER:} b");
        assert_eq!(labelled("> WONTFIX: b"), "┃ {WONTFIX:} b");
        assert_eq!(labelled("- TODO: a\n- b"), "• {TODO:} a  • b");
        assert_eq!(labelled("todo: a TODO b"), "todo: a TODO b");
    }

    #[test]
    fn label_kinds_have_different_colors() {
        let theme = Theme::dark();
        let (lines, _) = render(
            "TODO: a FIXME: b LATER: c WONTFIX: d",
            80,
            &theme,
            &RenderOptions::default(),
        );
        let colors: Vec<Color> = lines
            .iter()
            .flat_map(|line| &line.spans)
            .filter(|span| span.style.label.is_some())
            .filter_map(|span| span.style.bg)
            .collect();
        assert_eq!(
            colors,
            [
                theme.label_todo_bg,
                theme.label_fixme_bg,
                theme.label_note_bg,
                theme.label_muted_bg
            ]
        );
    }

    #[test]
    fn labels_work_next_to_other_styling() {
        // The label keeps its color inside a highlight, and both end properly
        assert_eq!(labelled("==a TODO: b== c"), "a {TODO:} b c");
        assert_eq!(highlighted("==a TODO: b== c"), "[a ]TODO:[ b] c");
        assert_eq!(labelled("TODO: ==a=="), "{TODO:} a");
        // Escape sequences inside and around a label
        assert_eq!(labelled("TO\x1b[31mDO: a\x1b[0m"), "{TODO:} a");
        assert_eq!(labelled("\x1b[31mTODO:\x1b[0m a"), "{TODO:} a");
        assert_eq!(labelled("a &amp; TODO: b"), "a & {TODO:} b");
    }

    #[test]
    fn labels_work_in_tables_headings_and_links() {
        let table = labelled("| TODO: a | b |\n|---|---|\n| c | FIXME: d |");
        assert!(table.contains("{TODO:} a"), "{table}");
        assert!(table.contains("{FIXME:} d"), "{table}");

        let (lines, _) = render(
            "# TODO: title\n\n[FIXME: link](https://example.com)",
            80,
            &Theme::dark(),
            &RenderOptions::default(),
        );
        assert!(lines.iter().any(
            |line| matches!(&line.meta, LineMeta::Heading { text, .. } if text == "TODO: title")
        ));
        let label = lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.text == "FIXME:")
            .unwrap();
        assert!(label.style.label.is_some());
        assert_eq!(label.style.link_url.as_deref(), Some("https://example.com"));
    }

    #[test]
    fn code_has_no_labels() {
        for input in ["`TODO: a`", "```\nTODO: a\n```", "```rust\n// TODO: a\n```"] {
            assert!(!labelled(input).contains('{'), "{input:?}");
        }
    }

    #[test]
    fn labels_survive_wrapping() {
        let input = format!("{} TODO: b", "word ".repeat(20));
        let (lines, _) = render(&input, 40, &Theme::dark(), &RenderOptions::default());
        let wrapped = crate::style::wrap_lines(&lines, 40);
        assert!(wrapped.len() > 1);
        let labels: Vec<&str> = wrapped
            .iter()
            .flat_map(|line| &line.spans)
            .filter(|span| span.style.label.is_some())
            .map(|span| span.text.as_str())
            .collect();
        assert_eq!(labels.concat(), "TODO:");
    }

    #[test]
    fn no_labels_renders_plain_text() {
        assert_eq!(labelled_with("TODO: a", LabelSet::none()), "TODO: a");
    }

    // ── Highlight ───────────────────────────────────────────────────────────

    /// Renders `input` and returns its visible text, with highlighted parts
    /// in square brackets.
    fn highlighted(input: &str) -> String {
        let theme = Theme::dark();
        let (lines, _) = render(input, 80, &theme, &RenderOptions::default());
        let mut out = String::new();
        let mut on = false;
        for line in &lines {
            for span in &line.spans {
                let highlight = span.style.bg == Some(theme.highlight_bg);
                if highlight != on {
                    out.push(if highlight { '[' } else { ']' });
                    on = highlight;
                }
                out.push_str(&span.text);
            }
        }
        if on {
            out.push(']');
        }
        out.trim().to_string()
    }

    #[test]
    fn highlight_replaces_delimiters_with_background() {
        for (input, expected) in [
            ("a ==b c== d", "a [b c] d"),
            ("==a== and ==b==", "[a] and [b]"),
            ("==a\nb==", "[a b]"),
            ("(==a==).", "([a])."),
            ("これは==重要==です", "これは[重要]です"),
            (r"\\==a==", r"\[a]"),
            // Not told apart from operators that are spaced like delimiters
            ("if a ==b && c== d", "if a [b && c] d"),
            // Across and inside other inline elements
            ("==a **b** c==", "[a b c]"),
            ("**a ==b== c**", "a [b] c"),
            ("==**a**==", "[a]"),
            ("==[a](u) `b` $c$==", "[a `b` c]"),
            ("==a **==b==** c== d", "[a b c] d"),
            // In other blocks
            ("> ==a==", "┃ [a]"),
            ("- ==a==\n- b", "• [a]  • b"),
            ("---\nk: ==v==\n---\n\n==a==", "k: ==v==[a]"),
        ] {
            assert_eq!(highlighted(input), expected, "{input:?}");
        }
    }

    #[test]
    fn unmatched_or_literal_equal_signs_are_kept() {
        for input in [
            "a == b == c",
            "a==b and c==d",
            "x==1.0 y==2.0",
            "==a",
            "a==",
            "== a ==",
            "===a===",
            "====",
            "`==a==`",
            "<https://e.com/?==a==>",
        ] {
            let expected = input.trim_matches(['<', '>']);
            assert_eq!(highlighted(input), expected, "{input:?}");
        }
        assert_eq!(highlighted(r"\==a=="), "==a==");
        assert_eq!(highlighted("&equals;=a=="), "==a==");
        assert_eq!(highlighted("**==a** b=="), "==a b==");
        assert_eq!(highlighted("==a\n\nb=="), "==ab==");
        assert_eq!(highlighted("- ==a\n- b=="), "• ==a  • b==");
        assert!(!highlighted("```\n==a==\n```").contains('['));
    }

    #[test]
    fn highlight_in_heading_is_not_part_of_its_text() {
        let (lines, _) = render_test("## a ==b==");
        assert!(
            lines
                .iter()
                .any(|l| matches!(&l.meta, LineMeta::Heading { text, .. } if text == "a b"))
        );
    }

    #[test]
    fn highlight_works_in_tables() {
        let text = highlighted("| ==a== | b |\n|---|---|\n| c | ==d e== |");
        assert!(text.contains("[a]") && text.contains("[d e]"), "{text}");
    }

    // ── Frontmatter ─────────────────────────────────────────────────────────

    #[test]
    fn yaml_frontmatter_renders_one_entry_per_line() {
        let input = "---\ntitle: Doc\nauthor: Foobar\ntags:\n  - one\n  - two\n---\n\nBody";
        let (lines, _) = render_test(input);
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        assert_eq!(texts[0], "title: Doc");
        assert_eq!(texts[1], "author: Foobar");
        assert_eq!(texts[2], "tags:");
        assert_eq!(texts[3], "  • one");
        assert_eq!(texts[4], "  • two");
        assert!(texts.iter().any(|t| t == "Body"));
    }

    #[test]
    fn yaml_frontmatter_produces_no_slide_break() {
        let input = "---\ntitle: Doc\n---\n\nBody";
        let (lines, _) = render_test(input);
        assert!(!lines.iter().any(|l| matches!(l.meta, LineMeta::SlideBreak)));
    }

    #[test]
    fn yaml_frontmatter_text_matches_source() {
        let source = [
            "url: https://example.com/a",
            "time: 12:30",
            "url:https://example.com",
            "aligned:   value",
            "\"my key\": v",
            "my key: v",
            "# note: comment",
            "desc: |",
            "  see http://a.b/c",
            "  note:this",
            "empty:",
        ];
        let input = format!("---\n{}\n---\n\nBody", source.join("\n"));
        let (lines, _) = render_test(&input);
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        assert_eq!(texts[..source.len()], source);
        assert!(
            lines[..source.len()]
                .iter()
                .all(|l| l.spans.iter().all(|s| !s.text.is_empty()))
        );
    }

    #[test]
    fn yaml_frontmatter_list_items_keep_their_colons() {
        let input = "---\n- https://example.com/a\n- 12:30\n- foo:bar\n-   name: x\n---\n\nBody";
        let (lines, _) = render_test(input);
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        assert_eq!(
            texts[..4],
            [
                "• https://example.com/a",
                "• 12:30",
                "• foo:bar",
                "•   name: x"
            ]
        );
    }

    #[test]
    fn toml_frontmatter_styles_keys_and_keeps_text() {
        let source = [
            "title = \"Doc\"",
            "url=\"https://example.com\"",
            "[extra]",
            "tags = [",
            "  \"a = b\",",
            "]",
        ];
        let input = format!("+++\n{}\n+++\n\nBody", source.join("\n"));
        let (lines, _) = render_test(&input);
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        assert_eq!(texts[..source.len()], source);

        let key_color = Some(Theme::dark().json_key);
        assert_eq!(lines[0].spans[0].text, "title");
        assert_eq!(lines[0].spans[0].style.fg, key_color);
        assert_eq!(lines[1].spans[0].text, "url");
        assert_eq!(lines[1].spans[0].style.fg, key_color);
    }

    #[test]
    fn split_yaml_entry_only_splits_on_mapping_colons() {
        assert_eq!(split_yaml_entry("a: b: c", true), Some(("a", ":", " b: c")));
        assert_eq!(split_yaml_entry("a:", false), Some(("a", ":", "")));
        assert_eq!(
            split_yaml_entry("ns:key: v", false),
            Some(("ns:key", ":", " v"))
        );
        assert_eq!(
            split_yaml_entry("\"a: \\\"b\": c", false),
            Some(("\"a: \\\"b\"", ":", " c"))
        );
        assert_eq!(
            split_yaml_entry("my key: v", true),
            Some(("my key", ":", " v"))
        );
        for text in [
            "https://x.io",
            "12:30",
            "\"a: b\"",
            "\"a: b",
            ": v",
            "{a: 1}",
            "# a: b",
        ] {
            assert_eq!(split_yaml_entry(text, true), None, "{text}");
        }
        assert_eq!(split_yaml_entry("wrapped text: more", false), None);
    }

    #[test]
    fn split_toml_entry_accepts_bare_and_quoted_keys() {
        assert_eq!(split_toml_entry("a.b = 1"), Some(("a.b", " =", " 1")));
        assert_eq!(
            split_toml_entry("\"a = b\"=1"),
            Some(("\"a = b\"", "=", "1"))
        );
        for text in ["[table]", "\"a = b\",", "# a = b", "= 1", "plain"] {
            assert_eq!(split_toml_entry(text), None, "{text}");
        }
    }

    #[test]
    fn frontmatter_accepts_crlf_line_endings() {
        let (lines, _) = render_test("---\r\ntitle: Doc\r\n---\r\n\r\nBody");
        assert_eq!(line_text(&lines[0]), "title: Doc");
    }

    #[test]
    fn empty_or_unclosed_frontmatter_is_a_rule() {
        for input in ["---\n---\n\nBody", "---\ntitle: x\n\nnever closed"] {
            let (lines, _) = render_test(input);
            assert!(matches!(lines[0].meta, LineMeta::SlideBreak), "{input:?}");
        }
    }

    #[test]
    fn leading_rule_without_blank_line_is_frontmatter() {
        // A deck that opens with `---` needs a blank line after it
        let (lines, _) = render_test("---\n# One\n---\n\n# Two");
        assert_eq!(line_text(&lines[0]), "# One");

        let (lines, _) = render_test("---\n\n# One\n\n---\n\n# Two");
        let breaks = lines
            .iter()
            .filter(|l| matches!(l.meta, LineMeta::SlideBreak))
            .count();
        assert_eq!(breaks, 2);
        assert!(lines.iter().any(|l| line_text(l) == "One"));
    }

    #[test]
    fn rules_after_the_first_line_are_not_frontmatter() {
        let count_breaks = |input: &str| {
            let (lines, _) = render_test(input);
            assert!(
                !lines.iter().any(|l| line_text(l).contains("##")),
                "{input:?}"
            );
            lines
                .iter()
                .filter(|l| matches!(l.meta, LineMeta::SlideBreak))
                .count()
        };
        let deck = "# One\n\n---\n## Two\n- point\n---\n## Three\n";
        assert_eq!(count_breaks(deck), 2);
        // Also when the deck itself has frontmatter
        assert_eq!(count_breaks(&format!("---\ntitle: x\n---\n{deck}")), 2);
        assert_eq!(count_breaks("---\na: 1\n---\n\n---\n## Two\n\n---\n"), 2);
        // A blank first line already makes it a rule
        assert_eq!(count_breaks("\n---\n## One\n\n---\n"), 2);
        assert_eq!(count_breaks("Intro\n\n+++\na = 1\n+++\n"), 0);
    }

    #[test]
    fn body_after_frontmatter_matches_body_alone() {
        // Task checkboxes look their source position up in the whole document
        let body = "# Title\n\n- [ ] todo\n- [x] done\n\n[a][r] é\n\n[r]: https://x.io\n";
        let (alone, _) = render_test(body);
        for front in [
            "---\ntitle: é\n---\n",
            "---\r\ntitle: x\r\n---  \r\n",
            "+++\na = 1\n+++\n",
        ] {
            let source = format!("{front}{body}");
            let (lines, _) = render_test(&source);
            let tail = &lines[lines.len() - alone.len()..];
            for (line, expected) in tail.iter().zip(&alone) {
                assert_eq!(line_text(line), line_text(expected));
            }
            let brackets: Vec<&str> = lines
                .iter()
                .filter_map(|l| match l.meta {
                    LineMeta::TaskItem { bracket_offset, .. } => {
                        Some(&source[bracket_offset..bracket_offset + 3])
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(brackets, ["[ ]", "[x]"]);
        }
    }

    #[test]
    fn yaml_frontmatter_keeps_blank_lines() {
        let (lines, _) = render_test("---\na: |\n  x\n\n\n  y\nb: 2\n---\n\nBody");
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        assert_eq!(
            texts[..8],
            ["a: |", "  x", "", "", "  y", "b: 2", "", "Body"]
        );
    }

    #[test]
    fn yaml_frontmatter_recognizes_every_list_marker() {
        let (lines, _) = render_test("---\n-\tx\n-\n  name: y\n- \n-5\n--flag\n---\n\nBody");
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        assert_eq!(texts[..6], ["•\tx", "•", "  name: y", "• ", "-5", "--flag"]);
        assert!(
            lines
                .iter()
                .all(|l| l.spans.iter().all(|s| !s.text.is_empty()))
        );
    }

    // ── Headings ────────────────────────────────────────────────────────────

    #[test]
    fn h1_produces_heading_meta() {
        let (lines, _) = render_test("# Hello");
        let heading = lines
            .iter()
            .find(|l| matches!(&l.meta, LineMeta::Heading { level: 1, .. }));
        let heading = heading.expect("expected LineMeta::Heading level 1");
        let LineMeta::Heading { text, .. } = &heading.meta else {
            panic!("expected LineMeta::Heading");
        };
        assert_eq!(text, "Hello");
    }

    #[test]
    fn h2_produces_heading_meta() {
        let (lines, _) = render_test("## Section");
        let heading = lines
            .iter()
            .find(|l| matches!(&l.meta, LineMeta::Heading { level: 2, .. }));
        let heading = heading.expect("expected LineMeta::Heading level 2");
        let LineMeta::Heading { text, .. } = &heading.meta else {
            panic!("expected LineMeta::Heading");
        };
        assert_eq!(text, "Section");
    }

    #[test]
    fn multiple_heading_levels() {
        let (lines, _) = render_test("# H1\n## H2\n### H3\n#### H4\n##### H5\n###### H6");
        let levels: Vec<u8> = lines
            .iter()
            .filter_map(|l| match &l.meta {
                LineMeta::Heading { level, .. } => Some(*level),
                _ => None,
            })
            .collect();
        assert_eq!(levels, vec![1, 2, 3, 4, 5, 6]);
    }

    fn assert_table_fits(input: &str, width: usize) {
        let (lines, _) = render(input, width, &Theme::dark(), &RenderOptions::default());
        assert!(line_text(&lines[0]).ends_with('╮'));
        for line in lines.iter().filter(|line| !line.spans.is_empty()) {
            assert_eq!(line.display_width(), width, "{}", line_text(line));
        }
    }

    #[test]
    fn table_wrap_accounts_for_short_column_minimum() {
        let input = "| ID | Description |\n| --- | --- |\n| 12 | Something long enough to wrap onto another line |";
        assert_table_fits(input, 31);
    }

    #[test]
    fn table_wrap_accounts_for_minimum_at_natural_width_boundary() {
        let input = "| A | LongName |\n| --- | --- |\n| b | value |";
        assert_table_fits(input, 18);
    }

    #[test]
    fn table_wrap_reserves_minimum_for_later_flexible_columns() {
        let input = format!(
            "| Main | Secondary | Tertiary |\n| --- | --- | --- |\n| {} | second | third |",
            "x".repeat(200)
        );
        assert_table_fits(&input, 32);
    }

    #[test]
    fn table_wrap_keeps_wide_characters_inside_odd_width_columns() {
        let input = format!(
            "| ID | Text |\n| --- | --- |\n| 12 | {} |",
            "漢字".repeat(20)
        );
        assert_table_fits(&input, 23);
    }

    #[test]
    fn table_that_fits_retains_natural_widths() {
        let input = "| ID | Name |\n| --- | --- |\n| 12 | Ada |";
        let (lines, _) = render_test(input);
        assert_eq!(line_text(&lines[0]), "  ╭─────┬──────╮");
        assert_eq!(line_text(&lines[1]), "  │ ID  │ Name │");
    }

    #[test]
    fn scrolling_table_wraps_only_long_text() {
        // Everything fits
        assert_eq!(scrolling_column_widths(&[4, 10], 80), [4, 10]);
        // Too wide together, but no cell is long
        assert_eq!(scrolling_column_widths(&[30; 5], 80), [30; 5]);
        // One or two columns of prose fill the display exactly
        assert_eq!(scrolling_column_widths(&[200], 80), [74]);
        assert_eq!(scrolling_column_widths(&[4, 200], 80), [4, 67]);
        assert_eq!(scrolling_column_widths(&[200, 200], 80), [35, 36]);
        assert_eq!(scrolling_column_widths(&[200, 36, 3], 80), [35, 35, 3]);
        assert_eq!(scrolling_column_widths(&[3], 0), [3]);
    }

    #[test]
    fn scrolling_table_keeps_cells_on_one_line() {
        let cells = ["some words that fit"; 8].join(" | ");
        let input = format!("| {cells} |\n|{}\n| {cells} |", "---|".repeat(8));
        let res = SyntectRes::load();
        let scrolling = RenderOptions {
            overflow: Overflow::Scroll,
            ..Default::default()
        };
        let (lines, _) = render_with(&input, 60, &Theme::dark(), &scrolling, &res);
        let rows: Vec<&Line> = lines.iter().filter(|l| l.is_grid()).collect();
        assert_eq!(rows.len(), 5);
        assert!(rows.iter().all(|l| l.display_width() == 3 + 22 * 8));
        assert_eq!(line_text(rows[3]).matches("some words that fit").count(), 8);
    }

    // ── Code blocks ─────────────────────────────────────────────────────────

    #[test]
    fn code_block_tracked_in_document_info() {
        let input = "```rust\nfn main() {}\n```";
        let (_, doc_info) = render_test(input);
        assert_eq!(doc_info.code_blocks.len(), 1);
        assert_eq!(doc_info.code_blocks[0].language, "rust");
        assert!(doc_info.code_blocks[0].content.contains("fn main()"));
    }

    #[test]
    fn code_block_lines_have_in_code_block_meta() {
        let input = "```\nhello\nworld\n```";
        let (lines, _) = render_test(input);
        let code_lines: Vec<_> = lines
            .iter()
            .filter(|l| matches!(l.meta, LineMeta::CodeContent { .. }))
            .collect();
        assert!(!code_lines.is_empty(), "expected CodeContent meta lines");
    }

    #[test]
    fn multiple_code_blocks_tracked() {
        let input = "```python\nprint(1)\n```\n\n```js\nconsole.log(2)\n```";
        let (_, doc_info) = render_test(input);
        assert_eq!(doc_info.code_blocks.len(), 2);
        assert_eq!(doc_info.code_blocks[0].language, "python");
        assert_eq!(doc_info.code_blocks[1].language, "js");
    }

    // ── Image placeholders ──────────────────────────────────────────────────

    #[test]
    fn image_produces_placeholder_lines() {
        let input = "![alt text](http://example.com/img.png)";
        let (lines, _) = render_test(input);
        let image_lines: Vec<_> = lines
            .iter()
            .filter(|l| matches!(&l.meta, LineMeta::Image { .. }))
            .collect();
        assert_eq!(
            image_lines.len(),
            crate::image::IMAGE_ROWS,
            "expected IMAGE_ROWS placeholder lines"
        );
        // Check URL and alt are propagated
        let LineMeta::Image {
            url,
            alt,
            row,
            total_rows,
        } = &image_lines[0].meta
        else {
            panic!("expected LineMeta::Image");
        };
        assert_eq!(url, "http://example.com/img.png");
        assert_eq!(alt, "alt text");
        assert_eq!(*row, 0);
        assert_eq!(*total_rows, crate::image::IMAGE_ROWS);
    }

    #[test]
    fn image_without_alt_gets_default() {
        let input = "![](http://example.com/img.png)";
        let (lines, _) = render_test(input);
        let image_line = lines
            .iter()
            .find(|l| matches!(&l.meta, LineMeta::Image { .. }));
        let image_line = image_line.expect("expected LineMeta::Image");
        let LineMeta::Image { alt, .. } = &image_line.meta else {
            panic!("expected LineMeta::Image");
        };
        assert_eq!(alt, "image");
    }

    // ── Lists ───────────────────────────────────────────────────────────────

    #[test]
    fn unordered_list_has_bullets() {
        let input = "- item one\n- item two";
        let (lines, _) = render_test(input);
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        let bullet_lines: Vec<_> = texts.iter().filter(|t| t.contains('•')).collect();
        assert_eq!(bullet_lines.len(), 2);
    }

    #[test]
    fn ordered_list_has_numbers() {
        let input = "1. first\n2. second";
        let (lines, _) = render_test(input);
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        assert!(texts.iter().any(|t| t.contains("1.")));
        assert!(texts.iter().any(|t| t.contains("2.")));
    }

    // ── Blockquotes ─────────────────────────────────────────────────────────

    fn wrapped_text(input: &str, width: usize) -> Vec<String> {
        let res = SyntectRes::load();
        let (lines, _) = render_with(
            input,
            width,
            &Theme::dark(),
            &RenderOptions::default(),
            &res,
        );
        let wrapped = crate::style::wrap_lines(&lines, width);
        for line in &wrapped {
            assert!(line.display_width() <= width, "{:?}", line_text(line));
        }
        let mut text: Vec<String> = wrapped.iter().map(line_text).collect();
        while text.last().is_some_and(|l| l.trim().is_empty()) {
            text.pop();
        }
        text
    }

    #[test]
    fn wrapped_list_items_align_with_their_text() {
        for (input, expected) in [
            ("- aaaa bbbb cccc", vec!["  • aaaa bbbb", "    cccc"]),
            ("10. aaaa bbbb", vec!["  10. aaaa", "      bbbb"]),
            ("- [ ] aaaa bbbb cccc", vec!["  ○ aaaa bbbb", "    cccc"]),
            ("1. [x] aa bbbb cc", vec!["  1. ✓ aa bbbb", "       cc"]),
            ("- **aaaa** bbbb `cc`", vec!["  • aaaa bbbb", "    `cc`"]),
            // Words that don't fit break next to the marker
            ("- aaaabbbbccccdddd", vec!["  • aaaabbbbcc", "    ccdddd"]),
            ("- 你好世界测试", vec!["  • 你好世界测", "    试"]),
        ] {
            assert_eq!(wrapped_text(input, 14), expected, "{input:?}");
        }
    }

    #[test]
    fn wrapped_nested_and_quoted_list_items_align() {
        assert_eq!(
            wrapped_text("- aaaa bbbb cccc dddd\n  - eeee ffff gggg", 20),
            [
                "  • aaaa bbbb cccc",
                "    dddd",
                "      • eeee ffff",
                "        gggg"
            ]
        );
        assert_eq!(
            wrapped_text("> - aaaa bbbb cccc", 18),
            ["  ┃   • aaaa bbbb", "  ┃     cccc"]
        );
    }

    #[test]
    fn later_lines_of_a_list_item_align_with_the_first() {
        assert_eq!(
            wrapped_text("- one  \n  two\n\n  three four five\n\nsix", 14),
            [
                "  • one",
                "    two",
                "",
                "    three four",
                "    five",
                "",
                "six"
            ]
        );
        // The bar of a quote inside an item stays at the margin, and so does
        // its text.
        assert_eq!(
            wrapped_text("- one\n\n  > two", 14),
            ["  • one", "", "  ┃ two"]
        );
    }

    #[test]
    fn deeply_nested_list_items_use_the_full_width_when_narrow() {
        assert_eq!(
            wrapped_text("- a\n  - b\n    - cc dd ee\n\n      ff gg hh ii", 16),
            [
                "  • a",
                "      • b",
                "          • cc",
                "dd ee",
                "",
                "ff gg hh ii"
            ]
        );
    }

    // ── Definition lists ────────────────────────────────────────────────────

    #[test]
    fn definition_lists_indent_definitions_below_their_term() {
        for (input, expected) in [
            (
                "Term\n: aaaa bbbb cccc\n: dd\n\nNext\n:   ee",
                vec![
                    "Term",
                    "  : aaaa bbbb",
                    "    cccc",
                    "  : dd",
                    "",
                    "Next",
                    "  : ee",
                ],
            ),
            // Several terms, and a lazy continuation line
            ("A\nB\n: c\nd\n\ne", vec!["A", "B", "  : c d", "", "e"]),
            (
                "A\n\n: b\n\n  c\n\nd",
                vec!["A", "  : b", "", "    c", "", "d"],
            ),
        ] {
            assert_eq!(wrapped_text(input, 14), expected, "{input:?}");
        }

        let (lines, _) = render_test("Term *x*\n: def");
        assert!(style_of(&lines, "Term ").bold);
        assert!(style_of(&lines, "x").bold);
        assert!(!style_of(&lines, "def").bold);
    }

    #[test]
    fn definition_lists_nest_with_other_blocks() {
        for (input, expected) in [
            (
                "- a\n  : b\n    1. c\n       - d",
                vec!["  • a", "      : b", "          1. c", "              • d"],
            ),
            ("A\n: b\n  : c", vec!["A", "  : b", "      : c"]),
            ("> A\n> : b", vec!["  ┃ A", "  ┃   : b"]),
            (
                "- a\n\n  > B\n  > : c",
                vec!["  • a", "", "  ┃ B", "  ┃   : c"],
            ),
            ("A\n: b\n  > c", vec!["A", "  : b", "  ┃ c"]),
        ] {
            assert_eq!(wrapped_text(input, 40), expected, "{input:?}");
        }

        // The text of a tight definition stays in front of a code block
        let text = wrapped_text("A\n: b\n  ```\n  c\n  ```", 60);
        assert_eq!(text[1], "  : b");
        assert!(text[3].contains("│ c"), "{text:?}");
    }

    #[test]
    fn colons_without_a_space_are_not_definitions() {
        for (input, expected) in [
            (":::note\na\n:::", ":::note a :::"),
            ("a\n:tada: b", "a :tada: b"),
            ("> a\n> :b", "  ┃ a :b"),
            ("`a\n:b`", "`a :b`"),
            ("$a\n:b$", "a\n:b"),
            ("a\x01\n: b", "a\x01 : b"),
        ] {
            assert_eq!(wrapped_text(input, 40), [expected], "{input:?}");
        }
        assert_eq!(highlighted("a\n:==b=="), "a :[b]");

        let (_, info) = render_test("```\na\n:b\n: c\n```");
        assert_eq!(info.code_blocks[0].content, "a\n:b\n: c\n");

        // Alignment rows of tables start with a colon, too
        let (lines, _) = render_test("a | b\n:-:|---\n:c | d");
        assert!(matches!(lines[0].meta, LineMeta::Table));
        assert!(line_text(&lines[3]).contains(":c"));
    }

    #[test]
    fn blockquote_produces_styled_output() {
        let input = "> quoted text";
        let (lines, _) = render_test(input);
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        assert!(texts.iter().any(|t| t.contains("quoted text")));
    }

    // ── Inline math ─────────────────────────────────────────────────────────

    #[test]
    fn render_math_basic_symbols() {
        let result = render_math("\\alpha + \\beta");
        assert!(result.contains('α'));
        assert!(result.contains('β'));
    }

    #[test]
    fn render_math_fractions() {
        let result = render_math("\\frac{a}{b}");
        assert_eq!(result, "a/b");
    }

    // ── Line numbers ────────────────────────────────────────────────────────

    #[test]
    fn line_numbers_enabled_adds_numbers_in_code_blocks() {
        let theme = Theme::dark();
        let input = "```\nfirst\nsecond\nthird\n```";
        let (lines_with, _) = render(
            input,
            80,
            &theme,
            &RenderOptions {
                line_numbers: true,
                ..Default::default()
            },
        );
        let (lines_without, _) = render(input, 80, &theme, &RenderOptions::default());
        // With line numbers, code block lines should contain "1", "2", "3"
        let code_text: String = lines_with
            .iter()
            .filter(|l| matches!(l.meta, LineMeta::CodeContent { .. }))
            .flat_map(|l| l.spans.iter().map(|s| s.text.as_str()))
            .collect();
        assert!(code_text.contains("1"), "expected line number 1");
        assert!(code_text.contains("2"), "expected line number 2");
        assert!(code_text.contains("3"), "expected line number 3");
        // With line numbers enabled, code lines should have more spans (the number prefix)
        let spans_with: usize = lines_with
            .iter()
            .filter(|l| matches!(l.meta, LineMeta::CodeContent { .. }))
            .map(|l| l.spans.len())
            .sum();
        let spans_without: usize = lines_without
            .iter()
            .filter(|l| matches!(l.meta, LineMeta::CodeContent { .. }))
            .map(|l| l.spans.len())
            .sum();
        assert!(
            spans_with > spans_without,
            "line numbers should add extra spans"
        );
    }
}
