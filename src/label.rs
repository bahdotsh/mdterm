//! Reminder labels such as `TODO:` and `FIXME:` in the text of a document.
//!
//! A label is a word from the `[labels]` table of the config file, followed by
//! a colon. The renderer gives it a background color.

use std::ops::Range;

use crossterm::style::Color;
use pulldown_cmark::{Event, Tag};

use crate::highlight;
use crate::theme::{Theme, contrast, parse_hex_color};

/// What a label is for. Themes have a color for each kind.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Todo,
    Fixme,
    Note,
    Muted,
}

const KINDS: &[(&str, Kind)] = &[
    ("todo", Kind::Todo),
    ("fixme", Kind::Fixme),
    ("note", Kind::Note),
    ("muted", Kind::Muted),
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Paint {
    Kind(Kind),
    /// A color from the config file, the same in every theme.
    Fixed(Color),
}

#[derive(Clone, Debug, PartialEq)]
struct Label {
    word: String,
    paint: Paint,
}

/// The labels to look for. Spans refer to one by its index, which fits a `u8`.
#[derive(Clone, Debug, PartialEq)]
pub struct LabelSet {
    labels: Vec<Label>,
}

impl Default for LabelSet {
    fn default() -> Self {
        let labels = [
            ("TODO", Kind::Todo),
            ("FIXME", Kind::Fixme),
            ("LATER", Kind::Note),
            ("WONTFIX", Kind::Muted),
        ];
        Self {
            labels: labels
                .into_iter()
                .map(|(word, kind)| Label {
                    word: word.to_string(),
                    paint: Paint::Kind(kind),
                })
                .collect(),
        }
    }
}

impl LabelSet {
    /// No labels, which turns the feature off.
    pub fn none() -> Self {
        Self { labels: Vec::new() }
    }

    /// Reads the `labels` entry of the config file: `false` for no labels, or a
    /// table of changes to the defaults.
    ///
    /// Invalid entries are reported in the returned warnings and change
    /// nothing, so one bad line never discards the rest.
    pub fn from_config(value: Option<&toml::Value>) -> (Self, Vec<String>) {
        let table = match value {
            None | Some(toml::Value::Boolean(true)) => return (Self::default(), Vec::new()),
            Some(toml::Value::Boolean(false)) => return (Self::none(), Vec::new()),
            Some(toml::Value::Table(table)) => table,
            Some(other) => {
                let warning = format!("expected false or a table of words, found {other}");
                return (Self::default(), vec![warning]);
            }
        };

        let mut set = Self::default();
        let mut warnings = Vec::new();
        for (word, value) in table {
            if !is_word(word) {
                warnings.push(format!(
                    "{word:?}: a word can only have letters, digits, '-' and '_'"
                ));
                continue;
            }
            let paint = match value {
                toml::Value::Boolean(false) => {
                    set.labels.retain(|label| label.word != *word);
                    continue;
                }
                toml::Value::String(name) => parse_paint(name),
                _ => None,
            };
            let Some(paint) = paint else {
                let kinds: Vec<&str> = KINDS.iter().map(|(name, _)| *name).collect();
                warnings.push(format!(
                    "{word}: expected false, a color like \"#ffcc00\" or one of {}, found {value}",
                    kinds.join(", ")
                ));
                continue;
            };
            if let Some(label) = set.labels.iter_mut().find(|label| label.word == *word) {
                label.paint = paint;
            } else if set.labels.len() <= usize::from(u8::MAX) {
                set.labels.push(Label {
                    word: word.clone(),
                    paint,
                });
            } else {
                warnings.push(format!("{word}: too many labels"));
            }
        }
        (set, warnings)
    }

    pub fn is_empty(&self) -> bool {
        self.labels.is_empty()
    }

    /// The word of a label, without its colon.
    #[cfg(test)]
    pub fn word(&self, label: u8) -> &str {
        self.labels
            .get(usize::from(label))
            .map_or("", |label| label.word.as_str())
    }

    /// The text and background colors of a label.
    pub fn colors(&self, label: u8, theme: &Theme) -> (Color, Color) {
        let paint = self.labels.get(usize::from(label)).map(|label| label.paint);
        debug_assert!(paint.is_some(), "label {label} is from another set");
        let bg = match paint {
            // The text color of the theme only suits the backgrounds of the theme
            Some(Paint::Fixed(color)) => return (readable_on(color), color),
            Some(Paint::Kind(Kind::Todo)) | None => theme.label_todo_bg,
            Some(Paint::Kind(Kind::Fixme)) => theme.label_fixme_bg,
            Some(Paint::Kind(Kind::Note)) => theme.label_note_bg,
            Some(Paint::Kind(Kind::Muted)) => theme.label_muted_bg,
        };
        (theme.label_fg, bg)
    }

    /// The label whose word ends `text`, as its index.
    ///
    /// A longer word wins over one it ends with, and a word that continues to
    /// the left (`XTODO`, `my_TODO`) is not a label.
    fn ending(&self, text: &str) -> Option<(u8, &str)> {
        self.labels
            .iter()
            .enumerate()
            .filter(|(_, label)| {
                text.strip_suffix(label.word.as_str())
                    .is_some_and(|before| !before.ends_with(is_word_char))
            })
            .max_by_key(|(_, label)| label.word.len())
            .map(|(i, label)| (i as u8, label.word.as_str()))
    }
}

/// Black or white, whichever is easier to read on `bg`.
fn readable_on(bg: Color) -> Color {
    let black = Color::Rgb { r: 0, g: 0, b: 0 };
    let white = Color::Rgb {
        r: 255,
        g: 255,
        b: 255,
    };
    if contrast(black, bg) >= contrast(white, bg) {
        black
    } else {
        white
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '-' || c == '_'
}

fn is_word(word: &str) -> bool {
    !word.is_empty() && word.chars().all(is_word_char)
}

fn parse_paint(name: &str) -> Option<Paint> {
    let kind = KINDS.iter().find(|(kind, _)| *kind == name);
    match kind {
        Some((_, kind)) => Some(Paint::Kind(*kind)),
        None => name
            .strip_prefix('#')
            // `parse_hex_color()` takes a `#` of its own
            .filter(|hex| !hex.starts_with('#'))
            .and_then(parse_hex_color)
            .map(Paint::Fixed),
    }
}

/// A label in the source, with its colon.
#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
    pub range: Range<usize>,
    pub label: u8,
}

/// The end of the bare URL whose scheme ends at `colon`, if there is one there.
///
/// Stops at characters a URL can't have, and at `|`, which ends a table cell.
fn url_end(source: &str, colon: usize) -> Option<usize> {
    let rest = &source[colon..];
    if !rest.starts_with("://") {
        return None;
    }
    let len = rest.find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '`' | '|'));
    Some(colon + len.unwrap_or(rest.len()))
}

