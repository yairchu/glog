//! Line positions within unified and combined diff hunks.

use crate::ansi;

/// The plain-text lines of a file's patch before its first hunk.
pub fn file_headers(patch: &str) -> impl Iterator<Item = String> + '_ {
    patch
        .lines()
        .map(ansi::plain)
        .take_while(|line| !line.starts_with("@@"))
}

/// A one-based start line and line count.
pub type Range = (u32, u32);

pub struct Header {
    /// One range per parent; combined diffs have several.
    pub old: Vec<Range>,
    pub new: Range,
}

pub fn header(line: &str) -> Option<Header> {
    let mut fields = line.split_whitespace();
    if !fields.next()?.starts_with("@@") {
        return None;
    }
    let mut old = Vec::new();
    for field in fields {
        if let Some(text) = field.strip_prefix('-') {
            old.push(range(text)?);
        } else {
            let new = range(field.strip_prefix('+')?)?;
            return (!old.is_empty()).then_some(Header { old, new });
        }
    }
    None
}

fn range(text: &str) -> Option<Range> {
    let (start, count) = text.split_once(',').unwrap_or((text, "1"));
    Some((start.parse().ok()?, count.parse().ok()?))
}

pub enum Row {
    Header {
        /// One range per parent, empty from line 0 for parents without the
        /// file.
        old: Vec<Range>,
        /// The result's range, empty from line 0 when the file was deleted.
        new: Range,
    },
    Line {
        /// Context and additions survive in the result; deletions do not.
        result: bool,
        /// Whether each parent contains the line.
        parents: Vec<bool>,
    },
    /// Not a file line, such as "\ No newline at end of file".
    Other,
}

pub struct Position {
    pub row: Row,
    /// The line number in each parent of this row or, if it is absent from
    /// that parent, of the next line that is present.
    pub old: Vec<u32>,
    /// The same for the result.
    pub new: u32,
}

/// The position of a patch row, or None outside hunks.
pub fn position(patch: &str, row: usize) -> Option<Position> {
    positions(patch).nth(row).flatten()
}

/// The position of each patch row, as [`position`] gives it, in one pass.
pub fn positions(patch: &str) -> impl Iterator<Item = Option<Position>> + '_ {
    let mut lines: Option<(Vec<u32>, u32)> = None;
    patch.lines().map(move |text| {
        let text = ansi::plain(text);
        let kind = if text.starts_with("@@") {
            let header = header(&text);
            lines = header.as_ref().map(|Header { old, new }| {
                (
                    old.iter().map(|&range| first_line(range)).collect(),
                    first_line(*new),
                )
            });
            let Header { old, new } = header?;
            Row::Header { old, new }
        } else {
            classify(&text, lines.as_ref()?.0.len())
        };
        let (old, new) = lines.as_mut()?;
        let position = Position {
            row: kind,
            old: old.clone(),
            new: *new,
        };
        if let Row::Line { result, parents } = &position.row {
            for (number, &present) in old.iter_mut().zip(parents) {
                *number = number.saturating_add(u32::from(present));
            }
            *new = new.saturating_add(u32::from(*result));
        }
        Some(position)
    })
}

/// The first line of a range or, if it is empty, of the line after it:
/// Git gives an empty range the line before the change as its start.
fn first_line((start, count): Range) -> u32 {
    if count == 0 {
        start.saturating_add(1)
    } else {
        start
    }
}

/// The row of the patch's first change: the result line where it happens,
/// or a deletion when no result line follows it in its hunk, as in a deleted
/// file.
pub fn first_change(patch: &str) -> Option<usize> {
    let rows: Vec<_> = positions(patch)
        .map(|position| position.map(|p| p.row))
        .collect();
    let changed = rows.iter().position(|row| {
        matches!(row, Some(Row::Line { result, parents }) if !result || parents.contains(&false))
    })?;
    let result = rows[changed..]
        .iter()
        .take_while(|row| !matches!(row, Some(Row::Header { .. })))
        .position(|row| matches!(row, Some(Row::Line { result: true, .. })));
    Some(changed + result.unwrap_or(0))
}

fn classify(text: &str, parents: usize) -> Row {
    // diff.suppressBlankEmpty prints blank context lines without a space.
    if text.is_empty() {
        return Row::Line {
            result: true,
            parents: vec![true; parents],
        };
    }
    let Some(prefix) = text
        .as_bytes()
        .get(..parents)
        .filter(|prefix| prefix.iter().all(|b| matches!(b, b' ' | b'+' | b'-')))
    else {
        return Row::Other;
    };
    // A deletion belongs only to the parents marked '-'. Result lines
    // belong to each parent whose column is unchanged.
    let result = !prefix.contains(&b'-');
    let marker = if result { b' ' } else { b'-' };
    Row::Line {
        result,
        parents: prefix.iter().map(|&b| b == marker).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbers(patch: &str) -> Vec<(Vec<u32>, u32)> {
        positions(patch)
            .map(|position| position.map_or((Vec::new(), 0), |p| (p.old, p.new)))
            .collect()
    }

    #[test]
    fn empty_ranges_count_from_the_line_after_their_start() {
        // A range with no lines starts at the line before the change, as
        // diffs without context lines show.
        assert_eq!(
            numbers("@@ -10,0 +11,2 @@\n+a\n+b\n"),
            [(vec![11], 11), (vec![11], 11), (vec![11], 12)]
        );
        assert_eq!(
            numbers("@@ -11,2 +10,0 @@\n-a\n-b\n"),
            [(vec![11], 11), (vec![11], 11), (vec![12], 11)]
        );
    }
}
