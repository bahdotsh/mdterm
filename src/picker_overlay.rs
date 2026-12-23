//! Draws the file picker overlay. All widths are terminal columns, not chars,
//! so that wide (e.g. CJK) file names keep the box aligned.

use std::io::{self, Write};

use crossterm::{
    cursor::MoveTo,
    queue,
    style::{Attribute, Print, SetAttribute, SetBackgroundColor, SetForegroundColor},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::file_picker::FilePickerState;
use crate::theme::Theme;

/// Rows available for files in a content area of `viewport` rows.
pub fn visible_capacity(viewport: usize) -> usize {
    viewport.saturating_sub(7).max(1)
}

/// Number of files found, marked if the scan is running or hit its limit.
pub fn total_label(picker: &FilePickerState) -> String {
    let suffix = if picker.is_scanning() {
        "…"
    } else if picker.truncated {
        "+"
    } else {
        ""
    };
    format!("{}{suffix}", picker.total_count())
}

pub fn render(
    out: &mut impl Write,
    picker: &FilePickerState,
    theme: &Theme,
    width: usize,
    viewport: usize,
    can_close: bool,
) -> io::Result<()> {
    if width < 24 || viewport < 5 {
        return Ok(());
    }

    let total = picker.match_count();
    let visible = total.clamp(1, visible_capacity(viewport));
    let box_w = (width * 4 / 5).max(42).min(width.saturating_sub(4));
    let box_h = visible + 4;
    let x = ((width - box_w) / 2) as u16;
    let y = viewport.saturating_sub(box_h) / 2 + 1;
    let inner = box_w.saturating_sub(2);

    let count_label = if picker.input.trim().is_empty() {
        format!(" {} files ", total_label(picker))
    } else if total == 0 {
        " no match ".to_string()
    } else {
        format!(" {}/{} ", picker.selected + 1, total)
    };
    let count_w = count_label.width();
    let title = truncate_middle(
        &format!(" Files {} ", picker.root_label),
        box_w.saturating_sub(4 + count_w),
    );
    let top_dashes = box_w.saturating_sub(3 + title.width() + count_w);
    queue!(
        out,
        MoveTo(x, y as u16),
        SetBackgroundColor(theme.overlay_bg),
        SetForegroundColor(theme.overlay_border),
        Print("╭─"),
        SetForegroundColor(theme.overlay_text),
        Print(&title),
        SetForegroundColor(theme.overlay_border),
        Print("─".repeat(top_dashes)),
        SetForegroundColor(theme.overlay_muted),
        Print(&count_label),
        SetForegroundColor(theme.overlay_border),
        Print("╮"),
    )?;

    let prefix = " Search > ";
    let input = truncate_start(&picker.input, inner.saturating_sub(prefix.width() + 2));
    let search = pad(format!("{prefix}{input}█"), inner);
    queue!(
        out,
        MoveTo(x, (y + 1) as u16),
        Print("│"),
        SetForegroundColor(theme.search_prompt),
        Print(search),
        SetForegroundColor(theme.overlay_border),
        Print("│"),
        MoveTo(x, (y + 2) as u16),
        Print(format!("├{}┤", "─".repeat(inner))),
    )?;

    if total == 0 {
        let message = if let Some(error) = picker.error.as_ref() {
            format!("  Error: {error}")
        } else if picker.is_scanning() {
            "  Scanning…".to_string()
        } else if picker.total_count() == 0 {
            "  No Markdown files found".to_string()
        } else {
            "  No matching files".to_string()
        };
        queue!(
            out,
            MoveTo(x, (y + 3) as u16),
            Print("│"),
            SetForegroundColor(theme.overlay_muted),
            Print(pad(truncate_end(&message, inner), inner)),
            SetForegroundColor(theme.overlay_border),
            Print("│"),
        )?;
    }

    for (row, entry) in picker.visible_entries(visible).enumerate() {
        let (marker, bg, fg) = if picker.scroll + row == picker.selected {
            (" ▸ ", theme.overlay_selected_bg, theme.overlay_selected_fg)
        } else {
            ("   ", theme.overlay_bg, theme.overlay_text)
        };
        let name = truncate_middle(&entry.display, inner.saturating_sub(marker.width()));
        queue!(
            out,
            MoveTo(x, (y + 3 + row) as u16),
            Print("│"),
            SetBackgroundColor(bg),
            SetForegroundColor(fg),
            Print(pad(format!("{marker}{name}"), inner)),
            SetBackgroundColor(theme.overlay_bg),
            SetForegroundColor(theme.overlay_border),
            Print("│"),
        )?;
    }

    let scroll_hint = match (picker.scroll > 0, picker.scroll + visible < total) {
        (true, true) => " ▲▼ ",
        (true, false) => " ▲ ",
        (false, true) => " ▼ ",
        (false, false) => "",
    };
    let footer = truncate_end(
        &format!("{}· F5 refresh ", hint(can_close)),
        box_w.saturating_sub(3 + scroll_hint.width()),
    );
    let bottom_dashes = box_w.saturating_sub(3 + footer.width() + scroll_hint.width());
    queue!(
        out,
        MoveTo(x, (y + 3 + visible) as u16),
        Print("╰─"),
        SetForegroundColor(theme.overlay_muted),
        Print(&footer),
        SetForegroundColor(theme.overlay_text),
        Print(scroll_hint),
        SetForegroundColor(theme.overlay_border),
        Print(format!("{}╯", "─".repeat(bottom_dashes))),
        SetAttribute(Attribute::Reset),
    )
}

/// Key hints. Esc quits if there is no document to return to.
pub fn hint(can_close: bool) -> &'static str {
    if can_close {
        " type search · ↑↓ select · Enter open · Esc close "
    } else {
        " type search · ↑↓ select · Enter open · Esc quit "
    }
}