/// Finds the labels in a parsed document, sorted by source offset.
///
/// Only prose has labels: code, metadata, bare URLs and the alternative text
/// of images are left alone, and so is text that differs from its source, such
/// as an entity.
pub fn find(source: &str, events: &[(Event, Range<usize>)], labels: &LabelSet) -> Vec<Mark> {
    let mut marks = Vec::new();
    if labels.is_empty() {
        return marks;
    }
    // Elements whose text is not shown as prose
    let mut skipped_depth = 0usize;
    // End of the last bare URL, which can span events
    let mut url = 0usize;

    for (event, range) in events {
        match event {
            Event::Start(tag) => {
                let skipped = highlight::is_literal(tag) || matches!(tag, Tag::Image { .. });
                if skipped_depth > 0 || skipped {
                    skipped_depth += 1;
                }
            }
            Event::End(_) => skipped_depth = skipped_depth.saturating_sub(1),
            Event::Text(text) if skipped_depth == 0 && source[range.clone()] == **text => {
                for (colon, _) in text.match_indices(':') {
                    // The word can start in the text before this event, as in
                    // `my_TODO:`, where the parser splits at the underscore
                    let end = range.start + colon;
                    if end < url {
                        continue;
                    }
                    if let Some(url_end) = url_end(source, end) {
                        url = url_end;
                        continue;
                    }
                    if let Some((label, word)) = labels.ending(&source[..end]) {
                        let start = end - word.len();
                        if start >= range.start {
                            marks.push(Mark {
                                range: start..end + 1,
                                label,
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }
    marks
}

#[cfg(test)]
mod tests {
    use super::*;
    use pulldown_cmark::{Options, Parser};

    fn config(toml: &str) -> (LabelSet, Vec<String>) {
        let table: toml::Table = toml.parse().unwrap();
        LabelSet::from_config(table.get("labels"))
    }

    /// The labels found in `input`, as the text of their marks.
    fn found_with(input: &str, labels: &LabelSet) -> Vec<String> {
        let events: Vec<_> = Parser::new_ext(input, Options::ENABLE_TABLES)
            .into_offset_iter()
            .collect();
        find(input, &events, labels)
            .into_iter()
            .map(|mark| {
                assert_eq!(
                    format!("{}:", labels.word(mark.label)),
                    input[mark.range.clone()]
                );
                input[mark.range].to_string()
            })
            .collect()
    }

    fn found(input: &str) -> Vec<String> {
        found_with(input, &LabelSet::default())
    }

    #[test]
    fn default_words_are_found_with_their_colon() {
        assert_eq!(
            found("TODO: a\n\nFIXME: b LATER: c\n\n- WONTFIX: d"),
            ["TODO:", "FIXME:", "LATER:", "WONTFIX:"]
        );
    }

    #[test]
    fn labels_are_found_inside_other_elements() {
        for input in [
            "# TODO: heading",
            "> TODO: quote",
            "**TODO:** bold",
            "(TODO: in brackets)",
            "| a |\n|---|\n| TODO: cell |",
            "[TODO: link](https://example.com)",
            "TODO:no space",
            "https://example.com/a:b TODO: after a URL",
            "| a | b |\n|---|---|\n|http://x|TODO: cell|",
        ] {
            assert_eq!(found(input), ["TODO:"], "{input:?}");
        }
    }

    #[test]
    fn other_spellings_are_not_labels() {
        for input in [
            "todo: a",
            "Todo: a",
            "TODO a",
            "TODO : a",
            "XTODO: a",
            "my_TODO: a",
            "my-TODO: a",
            "ÉTODO: a",
            "TODOS: a",
            "**TODO**: a",
        ] {
            assert!(found(input).is_empty(), "{input:?}");
        }
    }

    #[test]
    fn only_prose_has_labels() {
        for input in [
            "`TODO: a`",
            "```\nTODO: a\n```",
            "    TODO: a",
            "![TODO: a](image.png)",
            "<https://example.com/?TODO:1>",
            "http://TODO:8080/x",
            "https://example.com/?my_x=1&TODO:1:TODO:2",
            "TODO://x",
            "&#84;ODO: a",
        ] {
            assert!(found(input).is_empty(), "{input:?}");
        }
    }

    #[test]
    fn config_adds_changes_and_removes_words() {
        let (labels, warnings) =
            config("[labels]\nHACK = \"fixme\"\nBUG = \"#ff0000\"\nTODO = \"note\"\nLATER = false");
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            found_with("TODO: a HACK: b BUG: c LATER: d", &labels),
            ["TODO:", "HACK:", "BUG:"]
        );

        let theme = Theme::dark();
        let bg = |word: &str| {
            let label = labels.labels.iter().position(|l| l.word == word).unwrap();
            labels.colors(label as u8, &theme).1
        };
        assert_eq!(bg("TODO"), theme.label_note_bg);
        assert_eq!(bg("HACK"), theme.label_fixme_bg);
        assert_eq!(bg("BUG"), Color::Rgb { r: 255, g: 0, b: 0 });
        assert_eq!(bg("WONTFIX"), theme.label_muted_bg);
    }

    #[test]
    fn own_colors_are_readable_in_every_theme() {
        let (labels, _) = config("[labels]\nTODO = \"#ffff00\"\nFIXME = \"#000080\"");
        for theme in [Theme::dark(), Theme::light()] {
            for label in [0, 1] {
                let (fg, bg) = labels.colors(label, &theme);
                assert!(contrast(fg, bg) >= 4.5, "{fg:?} on {bg:?}");
            }
        }
    }

    #[test]
    fn words_can_have_underscores() {
        let (labels, _) = config("[labels]\nFIX_ME = \"fixme\"");
        assert_eq!(found_with("a FIX_ME: b", &labels), ["FIX_ME:"]);
    }

    #[test]
    fn longest_word_wins() {
        let (labels, _) = config("[labels]\nTO-DO = \"todo\"\nDO = \"note\"");
        let input = "TO-DO: a DO: b";
        let events: Vec<_> = Parser::new(input).into_offset_iter().collect();
        let words: Vec<&str> = find(input, &events, &labels)
            .iter()
            .map(|mark| labels.word(mark.label))
            .collect();
        assert_eq!(words, ["TO-DO", "DO"]);
    }

    #[test]
    fn labels_can_be_turned_off() {
        let (labels, warnings) = config("labels = false");
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(found_with("TODO: a", &labels).is_empty());

        assert_eq!(config("labels = true").0, LabelSet::default());
        assert_eq!(config("").0, LabelSet::default());
    }

    #[test]
    fn bad_entries_warn_and_keep_the_rest() {
        let (labels, warnings) = config(
            "[labels]\nHACK = \"fixme\"\nTODO = \"purple\"\nBUG = \"ff0000\"\nNOTE = true\nTWO = \"##ff0000\"\n\"A B\" = \"todo\"\n\"\" = \"todo\"",
        );
        assert_eq!(warnings.len(), 6, "{warnings:?}");
        assert!(warnings.iter().any(|w| w.starts_with("TODO: expected")));
        assert_eq!(
            found_with("TODO: a HACK: b BUG: c NOTE: d", &labels),
            ["TODO:", "HACK:"]
        );

        let (labels, warnings) = config("labels = 3");
        assert_eq!(warnings.len(), 1);
        assert_eq!(labels, LabelSet::default());
    }
}
