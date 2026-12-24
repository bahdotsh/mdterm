//! Finds what changed in a file, for the marks the viewer puts next to it.

use std::ops::Range;
use std::time::{Duration, Instant};

use similar::{Algorithm, DiffTag};

use crate::style::Line;

/// Time after which a diff settles for a coarser result, as it runs between two
/// frames.
const TIME_LIMIT: Duration = Duration::from_millis(200);

/// A run of source lines that were added, modified or deleted.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    old: Range<usize>,
    /// Empty if lines were only deleted, which were then in front of its start.
    new: Range<usize>,
    /// Whether any of the old lines had text on screen, so that it's worth
    /// telling that they are gone.
    had_text: bool,
}

/// How a rendered line is marked.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mark {
    Changed,
    DeletedAbove,
    /// Only on the last line, as there is no line below to mark.
    DeletedBelow,
}

/// The changes on the rendered lines.
#[derive(Default)]
pub struct Marks {
    /// One entry per line, or none at all without changes.
    lines: Vec<Option<Mark>>,
    /// The first line of each change that can be seen.
    pub starts: Vec<usize>,
}

impl Marks {
    pub fn get(&self, line_idx: usize) -> Option<Mark> {
        self.lines.get(line_idx).copied().flatten()
    }
}

/// Whether each source line is shown by one of the rendered `lines`. Comments and
/// link definitions are not, for example. Lines past the end aren't either.
pub fn shown_lines(lines: &[Line]) -> Vec<bool> {
    let mut shown = Vec::new();
    for source in lines.iter().filter_map(|line| line.source.clone()) {
        if shown.len() < source.end {
            shown.resize(source.end, false);
        }
        shown[source].fill(true);
    }
    shown
}

/// The lines of `text` without what makes no difference on screen: the line
/// ending and the whitespace in front of it, except for the two spaces of a hard
/// line break.
fn comparable_lines(text: &str) -> Vec<&str> {
    let mut lines = text.lines().peekable();
    let mut result = Vec::new();
    while let Some(line) = lines.next() {
        let trimmed = line.trim_end_matches([' ', '\t']);
        let is_break = !trimmed.is_empty()
            && line.ends_with("  ")
            && lines.peek().is_some_and(|next| !next.trim().is_empty());
        result.push(if is_break {
            &line[..trimmed.len() + 2]
        } else {
            trimmed
        });
    }
    result
}

/// The changes from `old` to `new`, in order. Two changes never touch.
/// `old_shown` are the `shown_lines()` of `old`.
pub fn changes(old: &str, new: &str, old_shown: &[bool]) -> Vec<Change> {
    changes_until(old, new, old_shown, Instant::now() + TIME_LIMIT)
}

fn changes_until(old: &str, new: &str, old_shown: &[bool], deadline: Instant) -> Vec<Change> {
    let old = comparable_lines(old);
    let new = comparable_lines(new);
    // Patience goes by the lines that occur once. Others would match up the blank
    // lines between unrelated paragraphs.
    let ops =
        similar::capture_diff_slices_deadline(Algorithm::Patience, &old, &new, Some(deadline));

    let mut changes: Vec<Change> = Vec::new();
    for op in ops.iter().filter(|op| op.tag() != DiffTag::Equal) {
        let (old_range, new_range) = (op.old_range(), op.new_range());
        let had_text = old_range
            .clone()
            .any(|i| !old[i].trim().is_empty() && old_shown.get(i) == Some(&true));
        match changes.last_mut() {
            Some(last) if last.old.end == old_range.start && last.new.end == new_range.start => {
                last.old.end = old_range.end;
                last.new.end = new_range.end;
                last.had_text |= had_text;
            }
            _ => changes.push(Change {
                old: old_range,
                new: new_range,
                had_text,
            }),
        }
    }
    changes
}

