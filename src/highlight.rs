//! `==highlight==` support, which pulldown-cmark does not parse itself.

use std::ops::Range;

use pulldown_cmark::{Event, LinkType, Tag};

pub const DELIMITER: &str = "==";

/// One side of a matched pair of `==` delimiters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Marker {
    /// Byte offset of the `==` in the source.
    pub offset: usize,
    pub opens: bool,
}

impl Marker {
    pub fn end(&self) -> usize {
        self.offset + DELIMITER.len()
    }
}

/// Finds the `==` pairs in a parsed document, sorted by source offset.
///
/// Both sides of a pair must be in the same block and at the same level of
/// inline nesting, so `==**a**==` matches and `**==a** b==` does not. Runs
/// longer than two `=` are never delimiters.
///
/// The delimiters follow the rules of `_` rather than `*`: they don't work
/// inside a word, so `a==b and c==d` keeps its operators. Only ASCII counts as
/// a word here, as languages such as Chinese don't put spaces around one.
/// Operators spaced on the outside only, as in `a ==b && c== d`, do match.
pub fn find_markers(source: &str, events: &[(Event, Range<usize>)]) -> Vec<Marker> {
    let mut markers = Vec::new();
    // The unmatched opening delimiter of every element we are inside of
    let mut openers: Vec<Option<usize>> = vec![None];
    // Elements whose text is not prose: code, metadata and bare URLs
    let mut literal_depth = 0usize;

    for (event, range) in events {
        match event {
            Event::Start(tag) => {
                if !is_inline(tag)
                    && let Some(opener) = openers.last_mut()
                {
                    // A block ends the text before it, as in a tight list item
                    *opener = None;
                }
                openers.push(None);
                if literal_depth > 0 || is_literal(tag) {
                    literal_depth += 1;
                }
            }
            Event::End(_) => {
                openers.pop();
                literal_depth = literal_depth.saturating_sub(1);
            }
            Event::Rule => {
                if let Some(opener) = openers.last_mut() {
                    *opener = None;
                }
            }
            // The text of an entity such as `&equals;` differs from its source
            Event::Text(text) if literal_depth == 0 && source[range.clone()] == **text => {
                let Some(opener) = openers.last_mut() else {
                    continue;
                };
                for (offset, can_open, can_close) in delimiters(source, range.clone()) {
                    if can_close && let Some(start) = opener.take() {
                        markers.push(Marker {
                            offset: start,
                            opens: true,
                        });
                        markers.push(Marker {
                            offset,
                            opens: false,
                        });
                    } else if can_open {
                        *opener = Some(offset);
                    }
                }
            }
            _ => {}
        }
    }

    markers.sort_unstable();
    markers
}

fn is_inline(tag: &Tag) -> bool {
    matches!(
        tag,
        Tag::Emphasis | Tag::Strong | Tag::Strikethrough | Tag::Link { .. } | Tag::Image { .. }
    )
}

/// Elements whose text is not prose: code, metadata and bare URLs.
pub fn is_literal(tag: &Tag) -> bool {
    matches!(
        tag,
        Tag::CodeBlock(_)
            | Tag::MetadataBlock(_)
            | Tag::Link {
                link_type: LinkType::Autolink | LinkType::Email,
                ..
            }
    )
}

/// Yields `(offset, can_open, can_close)` for every run of exactly two `=` in
/// `range`.
fn delimiters(source: &str, range: Range<usize>) -> impl Iterator<Item = (usize, bool, bool)> {
    let bytes = source.as_bytes();
    let mut pos = range.start;
    // An escaped character starts a new text event, just after its backslash
    if source[..pos].ends_with('\\') && bytes.get(pos) == Some(&b'=') {
        pos += 1;
    }

    std::iter::from_fn(move || {
        while pos < range.end {
            let start = pos + source[pos..range.end].find('=')?;
            let run = bytes[start..range.end]
                .iter()
                .take_while(|&&b| b == b'=')
                .count();
            pos = start + run;
            if run != DELIMITER.len() {
                continue;
            }
            let before = source[..start].chars().next_back().unwrap_or(' ');
            let after = source[pos..].chars().next().unwrap_or(' ');
            return Some((
                start,
                !after.is_whitespace() && !before.is_ascii_alphanumeric(),
                !before.is_whitespace() && !after.is_ascii_alphanumeric(),
            ));
        }
        None
    })
}
