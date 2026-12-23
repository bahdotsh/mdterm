//! Sends frames to the terminal as cell diffs.
//!
//! The viewer draws every frame in full, document first and overlays on top.
//! Terminals without synchronized output (the Linux console, xterm, QTerminal,
//! ...) show those intermediate states, which is visible as flicker. So a frame
//! is drawn into memory, replayed onto a grid of cells, and only the cells that
//! differ from the previous frame are written, each at most once.

use std::borrow::Cow;
use std::io::{self, Write};
use std::rc::Rc;

use crossterm::{
    cursor::MoveTo,
    queue,
    style::{Attribute, Color, Print, SetAttribute, SetBackgroundColor, SetForegroundColor},
    terminal::{BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Stands for a part of an image in the Kitty protocol, see `image.rs`.
const KITTY_PLACEHOLDER: char = '\u{10EEEE}';

/// Where a frame goes on the terminal.
#[derive(Clone, Copy, PartialEq)]
pub struct Area {
    /// Blank columns to the left of the frame.
    pub left: u16,
    pub cols: u16,
    pub rows: u16,
    /// Columns of the terminal. Those past the frame are kept blank.
    pub term_cols: u16,
}

impl Area {
    /// Whether a column of the terminal belongs to the frame.
    pub fn contains_col(&self, term_col: u16) -> bool {
        (self.left..self.left + self.cols).contains(&term_col)
    }
}

/// What the terminal currently shows, as far as we know.
#[derive(Default)]
pub struct Screen {
    /// `None` if unknown, in which case the next frame is written in full.
    shown: Option<Grid>,
    /// Where the last frame went. What is shown can't be compared to a frame
    /// that goes elsewhere.
    area: Option<Area>,
}

impl Screen {
    /// Forgets what is on the terminal, so that the next frame repaints it all.
    pub fn invalidate(&mut self) {
        self.shown = None;
    }

    /// Brings the terminal from the previous frame to `frame`, a complete
    /// drawing of an `area.cols` x `area.rows` screen that starts at column 0.
    /// `prelude` is sent as is before it, for sequences that don't affect cells.
    pub fn present(
        &mut self,
        out: &mut impl Write,
        prelude: &[u8],
        frame: &[u8],
        area: Area,
    ) -> io::Result<()> {
        let Area {
            left,
            cols,
            rows,
            term_cols,
        } = area;
        let right = left + cols;
        if self.area != Some(area) {
            self.area = Some(area);
            self.invalidate();
        }
        let next = Grid::parse(frame, cols as usize, rows as usize);
        // Frames sent as is aren't cut at `cols`, and what is there is unknown at first.
        let clear_margins = next.is_none() || self.shown.is_none();
        let mut body = match &next {
            Some(next) => shift_right(next.diff(self.shown.as_ref())?.into(), left),
            // Image escapes can't be expressed as cells: send the frame as is.
            None => {
                let mut body = shift_right(frame.into(), left);
                // The terminal's tab stops don't move with the frame. `Pen::put`
                // makes tabs one column too. Image data never contains any.
                body.iter_mut()
                    .filter(|b| **b == b'\t')
                    .for_each(|b| *b = b' ');
                body
            }
        };
        if clear_margins && term_cols > cols {
            queue!(body, SetAttribute(Attribute::Reset))?;
            for row in 0..rows {
                if left > 0 {
                    // Erases from the start of the line up to the cursor.
                    queue!(body, MoveTo(left - 1, row), Print("\x1b[1K"))?;
                }
                if term_cols > right {
                    queue!(body, MoveTo(right, row), Clear(ClearType::UntilNewLine))?;
                }
            }
        }
        // Unknown until the write has succeeded.
        self.shown = None;
        if !prelude.is_empty() || !body.is_empty() {
            // A single write, so that the terminal is unlikely to paint halfway.
            let mut bytes = Vec::with_capacity(prelude.len() + body.len() + 16);
            queue!(bytes, BeginSynchronizedUpdate)?;
            bytes.extend_from_slice(prelude);
            bytes.extend_from_slice(&body);
            queue!(bytes, EndSynchronizedUpdate)?;
            out.write_all(&bytes)?;
            out.flush()?;
        }
        self.shown = next;
        Ok(())
    }
}

/// Moves a frame `left` columns to the right. Every row and image is positioned
/// with `ESC [ row ; col H`, so only those sequences have to change.
fn shift_right(frame: Cow<[u8]>, left: u16) -> Vec<u8> {
    if left == 0 {
        return frame.into_owned();
    }
    let mut out = Vec::with_capacity(frame.len() + frame.len() / 16);
    let mut rest = &*frame;
    while let Some(esc) = rest.iter().position(|&b| b == b'\x1b') {
        let (before, seq) = rest.split_at(esc);
        out.extend_from_slice(before);
        if let Some((row, col, len)) = parse_move(seq) {
            let col = col.saturating_add(left as usize);
            out.extend_from_slice(format!("\x1b[{row};{col}H").as_bytes());
            rest = &seq[len..];
        } else {
            debug_assert!(!moves_cursor(seq), "can't shift a cursor movement");
            out.push(b'\x1b');
            rest = &seq[1..];
        }
    }
    out.extend_from_slice(rest);
    out
}

/// Row, column and length of the `ESC [ row ; col H` that `seq` starts with.
fn parse_move(seq: &[u8]) -> Option<(usize, usize, usize)> {
    let csi = seq.strip_prefix(b"\x1b[")?;
    let end = csi.iter().position(|b| !matches!(b, b'0'..=b'9' | b';'))?;
    if csi[end] != b'H' {
        return None;
    }
    let (row, col) = std::str::from_utf8(&csi[..end]).ok()?.split_once(';')?;
    Some((row.parse().ok()?, col.parse().ok()?, end + 3))
}

/// Whether `seq` starts with a CSI sequence that moves the cursor.
fn moves_cursor(seq: &[u8]) -> bool {
    seq.strip_prefix(b"\x1b[")
        .and_then(|csi| csi.iter().find(|b| (0x40..=0x7e).contains(*b)))
        .is_some_and(|b| matches!(b, b'A'..=b'I' | b'Z' | b'`' | b'a' | b'd'..=b'f' | b'u'))
}

// ── Cells ───────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
enum Glyph {
    Char(char),
    /// Several chars that share a cell, such as a letter with combining marks.
    Cluster(Box<str>),
    /// The right half of the wide glyph in the cell before.
    WideTail,
}

impl Glyph {
    /// Whether some terminals draw it in two columns, depending on their settings
    /// for East Asian text. This includes box drawing characters. Not `▀`: images
    /// made of it can't look right there, and are too large to position each one.
    fn is_ambiguous(&self) -> bool {
        matches!(self, Glyph::Char(c) if !c.is_ascii() && *c != '▀' && c.width() != c.width_cjk())
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct CellStyle {
    fg: Option<Color>,
    bg: Option<Color>,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
    link: Option<Rc<str>>,
}

#[derive(Clone, Debug, PartialEq)]
struct Cell {
    glyph: Glyph,
    style: CellStyle,
}

impl Cell {
    fn blank(style: CellStyle) -> Self {
        Cell {
            glyph: Glyph::Char(' '),
            style,
        }
    }
}

struct Grid {
    cols: usize,
    rows: usize,
    cells: Vec<Cell>,
}

impl Grid {
    /// Replays `frame`. Returns `None` if it has anything but text, cursor
    /// positioning, styles and hyperlinks.
    fn parse(frame: &[u8], cols: usize, rows: usize) -> Option<Grid> {
        let mut rest = std::str::from_utf8(frame).ok()?;
        let mut pen = Pen {
            grid: Grid {
                cols,
                rows,
                cells: vec![Cell::blank(CellStyle::default()); cols * rows],
            },
            row: 0,
            col: 0,
            style: CellStyle::default(),
            last: None,
        };
        while let Some(c) = rest.chars().next() {
            rest = &rest[c.len_utf8()..];
            if c == KITTY_PLACEHOLDER {
                return None;
            } else if c != '\x1b' {
                pen.put(c);
            } else if let Some(csi) = rest.strip_prefix('[') {
                let end = csi.find(|c: char| ('\x40'..='\x7e').contains(&c))?;
                let params = &csi[..end];
                match csi.as_bytes()[end] {
                    b'H' => pen.move_to(params)?,
                    b'm' => pen.style.apply_sgr(params)?,
                    _ => return None,
                }
                rest = &csi[end + 1..];
            } else {
                let link = rest.strip_prefix("]8;")?;
                let end = link.find("\x1b\\")?;
                let (_, url) = link[..end].split_once(';')?;
                pen.style.link = (!url.is_empty()).then(|| Rc::from(url));
                rest = &link[end + 2..];
            }
        }
        Some(pen.grid)
    }

    /// The bytes that turn a terminal showing `prev` into one showing `self`.
    fn diff(&self, prev: Option<&Grid>) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        // Where the terminal cursor is, if that is certain.
        let mut cursor = None;
        let mut style = &CellStyle::default();
        // Whether the last glyph may have covered the cell after it as well.
        let mut spilled = false;

        for (i, cell) in self.cells.iter().enumerate() {
            // Tails are painted together with the glyph they belong to.
            let unchanged = prev.is_some_and(|p| p.cells[i] == *cell);
            if cell.glyph == Glyph::WideTail || (unchanged && !std::mem::take(&mut spilled)) {
                continue;
            }
            let (row, col) = (i / self.cols, i % self.cols);
            let at = MoveTo(col as u16, row as u16);
            if out.is_empty() {
                queue!(out, SetAttribute(Attribute::Reset))?;
            }
            if cursor != Some((row, col)) {
                queue!(out, at)?;
            }
            if cell.style != *style {
                cell.style.write_change(&mut out, style)?;
                style = &cell.style;
            }
            let wide = col + 1 < self.cols && self.cells[i + 1].glyph == Glyph::WideTail;
            // Terminals disagree on the width of these glyphs, so don't trust the
            // cursor after. Blank the cells first in case it draws fewer, and
            // repaint the next cell in case it draws more.
            let cluster = matches!(cell.glyph, Glyph::Cluster(_));
            let uncertain = wide || cluster || cell.glyph.is_ambiguous();
            spilled = uncertain && !wide && col + 1 < self.cols;
            if wide || cluster {
                queue!(out, Print(if wide { "  " } else { " " }), at)?;
            }
            match &cell.glyph {
                Glyph::Char(c) => queue!(out, Print(c))?,
                Glyph::Cluster(s) => queue!(out, Print(s))?,
                Glyph::WideTail => {}
            }
            cursor = (!uncertain && col + 1 < self.cols).then_some((row, col + 1));
        }
        if !out.is_empty() {
            CellStyle::default().write_change(&mut out, style)?;
        }
        Ok(out)
    }
}

impl CellStyle {
    /// Applies the parameters of an SGR sequence (`ESC [ params m`).
    fn apply_sgr(&mut self, params: &str) -> Option<()> {
        let mut codes = params.split(';').map(|p| match p {
            "" => Some(0),
            p => p.parse::<u8>().ok(),
        });
        while let Some(code) = codes.next() {
            match code? {
                0 => {
                    // Hyperlinks are not an SGR attribute and survive a reset.
                    *self = CellStyle {
                        link: self.link.take(),
                        ..CellStyle::default()
                    }
                }
                1 => self.bold = true,
                2 => self.dim = true,
                3 => self.italic = true,
                4 => self.underline = true,
                9 => self.strikethrough = true,
                39 => self.fg = None,
                49 => self.bg = None,
                target @ (38 | 48) => {
                    let color = match codes.next()?? {
                        2 => Color::Rgb {
                            r: codes.next()??,
                            g: codes.next()??,
                            b: codes.next()??,
                        },
                        5 => Color::AnsiValue(codes.next()??),
                        _ => return None,
                    };
                    if target == 38 {
                        self.fg = Some(color);
                    } else {
                        self.bg = Some(color);
                    }
                }
                _ => return None,
            }
        }
        Some(())
    }

    fn write_change(&self, out: &mut Vec<u8>, from: &CellStyle) -> io::Result<()> {
        if self.link != from.link {
            let url = self.link.as_deref().unwrap_or_default();
            queue!(out, Print(format_args!("\x1b]8;;{url}\x1b\\")))?;
        }
        queue!(out, SetAttribute(Attribute::Reset))?;
        // Colors first: with NO_COLOR, crossterm's color commands are resets.
        if let Some(fg) = self.fg {
            queue!(out, SetForegroundColor(fg))?;
        }
        if let Some(bg) = self.bg {
            queue!(out, SetBackgroundColor(bg))?;
        }
        for (on, attribute) in [
            (self.bold, Attribute::Bold),
            (self.dim, Attribute::Dim),
            (self.italic, Attribute::Italic),
            (self.underline, Attribute::Underlined),
            (self.strikethrough, Attribute::CrossedOut),
        ] {
            if on {
                queue!(out, SetAttribute(attribute))?;
            }
        }
        Ok(())
    }
}

// ── Drawing onto the grid ───────────────────────────────────────────────────

struct Pen {
    grid: Grid,
    row: usize,
    col: usize,
    style: CellStyle,
    /// Column of the glyph just drawn, which a following char may combine with.
    last: Option<usize>,
}

impl Pen {
    /// Handles the parameters of `ESC [ row ; col H`, which are 1-based.
    fn move_to(&mut self, params: &str) -> Option<()> {
        let (row, col) = params.split_once(';')?;
        self.row = row.parse::<usize>().ok()?.checked_sub(1)?;
        self.col = col.parse::<usize>().ok()?.checked_sub(1)?;
        self.last = None;
        Some(())
    }

    fn put(&mut self, c: char) {
        // Control chars, tabs included, count as one column in the layout, so keep it aligned.
        let c = if c.is_control() { ' ' } else { c };
        if !c.is_ascii() && self.combine(c) {
            return;
        }
        match c.width().unwrap_or(0) {
            0 => {}
            width => self.draw(Glyph::Char(c), width),
        }
    }

    /// Adds `c` to the previous glyph if they are narrower together than apart:
    /// combining marks, variation selectors and emoji sequences. The two halves of
    /// a flag also belong together, though they are as wide apart.
    fn combine(&mut self, c: char) -> bool {
        let Some(col) = self.last else {
            return false;
        };
        let mut text = match &self.grid.cells[self.row * self.grid.cols + col].glyph {
            Glyph::Char(prev) => prev.to_string(),
            Glyph::Cluster(prev) => prev.to_string(),
            Glyph::WideTail => return false,
        };
        let is_flag_half = |c: char| ('\u{1f1e6}'..='\u{1f1ff}').contains(&c);
        let is_flag =
            is_flag_half(c) && text.chars().count() == 1 && text.starts_with(is_flag_half);
        let char_width = c.width().unwrap_or(0);
        let apart = text.width() + char_width;
        text.push(c);
        let together = text.width();
        if char_width > 0 && together >= apart && !is_flag {
            return false;
        }
        self.col = col;
        self.draw(Glyph::Cluster(text.into()), together.clamp(1, 2));
        true
    }

    /// Puts a glyph at the cursor. Whatever is past the right edge is cut off.
    fn draw(&mut self, glyph: Glyph, width: usize) {
        let col = self.col;
        self.col += width;
        self.last = None;
        if self.row >= self.grid.rows || col >= self.grid.cols {
            return;
        }
        if col + width > self.grid.cols {
            self.set(col, Glyph::Char(' '));
            return;
        }
        self.set(col, glyph);
        if width == 2 {
            self.set(col + 1, Glyph::WideTail);
        }
        self.last = Some(col);
    }

    fn set(&mut self, col: usize, glyph: Glyph) {
        let i = self.row * self.grid.cols + col;
        // Overwriting one half of a wide glyph erases the other half.
        if glyph != Glyph::WideTail && self.grid.cells[i].glyph == Glyph::WideTail {
            self.grid.cells[i - 1].glyph = Glyph::Char(' ');
        }
        if col + 1 < self.grid.cols && self.grid.cells[i + 1].glyph == Glyph::WideTail {
            self.grid.cells[i + 1].glyph = Glyph::Char(' ');
        }
        self.grid.cells[i] = Cell {
            glyph,
            style: self.style.clone(),
        };
    }
}

/// Whether `present` can diff `frame` instead of sending it in full.
#[cfg(test)]
pub fn can_diff(frame: &[u8], cols: usize, rows: usize) -> bool {
    Grid::parse(frame, cols, rows).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid(frame: &str) -> Grid {
        Grid::parse(frame.as_bytes(), 10, 2).expect("frame has only cells")
    }

    /// Text of each row, with `~` for the right half of wide glyphs.
    fn rows(grid: &Grid) -> Vec<String> {
        grid.cells
            .chunks(grid.cols)
            .map(|row| {
                row.iter()
                    .map(|cell| match &cell.glyph {
                        Glyph::Char(c) => c.to_string(),
                        Glyph::Cluster(s) => s.to_string(),
                        Glyph::WideTail => "~".to_string(),
                    })
                    .collect()
            })
            .collect()
    }

    fn area(left: u16, cols: u16, term_cols: u16) -> Area {
        Area {
            left,
            cols,
            rows: 2,
            term_cols,
        }
    }

    fn present(screen: &mut Screen, frame: &str) -> String {
        let mut out = Vec::new();
        screen
            .present(&mut out, b"", frame.as_bytes(), area(0, 10, 10))
            .unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn identical_frame_writes_nothing() {
        let mut screen = Screen::default();
        assert!(present(&mut screen, "\x1b[1;1Hhello").contains("hello"));
        assert_eq!(present(&mut screen, "\x1b[1;1Hhello"), "");
    }

    #[test]
    fn only_changed_cells_are_written() {
        let mut screen = Screen::default();
        present(&mut screen, "\x1b[1;1Hhello");
        let out = present(&mut screen, "\x1b[1;1Hhelpo");
        assert!(out.contains("\x1b[1;4Hp"), "{out:?}");
        assert!(!out.contains("hel"), "{out:?}");
    }

    #[test]
    fn content_covered_by_an_overlay_is_never_written() {
        let mut screen = Screen::default();
        present(&mut screen, "\x1b[1;1Hdocument\x1b[1;3HMENU");
        let out = present(&mut screen, "\x1b[1;1Hdocument\x1b[1;3HMENU\x1b[1;3H>");
        assert!(out.contains("\x1b[1;3H>"), "{out:?}");
        assert!(!out.contains('c') && !out.contains("ENU"), "{out:?}");
    }

    #[test]
    fn style_change_alone_repaints_the_cell() {
        let mut screen = Screen::default();
        present(&mut screen, "\x1b[1;1Hab");
        let out = present(&mut screen, "\x1b[1;1Ha\x1b[38;2;1;2;3mb");
        assert!(out.contains("\x1b[1;2H"), "{out:?}");
        assert!(out.contains('b') && !out.contains('a'), "{out:?}");
    }

    #[test]
    fn resize_and_invalidate_repaint_everything() {
        let mut screen = Screen::default();
        present(&mut screen, "\x1b[1;1Hhello");
        let mut out = Vec::new();
        screen
            .present(&mut out, b"", b"\x1b[1;1Hhello", area(0, 12, 12))
            .unwrap();
        assert!(String::from_utf8(out).unwrap().contains("hello"));

        present(&mut screen, "\x1b[1;1Hhello");
        screen.invalidate();
        assert!(present(&mut screen, "\x1b[1;1Hhello").contains("hello"));
    }

    #[test]
    fn image_frames_pass_through_and_force_a_full_repaint_after() {
        for image in [
            "\x1b_Ga=d,d=a\x1b\\",
            "\x1bPq#0\x1b\\",
            "\x1b]1337;File=inline=1:AA\x07",
            "\x1b}ic#1;1;/x\0",
            "\u{10EEEE}\u{305}\u{305}",
        ] {
            let mut screen = Screen::default();
            present(&mut screen, "\x1b[1;1Hhello");
            let frame = format!("\x1b[1;1Hhello{image}");
            assert!(present(&mut screen, &frame).contains(&frame));
            assert!(present(&mut screen, "\x1b[1;1Hhello").contains("hello"));
        }
    }

    #[test]
    fn columns_past_the_frame_are_cleared_when_not_known_to_be_blank() {
        let mut screen = Screen::default();
        let mut present = |frame: &str| {
            let mut out = Vec::new();
            screen
                .present(&mut out, b"", frame.as_bytes(), area(0, 10, 20))
                .unwrap();
            String::from_utf8(out).unwrap()
        };
        let cleared = "\x1b[1;11H\x1b[K\x1b[2;11H\x1b[K";
        assert!(present("hello").contains(cleared));
        assert_eq!(present("hello"), "");
        // Not cut at the frame, so it has to be cleared after.
        let image = "longer than ten\x1b_Ga=d,d=a\x1b\\";
        assert!(
            present(image)
                .split_once(image)
                .unwrap()
                .1
                .contains(cleared)
        );
    }

    #[test]
    fn frame_is_drawn_at_its_left_column() {
        let mut screen = Screen::default();
        let mut present = |frame: &str| {
            let mut out = Vec::new();
            screen
                .present(&mut out, b"", frame.as_bytes(), area(5, 10, 21))
                .unwrap();
            String::from_utf8(out).unwrap()
        };
        let cleared = "\x1b[1;5H\x1b[1K\x1b[1;16H\x1b[K\x1b[2;5H\x1b[1K\x1b[2;16H\x1b[K";
        let out = present("\x1b[1;1Hhello\x1b[2;3Hyou");
        assert!(out.contains("\x1b[1;6Hhello"), "{out:?}");
        assert!(out.contains(cleared), "{out:?}");

        // The diff is still against the same cells.
        let out = present("\x1b[1;1Hhelpo\x1b[2;3Hyou");
        assert!(out.contains("\x1b[1;9Hp"), "{out:?}");
        assert!(!out.contains("hel") && !out.contains("\x1b[1K"), "{out:?}");

        // Images are positioned with the text, and otherwise sent unchanged.
        let out = present("\x1b[1;1H\x1b[1mhi\x1b[2;3H\x1b]1337;File=inline=1:AA\x07");
        let image = "\x1b[1;6H\x1b[1mhi\x1b[2;8H\x1b]1337;File=inline=1:AA\x07";
        assert!(out.contains(image), "{out:?}");
        assert!(out.contains(cleared), "{out:?}");
    }

    #[test]
    fn frame_that_moves_is_repainted() {
        let mut screen = Screen::default();
        let mut present = |area: Area| {
            let mut out = Vec::new();
            screen.present(&mut out, b"", b"hello", area).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert!(present(area(5, 10, 20)).contains("\x1b[1;6Hhello"));
        assert_eq!(present(area(5, 10, 20)), "");
        // No columns to the right of the frame to clear.
        let out = present(area(10, 10, 20));
        assert!(out.contains("\x1b[1;11Hhello"), "{out:?}");
        assert!(
            out.contains("\x1b[1;10H\x1b[1K\x1b[2;10H\x1b[1K"),
            "{out:?}"
        );
        assert!(!out.contains("\x1b[K"), "{out:?}");
    }

    #[test]
    fn shifting_changes_only_cursor_positions() {
        let shift = |s: &str| String::from_utf8(shift_right(s.as_bytes().into(), 5)).unwrap();
        assert_eq!(shift("a\x1b[2;3Hb\x1b[12;1H"), "a\x1b[2;8Hb\x1b[12;6H");
        for same in [
            "",
            "3;4H",
            "\x1b[1;38;5;4mx\x1b[0m\x1b[K",
            "\x1b]8;;http://x/[1;1H\x1b\\x\x1b]8;;\x1b\\",
            // In a tmux passthrough, escapes are doubled.
            "\x1bPtmux;\x1b\x1b_Ga=d,d=a\x1b\x1b\\\x1b\\",
            // Cut off
            "x\x1b",
            "x\x1b[",
            "x\x1b[1;2",
        ] {
            assert_eq!(shift(same), same);
        }
    }

    #[test]
    fn wide_glyphs_take_two_cells_and_are_erased_whole() {
        assert_eq!(rows(&grid("日本"))[0], "日~本~      ");
        assert_eq!(rows(&grid("日本\x1b[1;2Hx"))[0], " x本~      ");
        assert_eq!(rows(&grid("日本\x1b[1;3Hx"))[0], "日~x       ");
        // Shifted by one column, over the halves of two glyphs
        assert_eq!(rows(&grid("日本\x1b[1;2H語"))[0], " 語~       ");
    }

    #[test]
    fn sequences_share_a_cell() {
        for text in ["e\u{301}", "👩\u{200d}💻", "🇮🇳", "👍🏽", "⚠\u{fe0f}"] {
            let grid = grid(&format!("{text}|"));
            assert_eq!(grid.cells[0].glyph, Glyph::Cluster(text.into()));
            assert_eq!(grid.cells[text.width()].glyph, Glyph::Char('|'), "{text}");
        }
    }

    #[test]
    fn ambiguous_width_glyphs_do_not_shift_or_erase_what_follows() {
        let mut screen = Screen::default();
        present(&mut screen, "\x1b[1;1Ha-bc");
        let out = present(&mut screen, "\x1b[1;1Ha─bc");
        assert!(out.contains("\x1b[1;2H─\x1b[1;3Hb"), "{out:?}");
        assert!(!out.contains('c'), "{out:?}");
    }

    #[test]
    fn wide_glyph_in_the_last_columns_is_replaced_whole() {
        let mut screen = Screen::default();
        present(&mut screen, "\x1b[1;9H日\x1b[2;1Hnext");
        let out = present(&mut screen, "\x1b[1;9Hab\x1b[2;1Hnext");
        assert!(out.contains("\x1b[1;9Hab"), "{out:?}");
        assert!(!out.contains("next"), "{out:?}");
    }

    /// crossterm writes colors like this when `NO_COLOR` is set.
    #[test]
    fn sgr_without_parameters_is_a_reset() {
        assert_eq!(grid("\x1b[1mx\x1b[ma").cells[1].style, CellStyle::default());
    }

    #[test]
    fn text_is_cut_at_the_edges() {
        let grid = grid("\x1b[1;8Habcdef\x1b[2;10H日\x1b[9;1Hx");
        assert_eq!(rows(&grid), ["       abc", "          "]);
    }

    #[test]
    fn control_chars_take_one_column() {
        assert_eq!(rows(&grid("ab\tc"))[0], "ab c      ");
        assert_eq!(rows(&grid("a\rb"))[0], "a b       ");

        // Tabs also do in a frame that is sent as is.
        let image = "\x1b]1337;File=inline=1:AA\x07";
        let out = present(&mut Screen::default(), &format!("ab\tc{image}"));
        assert!(out.contains(&format!("ab c{image}")), "{out:?}");
    }

    #[test]
    fn links_survive_a_style_reset_but_not_their_end() {
        let grid = grid("\x1b]8;;http://x\x1b\\a\x1b[0mb\x1b]8;;\x1b\\c");
        let links: Vec<_> = grid.cells[..3]
            .iter()
            .map(|c| c.style.link.as_deref())
            .collect();
        assert_eq!(links, [Some("http://x"), Some("http://x"), None]);
    }

    /// Applying the diff on top of the previous frame gives the next frame.
    #[test]
    fn diff_reproduces_the_frame() {
        let frames = [
            "\x1b[1;1H\x1b[1;38;5;4mhello\x1b[0m \x1b[48;2;1;2;3mab\x1b[2;1H日本語",
            "\x1b[1;1Hx日本\x1b[0my\x1b[2;2H\x1b[2;3;4;9m語\x1b[0me\u{301}",
            "\x1b[1;1H\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\\x1b[2;1Habc",
            "",
        ];
        for from in frames {
            for to in frames {
                let (prev, next) = (grid(from), grid(to));
                let diff = String::from_utf8(next.diff(Some(&prev)).unwrap()).unwrap();
                let full = String::from_utf8(prev.diff(None).unwrap()).unwrap();
                let replayed = grid(&format!("{full}{diff}"));
                assert_eq!(replayed.cells, next.cells, "{from:?} -> {to:?}");
            }
        }
    }
}