/// The line that `new_line` was before `changes`, if it is not part of one.
pub fn old_line(changes: &[Change], new_line: usize) -> Option<usize> {
    let before = changes.partition_point(|c| c.new.start <= new_line);
    let Some(last) = before.checked_sub(1).map(|i| &changes[i]) else {
        return Some(new_line);
    };
    Some(last.old.end + new_line.checked_sub(last.new.end)?)
}

/// Adds the lines of `text` that are the same as before, but were only shown
/// before or are only shown now, to `changes`. Commenting text out does this, for
/// example. A run of them is one change, together with the changes around it.
fn with_shown_or_hidden(
    changes: &[Change],
    text: &str,
    old_shown: &[bool],
    new_shown: &[bool],
) -> Vec<Change> {
    let is_shown = |shown: &[bool], line: usize| shown.get(line) == Some(&true);
    let text: Vec<&str> = text.lines().collect();
    let mut result: Vec<Change> = Vec::new();
    // Whether the last change goes on, as only blank lines followed it, and
    // whether it ends with a line that is the same as before
    let (mut open, mut same) = (false, false);
    let mut add = |change: Change, is_same: bool, open: bool| {
        match result.last_mut() {
            Some(last) if open && (is_same || same) => {
                last.old.end = change.old.end;
                last.new.end = change.new.end;
                last.had_text |= change.had_text;
            }
            _ => result.push(change),
        }
        same = is_same;
    };

    let (mut old_at, mut new_at) = (0, 0);
    for change in changes.iter().map(Some).chain([None]) {
        let end = change.map_or(text.len(), |c| c.new.start);
        for (i, line) in text[new_at..end].iter().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let (old, new) = (old_at + i, new_at + i);
            let had_text = is_shown(old_shown, old);
            let differs = had_text != is_shown(new_shown, new);
            if differs {
                let change = Change {
                    old: old..old + 1,
                    new: new..new + 1,
                    had_text,
                };
                add(change, true, open);
            }
            open = differs;
        }
        if let Some(change) = change {
            add(change.clone(), false, open);
            open = true;
            (old_at, new_at) = (change.old.end, change.new.end);
        }
    }
    result
}

