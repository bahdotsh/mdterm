//! Keeps pulldown-cmark from seeing definition lists where there are none.
//!
//! It takes any line that starts with a colon as a definition of the paragraph
//! above it, so `:::` containers and lines starting with `:emoji:` would become
//! definition lists. Pandoc, PHP Markdown Extra and MultiMarkdown all want
//! whitespace after the colon.

use std::borrow::Cow;

use pulldown_cmark::{CowStr, Event};

/// Stands in for a colon that doesn't start a definition while parsing. It
/// takes one byte, like the colon, so that source offsets stay the same.
const PLACEHOLDER: char = '\x01';

/// Replaces the colons at the start of a line that can't start a definition.
///
/// `None` if the source has the placeholder itself, which `unmask` couldn't
/// tell apart.
pub fn mask(source: &str) -> Option<Cow<'_, str>> {
    if source.contains(PLACEHOLDER) {
        return None;
    }
    let mut masked = String::new();
    let mut copied = 0;
    let mut line_start = 0;
    for line in source.split_inclusive('\n') {
        // Only these can come before a definition inside of other blocks
        let text = line.trim_start_matches([' ', '\t', '>']);
        if let Some(rest) = text.strip_prefix(':')
            && !rest.starts_with([' ', '\t'])
            && !is_table_delimiter_row(text)
        {
            let colon = line_start + line.len() - text.len();
            masked.push_str(&source[copied..colon]);
            masked.push(PLACEHOLDER);
            copied = colon + 1;
        }
        line_start += line.len();
    }
    if copied == 0 {
        return Some(Cow::Borrowed(source));
    }
    masked.push_str(&source[copied..]);
    Some(Cow::Owned(masked))
}

/// True for the likes of `:--|:-:`, whose colon the parser has to see.
fn is_table_delimiter_row(line: &str) -> bool {
    line.contains('-')
        && line
            .chars()
            .all(|c| matches!(c, ':' | '-' | '|') || c.is_ascii_whitespace())
}

/// Puts the colons taken out by `mask` back into the text of an event.
///
/// Only events whose text is rendered can have one. A link destination can't
/// contain the placeholder, as it is a control character.
pub fn unmask(event: Event) -> Event {
    match event {
        Event::Text(text) => Event::Text(restore(text)),
        Event::Code(text) => Event::Code(restore(text)),
        Event::InlineMath(text) => Event::InlineMath(restore(text)),
        Event::DisplayMath(text) => Event::DisplayMath(restore(text)),
        event => event,
    }
}

fn restore(text: CowStr) -> CowStr {
    if text.contains(PLACEHOLDER) {
        text.replace(PLACEHOLDER, ":").into()
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_colons_that_cannot_start_a_definition_are_masked() {
        for (source, expected) in [
            ("a\n: b\n:\tc", "a\n: b\n:\tc"),
            ("a: b\n:c: d", "a: b\n\x01c: d"),
            (":::note\r\n:::\r\n", "\x01::note\r\n\x01::\r\n"),
            ("> é\n> :b\n:", "> é\n> \x01b\n\x01"),
            ("a|b\n:-|:-:\n:c|d", "a|b\n:-|:-:\n\x01c|d"),
        ] {
            assert_eq!(mask(source).unwrap(), expected, "{source:?}");
        }
        assert!(mask("a\x01").is_none());
    }
}