// ── Text fitting ────────────────────────────────────────────────────────────

fn pad(mut text: String, width: usize) -> String {
    let missing = width.saturating_sub(text.width());
    text.extend(std::iter::repeat_n(' ', missing));
    text
}

/// The longest run of `chars` that fits into `width` columns.
fn take_width(chars: impl Iterator<Item = char>, width: usize) -> Vec<char> {
    let mut used = 0;
    chars
        .take_while(|c| {
            used += c.width().unwrap_or(0);
            used <= width
        })
        .collect()
}

/// Shortens `text` to `width` columns, with an ellipsis at its end.
pub fn truncate_end(text: &str, width: usize) -> String {
    truncate(text, width, width.saturating_sub(1))
}

fn truncate_start(text: &str, width: usize) -> String {
    truncate(text, width, 0)
}

fn truncate_middle(text: &str, width: usize) -> String {
    truncate(text, width, width.saturating_sub(1) / 2)
}

/// Shortens `text` to `width` columns, with an ellipsis after the first
/// `head` columns.
fn truncate(text: &str, width: usize, head: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let prefix = take_width(text.chars(), head);
    let suffix = take_width(text.chars().rev(), width - 1 - head);
    prefix
        .into_iter()
        .chain(['…'])
        .chain(suffix.into_iter().rev())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_at_each_position() {
        assert_eq!(truncate_end("abcdef", 4), "abc…");
        assert_eq!(truncate_start("abcdef", 4), "…def");
        assert_eq!(truncate_middle("abcdef", 5), "ab…ef");
        assert_eq!(truncate_middle("abcdef", 6), "abcdef");
        assert_eq!(truncate_middle("abcdef", 1), "…");
        assert_eq!(truncate_middle("abcdef", 0), "");
    }

    #[test]
    fn wide_characters_count_as_two_columns() {
        assert_eq!(truncate_end("日本語", 6), "日本語");
        assert_eq!(truncate_end("日本語", 5), "日本…");
        assert_eq!(truncate_start("日本語", 4), "…語");
        for width in 0..8 {
            assert!(truncate_middle("日本語文書", width).width() <= width);
        }
        assert_eq!(pad("日本".to_string(), 6), "日本  ");
    }
}