/// Finds the rendered lines that show `changes`, which led to `text`.
/// `old_shown` are the `shown_lines()` from before them.
///
/// Some changes can't be seen, such as those of blank lines or comments. They
/// are left out, unless they replaced text that could be seen, which then counts
/// as deleted.
pub fn mark(lines: &[Line], changes: &[Change], text: &str, old_shown: &[bool]) -> Marks {
    if changes.is_empty() {
        return Marks::default();
    }
    let changes = with_shown_or_hidden(changes, text, old_shown, &shown_lines(lines));
    let mut marks = Marks {
        lines: vec![None; lines.len()],
        starts: Vec::new(),
    };
    // The first line of each change
    let mut firsts: Vec<Option<usize>> = vec![None; changes.len()];
    // The start of the source of each line. Not always in order, as an image in a
    // table is above the table, for example.
    let mut sources: Vec<(usize, usize)> = Vec::new();
    // The last line with a source, and which changes it shows
    let mut previous: Option<(usize, Range<usize>)> = None;
    for (i, line) in lines.iter().enumerate() {
        let Some(source) = &line.source else {
            continue;
        };
        sources.push((source.start, i));
        // Also right for a deletion, where only a line that spans it is left,
        // such as a paragraph that lost its second line
        let shows = changes.partition_point(|c| c.new.end <= source.start)
            ..changes.partition_point(|c| c.new.start < source.end);
        if !shows.is_empty() {
            // With the lines in between, such as the space between paragraphs
            let from = match &previous {
                Some((at, other)) if other.start < shows.end && shows.start < other.end => *at,
                _ => i,
            };
            marks.lines[from..=i].fill(Some(Mark::Changed));
            for first in &mut firsts[shows.clone()] {
                first.get_or_insert(i);
            }
        }
        previous = Some((i, shows));
    }
    let last = sources.last().map(|&(_, i)| i);
    sources.sort_unstable();

    for (change, first) in changes.iter().zip(firsts) {
        let start = if let Some(first) = first {
            first
        } else if !change.had_text {
            continue;
        } else {
            let below = sources.partition_point(|&(start, _)| start < change.new.end);
            let (at, mark) = match (sources.get(below), last) {
                (Some(&(_, below)), _) => (below, Mark::DeletedAbove),
                (None, Some(last)) => (last, Mark::DeletedBelow),
                (None, None) => continue,
            };
            marks.lines[at].get_or_insert(mark);
            at
        };
        marks.starts.push(start);
    }
    marks.starts.sort_unstable();
    marks.starts.dedup();
    marks
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The line ranges of the changes, old and new.
    fn ranges(old: &str, new: &str) -> Vec<(Range<usize>, Range<usize>)> {
        changes(old, new, &[])
            .into_iter()
            .map(|c| (c.old, c.new))
            .collect()
    }

    #[test]
    fn finds_added_modified_and_deleted_lines() {
        assert_eq!(ranges("a\nb\n", "a\nb\n"), []);
        assert_eq!(ranges("a\nb\n", "a\nx\nb\n"), [(1..1, 1..2)]);
        assert_eq!(ranges("a\nb\nc\n", "a\nx\nc\n"), [(1..2, 1..2)]);
        assert_eq!(ranges("a\nb\nc\n", "a\nc\n"), [(1..2, 1..1)]);
        assert_eq!(ranges("a\n", "a\nb\n"), [(1..1, 1..2)]);
        assert_eq!(ranges("", "a\n"), [(0..0, 0..1)]);
        assert_eq!(ranges("a\n", ""), [(0..1, 0..0)]);
        assert_eq!(
            ranges("a\nb\nc\nd\n", "x\nb\nc\n"),
            [(0..1, 0..1), (3..4, 3..3)]
        );
    }

    #[test]
    fn blank_lines_do_not_match_up_unrelated_paragraphs() {
        assert_eq!(
            ranges("one\n\ntwo\n\nthree\n", "one\n\nthree\n\nfour\n"),
            [(2..4, 2..2), (5..5, 3..5)]
        );
    }

    #[test]
    fn line_endings_are_not_changes() {
        assert_eq!(ranges("a\nb", "a\r\nb\r\n"), []);
    }

    #[test]
    fn trailing_whitespace_is_a_change_only_in_a_line_break() {
        assert_eq!(ranges("a  \n\nb \nc\t\n   \nd", "a\n\nb\nc\n\nd  "), []);
        assert_eq!(ranges("a  \nb\n", "a\nb\n"), [(0..1, 0..1)]);
        assert_eq!(ranges("a  \nb\n", "a    \nb\n"), []);
        // Only spaces and tabs are left out, so this stays on char boundaries
        assert_eq!(ranges("é\u{3000}  \nb", "é\u{3000}\nb"), [(0..1, 0..1)]);
    }

    #[test]
    fn changes_are_right_without_time_left() {
        let old: String = (0..500).map(|i| format!("{}\n", i % 7)).collect();
        let new: String = (0..500).map(|i| format!("{}\n", i % 5)).collect();
        let changes = changes_until(&old, &new, &[], Instant::now());
        // What is not part of a change must be equal
        let (old, new): (Vec<_>, Vec<_>) = (old.lines().collect(), new.lines().collect());
        let (mut old_at, mut new_at) = (0, 0);
        for change in &changes {
            assert_eq!(old[old_at..change.old.start], new[new_at..change.new.start]);
            (old_at, new_at) = (change.old.end, change.new.end);
        }
        assert_eq!(old[old_at..], new[new_at..]);
    }

    #[test]
    fn old_line_skips_the_changes() {
        // b is replaced by two lines, d is deleted
        let changes = changes("a\nb\nc\nd\ne\n", "a\nx\ny\nc\ne\n", &[]);
        let old: Vec<_> = (0..5).map(|line| old_line(&changes, line)).collect();
        assert_eq!(old, [Some(0), None, None, Some(2), Some(4)]);
    }

    fn lines(sources: &[Option<Range<usize>>]) -> Vec<Line> {
        sources
            .iter()
            .map(|source| Line {
                source: source.clone(),
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn shown_lines_are_those_with_a_rendered_line() {
        let lines = lines(&[Some(1..3), Some(1..3), None, Some(4..5)]);
        assert_eq!(shown_lines(&lines), [false, true, true, false, true]);
        assert!(shown_lines(&[]).is_empty());
    }

    /// The marks as text, and the starts. All of the old lines were shown.
    fn marked(old: &str, new: &str, sources: &[Option<Range<usize>>]) -> (String, Vec<usize>) {
        let lines = lines(sources);
        let old_shown = vec![true; old.lines().count()];
        let marks = mark(&lines, &changes(old, new, &old_shown), new, &old_shown);
        let text = (0..lines.len())
            .map(|i| match marks.get(i) {
                None => '.',
                Some(Mark::Changed) => '#',
                Some(Mark::DeletedAbove) => '^',
                Some(Mark::DeletedBelow) => 'v',
            })
            .collect();
        (text, marks.starts)
    }

    #[test]
    fn marks_the_lines_that_show_a_change() {
        let sources = [Some(0..1), None, Some(2..3), None, Some(4..5)];
        let cases = [
            ("a\n\nb\n\nc", "....."),
            ("a\n\nx\n\nc", "..#.."),
            ("a", "..###"),
            ("a\n\nb\n\nold\n\nc", "....^"),
            ("old\n\na\n\nb\n\nc", "^...."),
            ("a\n\nb\n\nc\n\nold", "....v"),
            // Blank lines
            ("a\n\n\nb\n\nc", "....."),
            ("a\nb\n\nc", "....."),
        ];
        for (old, expected) in cases {
            let (text, starts) = marked(old, "a\n\nb\n\nc", &sources);
            assert_eq!(text, expected, "{old:?}");
            assert_eq!(starts.len(), usize::from(expected != "....."), "{old:?}");
        }
    }

    #[test]
    fn marks_every_piece_of_a_paragraph() {
        // Two rows of a paragraph on three source lines
        let sources = [Some(0..3), Some(0..3), None, Some(4..5)];
        for old in ["a\nx\nc\n\nd", "a\nb\nb2\nc\n\nd", "x\nb\ny\n\nd"] {
            assert_eq!(
                marked(old, "a\nb\nc\n\nd", &sources),
                ("##..".to_string(), vec![0]),
                "{old:?}"
            );
        }
    }

    #[test]
    fn text_replaced_by_something_invisible_is_deleted() {
        let sources = [Some(0..1), None, Some(4..5)];
        assert_eq!(
            marked("a\n\nold\n\nb", "a\n\n<!-- -->\n\nb", &sources),
            ("..^".to_string(), vec![2])
        );
        // An added comment is not worth a mark
        assert_eq!(
            marked("a\n\nb", "a\n\n<!-- -->\n\nb", &sources),
            ("...".to_string(), vec![])
        );
        // Nothing is left to mark
        assert_eq!(marked("a", "", &[None]), (".".to_string(), vec![]));
    }

    #[test]
    fn lines_do_not_have_to_be_in_the_order_of_the_source() {
        // An image of the last row is above the table
        let sources = [Some(3..4), None, Some(0..2), None, Some(2..3), Some(3..4)];
        let new = "h\n-\na\nb";
        for (old, expected, starts) in [
            ("h\n-\nx\nb", "....#.", vec![4]),
            ("h\n-\na\nx", "#....#", vec![0]),
            ("x\n-\na\nb", "..#...", vec![2]),
            ("h\n-\nold\na\nb", "....^.", vec![4]),
        ] {
            assert_eq!(marked(old, new, &sources), (expected.to_string(), starts));
        }
    }
}
