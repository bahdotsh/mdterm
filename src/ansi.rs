//! ANSI escape sequences in the source, as colored command output has them.
//!
//! The sequences are taken out before the Markdown is parsed, as the parser
//! would read their `[` and `]` as syntax. The ones that set colors and text
//! attributes (SGR) come back as style on the text that followed them. The
//! rest, such as cursor movement and window titles, are dropped.

use std::borrow::Cow;

use crossterm::style::Color;

use crate::style::Style;
use crate::theme::Theme;

const ESC: char = '\x1b';

/// The colors and attributes set by the SGR sequences so far.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sgr {
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub reverse: bool,
}

impl Sgr {
    /// Lays this state over `style`. A color replaces the one `style` has; an
    /// attribute is added to the ones it has.
    pub fn apply(&self, style: &mut Style, theme: &Theme) {
        if let Some(fg) = self.fg {
            style.fg = Some(fg);
        }
        if let Some(bg) = self.bg {
            style.bg = Some(bg);
        }
        style.bold |= self.bold;
        style.dim |= self.dim;
        style.italic |= self.italic;
        style.underline |= self.underline;
        style.strikethrough |= self.strikethrough;
        if self.reverse {
            let fg = style.fg.unwrap_or(theme.fg);
            let bg = style.bg.unwrap_or(theme.bg);
            style.fg = Some(bg);
            style.bg = Some(fg);
        }
    }

    /// Applies the parameters of one SGR sequence (`ESC [ params m`). Codes
    /// with no counterpart here, such as blink, are skipped.
    fn apply_params(&mut self, params: &str) {
        let mut params = params.split(';');
        while let Some(param) = params.next() {
            // `38:2::r:g:b` keeps a color in one parameter, while
            // `38;2;r;g;b` spreads it over several
            let mut sub = param.split(':');
            let code = match sub.next() {
                None | Some("") => 0,
                Some(code) => match code.parse::<u16>() {
                    Ok(code) => code,
                    Err(_) => return,
                },
            };
            match code {
                0 => *self = Sgr::default(),
                1 => self.bold = true,
                2 => self.dim = true,
                3 => self.italic = true,
                // `4:0` is no underline, `4:3` a curly one
                4 => self.underline = sub.next() != Some("0"),
                7 => self.reverse = true,
                9 => self.strikethrough = true,
                21 => self.underline = true,
                22 => {
                    self.bold = false;
                    self.dim = false;
                }
                23 => self.italic = false,
                24 => self.underline = false,
                27 => self.reverse = false,
                29 => self.strikethrough = false,
                30..=37 => self.fg = Some(Color::AnsiValue((code - 30) as u8)),
                40..=47 => self.bg = Some(Color::AnsiValue((code - 40) as u8)),
                90..=97 => self.fg = Some(Color::AnsiValue((code - 90 + 8) as u8)),
                100..=107 => self.bg = Some(Color::AnsiValue((code - 100 + 8) as u8)),
                39 => self.fg = None,
                49 => self.bg = None,
                38 | 48 => {
                    let color = if param.contains(':') {
                        parse_color(&mut sub, true)
                    } else {
                        parse_color(&mut params, false)
                    };
                    // The parameters after a malformed color can't be told apart
                    let Some(color) = color else {
                        return;
                    };
                    if code == 38 {
                        self.fg = Some(color);
                    } else {
                        self.bg = Some(color);
                    }
                }
                _ => {}
            }
        }
    }
}

/// Parses what follows a `38` or `48`: `5;n` or `2;r;g;b`. The colon form may
/// have a color space before the channels, as in `2::r:g:b`.
fn parse_color<'a>(args: &mut impl Iterator<Item = &'a str>, colon: bool) -> Option<Color> {
    match args.next()? {
        "5" => Some(Color::AnsiValue(args.next()?.parse().ok()?)),
        "2" => {
            let channels: Vec<&str> = if colon {
                let all: Vec<&str> = args.collect();
                all[all.len().checked_sub(3)?..].to_vec()
            } else {
                args.take(3).collect()
            };
            let [r, g, b] = channels[..] else {
                return None;
            };
            Some(Color::Rgb {
                r: r.parse().ok()?,
                g: g.parse().ok()?,
                b: b.parse().ok()?,
            })
        }
        _ => None,
    }
}

