use crate::{ansi, code_stats::Counts};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Unit {
    #[default]
    Lines,
    Words,
    Characters,
}

impl Unit {
    pub fn next(self) -> Self {
        match self {
            Self::Lines => Self::Words,
            Self::Words => Self::Characters,
            Self::Characters => Self::Lines,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Lines => "lines",
            Self::Words => "words",
            Self::Characters => "characters",
        }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Tally {
    pub counts: Counts,
    pub net_only: bool,
}

impl From<Counts> for Tally {
    fn from(counts: Counts) -> Self {
        Self {
            counts,
            net_only: false,
        }
    }
}

impl Tally {
    pub fn add(&mut self, other: Self) {
        self.counts.additions += other.counts.additions;
        self.counts.deletions += other.counts.deletions;
        self.net_only |= other.net_only;
    }
}

impl std::fmt::Display for Tally {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Counts {
            additions,
            deletions,
        } = self.counts;
        if self.net_only {
            let sign = if additions >= deletions { '+' } else { '−' };
            write!(f, "net {sign}{}", additions.abs_diff(deletions))
        } else {
            write!(f, "+{additions} −{deletions}")
        }
    }
}

#[derive(Clone, Copy, Default)]
pub struct TextCounts {
    words: Tally,
    characters: Tally,
}

impl TextCounts {
    pub fn get(self, unit: Unit) -> Option<Tally> {
        match unit {
            Unit::Lines => None,
            Unit::Words => Some(self.words),
            Unit::Characters => Some(self.characters),
        }
    }
}

/// Compare adjoining removed and added lines as one edit. Keep hunk metadata,
/// context and line endings out of the token stream.
pub fn count(patch: &str) -> Option<TextCounts> {
    if patch.len() as u64 > crate::code_stats::MAX_BYTES {
        return None;
    }
    let mut totals = TextCounts::default();
    let mut old = Vec::new();
    let mut new = Vec::new();
    let mut in_hunk = false;
    for line in patch.lines() {
        let line = ansi::plain(line);
        // Whitespace-error coloring can put a reset after the carriage return.
        let line = line.strip_suffix('\r').unwrap_or(&line);
        if line.starts_with("@@@") {
            return None;
        }
        if in_hunk {
            if let Some(text) = line.strip_prefix('-') {
                old.push(text.to_owned());
                continue;
            }
            if let Some(text) = line.strip_prefix('+') {
                new.push(text.to_owned());
                continue;
            }
            if line.starts_with("\\ ") {
                continue;
            }
        }
        finish_edit(&mut totals, &old, &new);
        old.clear();
        new.clear();
        in_hunk |= line.starts_with("@@ ");
    }
    finish_edit(&mut totals, &old, &new);
    Some(totals)
}

fn finish_edit(totals: &mut TextCounts, old: &[String], new: &[String]) {
    if old.is_empty() && new.is_empty() {
        return;
    }
    let words = |lines: &[String]| lines.iter().flat_map(|line| line.unicode_words()).count();
    let characters = |lines: &[String]| lines.iter().map(|line| line.graphemes(true).count()).sum();
    match_edit(&mut totals.words, old, new, words, |lines| {
        lines.iter().flat_map(|line| line.unicode_words()).collect()
    });
    match_edit(&mut totals.characters, old, new, characters, |lines| {
        lines.iter().flat_map(|line| line.graphemes(true)).collect()
    });
}

fn match_edit(
    total: &mut Tally,
    old: &[String],
    new: &[String],
    count: impl Fn(&[String]) -> usize,
    tokens: impl Fn(&[String]) -> Vec<&str>,
) {
    let raw = || Counts {
        additions: count(new),
        deletions: count(old),
    };
    if total.net_only || old.is_empty() || new.is_empty() {
        total.add(raw().into());
    } else {
        let old = tokens(old);
        let new = tokens(new);
        let tally = edit_counts(&old, &new).map_or(
            Tally {
                counts: Counts {
                    additions: new.len(),
                    deletions: old.len(),
                },
                net_only: true,
            },
            Tally::from,
        );
        total.add(tally);
    }
}

fn edit_counts(mut old: &[&str], mut new: &[&str]) -> Option<Counts> {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    old = &old[prefix..];
    new = &new[prefix..];
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    old = &old[..old.len() - suffix];
    new = &new[..new.len() - suffix];
    if old.is_empty() || new.is_empty() {
        return Some(Counts {
            additions: new.len(),
            deletions: old.len(),
        });
    }
    // Myers edit distance: keep the furthest old-side position on each diagonal.
    // Bound work for wholesale rewrites so a summary stays responsive.
    const LIMIT: isize = 512;
    let (n, m) = (old.len() as isize, new.len() as isize);
    if (n - m).abs() > LIMIT {
        return None;
    }
    let mut ends = [0; (2 * LIMIT + 3) as usize];
    let mut budget = 1_000_000;
    for distance in 0..=LIMIT {
        for diagonal in (-distance..=distance).step_by(2) {
            let index = (diagonal + LIMIT + 1) as usize;
            let mut x = if diagonal == -distance
                || (diagonal != distance && ends[index - 1] < ends[index + 1])
            {
                ends[index + 1]
            } else {
                ends[index - 1] + 1
            };
            let mut y = x - diagonal;
            while x < n && y < m && old[x as usize] == new[y as usize] {
                budget -= 1;
                if budget == 0 {
                    return None;
                }
                x += 1;
                y += 1;
            }
            ends[index] = x;
            if x >= n && y >= m {
                return Some(Counts {
                    additions: ((distance + m - n) / 2) as usize,
                    deletions: ((distance + n - m) / 2) as usize,
                });
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn character_counts_ignore_crlf_even_when_git_styles_the_carriage_return() {
        let patch = "@@ -1 +1 @@\n\x1b[31m-old\x1b[m\r\n\x1b[32m+new\x1b[m\x1b[41m\r\x1b[m\n";
        assert_eq!(
            count(patch)
                .unwrap()
                .get(Unit::Characters)
                .unwrap()
                .to_string(),
            "+3 −3"
        );
    }

    #[test]
    fn keeps_unchanged_words_inside_a_replacement() {
        let patch = "@@ -1 +1 @@\n-keep old middle end\n\\ No newline at end of file\n+keep new middle finish\n";
        assert_eq!(
            count(patch).unwrap().get(Unit::Words),
            Some(
                Counts {
                    additions: 2,
                    deletions: 2
                }
                .into()
            ),
        );
    }

    #[test]
    fn falls_back_to_net_graphemes_after_an_oversized_replacement() {
        let patch = format!(
            "@@ -1,3 +1,3 @@\n-{}\n+{}\n context\n-old\n+older\n",
            "a".repeat(600),
            "e\u{301}".repeat(900),
        );
        let counts = count(&patch).unwrap();
        assert_eq!(
            counts.get(Unit::Characters).unwrap().to_string(),
            "net +302"
        );
        assert_eq!(counts.get(Unit::Words).unwrap().to_string(), "+2 −2");
    }
}