/// A place in the stripped text where escape sequences were.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Change {
    /// Byte offset in the stripped text of the character the sequences preceded.
    pub offset: usize,
    /// The state from here on.
    pub sgr: Sgr,
    /// Bytes of escape sequences removed up to here.
    removed: usize,
}

pub struct Stripped<'a> {
    /// The input without its escape sequences.
    pub text: Cow<'a, str>,
    /// Sorted by offset, at most one per offset.
    pub changes: Vec<Change>,
}

/// Takes the escape sequences out of `input`.
pub fn strip(input: &str) -> Stripped<'_> {
    if !input.contains(ESC) {
        return Stripped {
            text: Cow::Borrowed(input),
            changes: Vec::new(),
        };
    }

    let mut text = String::with_capacity(input.len());
    let mut changes: Vec<Change> = Vec::new();
    let mut sgr = Sgr::default();
    let mut removed = 0;
    let mut rest = input;
    while let Some(at) = rest.find(ESC) {
        text.push_str(&rest[..at]);
        let (sequence, after) = rest[at..].split_at(sequence_len(&rest[at..]));
        if let Some(params) = sgr_params(sequence) {
            sgr.apply_params(params);
        }
        removed += sequence.len();
        let change = Change {
            offset: text.len(),
            sgr,
            removed,
        };
        match changes.last_mut() {
            Some(last) if last.offset == change.offset => *last = change,
            _ => changes.push(change),
        }
        rest = after;
    }
    text.push_str(rest);

    Stripped {
        text: Cow::Owned(text),
        changes,
    }
}

/// Maps a byte offset in the stripped text to the same place in the input.
pub fn original_offset(changes: &[Change], offset: usize) -> usize {
    let before = changes.partition_point(|c| c.offset <= offset);
    let removed = before.checked_sub(1).map_or(0, |i| changes[i].removed);
    offset + removed
}

/// Length in bytes of the escape sequence `text` starts with (ECMA-48). A
/// sequence that is cut short ends where it stops being valid.
fn sequence_len(text: &str) -> usize {
    let bytes = text.as_bytes();
    let skip = |from: usize, range: std::ops::RangeInclusive<u8>| {
        from + bytes[from..]
            .iter()
            .take_while(|b| range.contains(b))
            .count()
    };
    match bytes.get(1) {
        // Control sequence: parameters, intermediates, one final byte
        Some(b'[') => {
            let end = skip(skip(2, 0x30..=0x3f), 0x20..=0x2f);
            match bytes.get(end) {
                Some(0x40..=0x7e) => end + 1,
                _ => end,
            }
        }
        // Strings such as a window title or a hyperlink (OSC), which run up to
        // BEL or `ESC \`. They don't span lines, so an unterminated one doesn't
        // take the rest of the document with it.
        Some(b']' | b'P' | b'X' | b'^' | b'_') => {
            let line = text.find('\n').unwrap_or(text.len());
            match text[2..line].find(['\x07', ESC]) {
                Some(at) if bytes[2 + at] == 0x07 => 2 + at + 1,
                Some(at) if bytes.get(2 + at + 1) == Some(&b'\\') => 2 + at + 2,
                // Another sequence starts before this one has ended
                Some(at) => 2 + at,
                None => line,
            }
        }
        // Other escapes: intermediates and one final byte, as in `ESC ( B`
        Some(0x20..=0x7e) => {
            let end = skip(1, 0x20..=0x2f);
            match bytes.get(end) {
                Some(0x30..=0x7e) => end + 1,
                _ => end,
            }
        }
        _ => 1,
    }
}

/// The parameters of `sequence` if it is an SGR sequence. Private sequences
/// that also end in `m`, such as `ESC [ > 4 ; 2 m`, are not.
fn sgr_params(sequence: &str) -> Option<&str> {
    let params = sequence.strip_prefix("\x1b[")?.strip_suffix('m')?;
    params
        .bytes()
        .all(|b| b.is_ascii_digit() || b == b';' || b == b':')
        .then_some(params)
}

/// Walks text that is styled by offset, such as a code block, and cuts it where
/// the state changes.
pub struct Overlay<'a> {
    /// `(offset, state from there on)`, sorted by offset
    changes: &'a [(usize, Sgr)],
    state: Sgr,
}

impl<'a> Overlay<'a> {
    pub fn new(changes: &'a [(usize, Sgr)]) -> Self {
        Overlay {
            changes,
            state: Sgr::default(),
        }
    }

    /// Cuts `text`, which starts at `offset`, into pieces of one state each.
    /// Offsets must not go backwards from one call to the next.
    pub fn split<'t>(&mut self, mut offset: usize, mut text: &'t str) -> Vec<(&'t str, Sgr)> {
        let mut pieces = Vec::new();
        loop {
            while let Some(&(at, state)) = self.changes.first()
                && at <= offset
            {
                self.state = state;
                self.changes = &self.changes[1..];
            }
            let cut = self
                .changes
                .first()
                .and_then(|&(at, _)| text.split_at_checked(at - offset))
                .filter(|(_, after)| !after.is_empty());
            let Some((before, after)) = cut else {
                break;
            };
            pieces.push((before, self.state));
            offset += before.len();
            text = after;
        }
        if !text.is_empty() {
            pieces.push((text, self.state));
        }
        pieces
    }
}

/// The color of a 256-color palette entry, by xterm's defaults. A terminal uses
/// its own palette, so this is only for output that needs a fixed color.
pub fn palette_rgb(index: u8) -> (u8, u8, u8) {
    const BASE: [(u8, u8, u8); 16] = [
        (0, 0, 0),
        (205, 0, 0),
        (0, 205, 0),
        (205, 205, 0),
        (0, 0, 238),
        (205, 0, 205),
        (0, 205, 205),
        (229, 229, 229),
        (127, 127, 127),
        (255, 0, 0),
        (0, 255, 0),
        (255, 255, 0),
        (92, 92, 255),
        (255, 0, 255),
        (0, 255, 255),
        (255, 255, 255),
    ];
    match index {
        0..=15 => BASE[index as usize],
        16..=231 => {
            let cube = index - 16;
            let level = |step: u8| if step == 0 { 0 } else { 55 + 40 * step };
            (level(cube / 36), level(cube / 6 % 6), level(cube % 6))
        }
        _ => {
            let gray = 8 + 10 * (index - 232);
            (gray, gray, gray)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sgr(params: &str) -> Sgr {
        let mut sgr = Sgr::default();
        sgr.apply_params(params);
        sgr
    }

    #[test]
    fn text_without_escapes_is_borrowed() {
        let stripped = strip("plain *text*");
        assert!(matches!(stripped.text, Cow::Borrowed("plain *text*")));
        assert!(stripped.changes.is_empty());
    }

    #[test]
    fn sgr_sequences_become_changes() {
        let stripped = strip("a \x1b[31mred\x1b[0m b");
        assert_eq!(stripped.text, "a red b");
        let changes: Vec<_> = stripped.changes.iter().map(|c| (c.offset, c.sgr)).collect();
        assert_eq!(
            changes,
            [
                (
                    2,
                    Sgr {
                        fg: Some(Color::AnsiValue(1)),
                        ..Sgr::default()
                    }
                ),
                (5, Sgr::default()),
            ]
        );
    }

    #[test]
    fn adjacent_sequences_merge_into_one_change() {
        let stripped = strip("\x1b[1m\x1b[4m\x1b[32mx");
        assert_eq!(stripped.changes.len(), 1);
        assert_eq!(
            stripped.changes[0].sgr,
            Sgr {
                fg: Some(Color::AnsiValue(2)),
                bold: true,
                underline: true,
                ..Sgr::default()
            }
        );
    }

    #[test]
    fn other_sequences_are_dropped() {
        let input = concat!(
            "\x1b]0;title\x07a",
            "\x1b]8;;https://example.com\x1b\\b\x1b]8;;\x1b\\",
            "\x1b[2K\x1b[10;5Hc",
            "\x1b(B\x1b=d",
            "\x1b[?25l\x1b[>4;2me",
            "\x1b",
        );
        let stripped = strip(input);
        assert_eq!(stripped.text, "abcde");
        assert!(stripped.changes.iter().all(|c| c.sgr == Sgr::default()));
    }

    #[test]
    fn cut_short_sequences_keep_the_text_after_them() {
        assert_eq!(strip("a\x1b[31").text, "a");
        assert_eq!(strip("a\x1b[3\u{e9}b").text, "a\u{e9}b");
        assert_eq!(strip("\x1b]0;title\nnext").text, "\nnext");
        assert_eq!(strip("\x1b]0;title\x1b[1mbold").text, "bold");
    }

    #[test]
    fn sgr_codes() {
        assert_eq!(sgr(""), Sgr::default());
        assert!(sgr("1;3;4;9").bold);
        assert_eq!(sgr("1;2;22"), Sgr::default());
        assert_eq!(sgr("3;4;7;9;23;24;27;29"), Sgr::default());
        assert_eq!(sgr("31;42;39;49"), Sgr::default());
        assert_eq!(sgr("91").fg, Some(Color::AnsiValue(9)));
        assert_eq!(sgr("107").bg, Some(Color::AnsiValue(15)));
        assert!(sgr("4:3").underline);
        assert!(!sgr("4;4:0").underline);
        assert_eq!(sgr("31;0"), Sgr::default());
        // Unknown codes don't stop the ones after them
        assert!(sgr("5;1").bold);
    }

    #[test]
    fn extended_colors() {
        let rgb = Some(Color::Rgb { r: 1, g: 2, b: 3 });
        assert_eq!(sgr("38;5;208").fg, Some(Color::AnsiValue(208)));
        assert_eq!(sgr("48;5;17").bg, Some(Color::AnsiValue(17)));
        assert_eq!(sgr("38;2;1;2;3").fg, rgb);
        assert_eq!(sgr("38:2:1:2:3").fg, rgb);
        assert_eq!(sgr("48:2::1:2:3").bg, rgb);
        assert_eq!(sgr("38:5:208").fg, Some(Color::AnsiValue(208)));
        assert_eq!(
            sgr("38;5;208;1"),
            Sgr {
                fg: Some(Color::AnsiValue(208)),
                bold: true,
                ..Sgr::default()
            }
        );
        // Malformed colors change nothing
        assert_eq!(sgr("38;5"), Sgr::default());
        assert_eq!(sgr("38;2;1;2"), Sgr::default());
        assert_eq!(sgr("38;2;1;2;300"), Sgr::default());
        assert_eq!(sgr("38;9;1"), Sgr::default());
    }

    #[test]
    fn original_offset_counts_removed_sequences() {
        let input = "ab\x1b[31mcd\x1b[0m\x1b[1mef";
        let stripped = strip(input);
        assert_eq!(stripped.text, "abcdef");
        for (offset, ch) in stripped.text.char_indices() {
            let original = original_offset(&stripped.changes, offset);
            assert_eq!(input[original..].chars().next(), Some(ch));
        }
    }

    #[test]
    fn reverse_swaps_the_colors_in_effect() {
        let theme = Theme::dark();
        let mut style = Style {
            fg: Some(Color::AnsiValue(1)),
            ..Style::default()
        };
        sgr("7").apply(&mut style, &theme);
        assert_eq!(style.fg, Some(theme.bg));
        assert_eq!(style.bg, Some(Color::AnsiValue(1)));
    }

    #[test]
    fn overlay_cuts_text_at_changes() {
        let red = sgr("31");
        let changes = [(2, red), (4, Sgr::default()), (9, red)];
        let mut overlay = Overlay::new(&changes);
        assert_eq!(
            overlay.split(0, "abcdef"),
            [("ab", Sgr::default()), ("cd", red), ("ef", Sgr::default())]
        );
        assert_eq!(overlay.split(6, "ghi"), [("ghi", Sgr::default())]);
        assert_eq!(overlay.split(9, "jk"), [("jk", red)]);
    }

    #[test]
    fn palette_follows_xterm() {
        assert_eq!(palette_rgb(1), (205, 0, 0));
        assert_eq!(palette_rgb(16), (0, 0, 0));
        assert_eq!(palette_rgb(208), (255, 135, 0));
        assert_eq!(palette_rgb(231), (255, 255, 255));
        assert_eq!(palette_rgb(232), (8, 8, 8));
        assert_eq!(palette_rgb(255), (238, 238, 238));
    }
}
