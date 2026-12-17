//! A submitted pager search, shared by navigation and highlighting.
use std::{fmt, ops::Range};

#[derive(Clone)]
pub struct Query {
    pattern: String,
    matcher: Matcher,
}

#[derive(Clone)]
enum Matcher {
    Literal(String),
    Regex(regex::Regex),
}

/// A search as kept in history, so recalling it restores its kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saved {
    pub pattern: String,
    pub regex: bool,
}

impl Saved {
    pub fn literal(pattern: impl Into<String>) -> Self {
        Self {
            pattern: pattern.into(),
            regex: false,
        }
    }

    pub fn regex(pattern: impl Into<String>) -> Self {
        Self {
            pattern: pattern.into(),
            regex: true,
        }
    }

    /// The search a command's own pattern seeds, unless the pager can't
    /// represent it.
    pub fn seed(self) -> Option<Query> {
        if self.pattern.is_empty() || self.pattern.contains('\n') {
            return None;
        }
        Query::compile(self.pattern, self.regex).ok()
    }
}

/// How Git reads a pattern.
#[derive(Clone, Copy, Default)]
pub enum Syntax {
    #[default]
    Basic,
    Extended,
    Fixed,
}

impl Syntax {
    /// The equivalent pager search. Basic regexes treat `+?|(){}` as text
    /// and their escaped forms as operators, so a pattern using any of them
    /// stays literal, as do the rest only when they hold no operators.
    pub fn search(self, pattern: impl Into<String>) -> Saved {
        let pattern = pattern.into();
        match self {
            Self::Extended => Saved::regex(pattern),
            Self::Fixed => Saved::literal(pattern),
            Self::Basic if pattern.contains(['\\', '+', '?', '|', '(', ')', '{', '}']) => {
                Saved::literal(pattern)
            }
            Self::Basic => Saved::regex(pattern),
        }
    }
}

/// Starts saved regex entries. Unlike a suffix or escape sequence, it can't
/// occur in entries saved by earlier versions, which are all literal.
const SAVED_REGEX: char = '\u{1}';

impl crate::prompt_history::Entry for Saved {
    fn to_saved(&self) -> String {
        if self.regex {
            format!("{SAVED_REGEX}{}", self.pattern)
        } else {
            self.pattern.clone()
        }
    }

    fn from_saved(text: &str) -> Self {
        let pattern = text.strip_prefix(SAVED_REGEX);
        Self {
            regex: pattern.is_some(),
            pattern: pattern.unwrap_or(text).to_owned(),
        }
    }
}

impl Query {
    /// Fails with a one-line description of an invalid regex.
    pub fn compile(pattern: String, regex: bool) -> Result<Self, String> {
        if !regex {
            return Ok(pattern.into());
        }
        let matcher = regex::RegexBuilder::new(&pattern)
            .case_insensitive(true)
            .build()
            .map_err(|error| {
                let error = error.to_string();
                let detail = error.lines().last().unwrap_or(&error);
                format!("Invalid regex: {}", detail.trim_start_matches("error: "))
            })?;
        Ok(Self {
            pattern,
            matcher: Matcher::Regex(matcher),
        })
    }

    pub fn saved(&self) -> Saved {
        Saved {
            pattern: self.pattern.clone(),
            regex: matches!(self.matcher, Matcher::Regex(_)),
        }
    }

    /// The lowercase literal for optimizations that depend on exact text.
    pub fn literal(&self) -> Option<&str> {
        match &self.matcher {
            Matcher::Literal(text) => Some(text),
            Matcher::Regex(_) => None,
        }
    }

    pub fn matches(&self, text: &str) -> bool {
        match &self.matcher {
            Matcher::Literal(query) => !query.is_empty() && text.to_lowercase().contains(query),
            Matcher::Regex(regex) => regex.is_match(text),
        }
    }

    pub fn ranges(&self, text: &str) -> Vec<Range<usize>> {
        match &self.matcher {
            Matcher::Literal(query) => literal_ranges(text, query),
            Matcher::Regex(regex) => regex.find_iter(text).map(|m| m.range()).collect(),
        }
    }
}

impl From<String> for Query {
    fn from(pattern: String) -> Self {
        let matcher = Matcher::Literal(pattern.to_lowercase());
        Self { pattern, matcher }
    }
}

impl From<&str> for Query {
    fn from(pattern: &str) -> Self {
        pattern.to_owned().into()
    }
}

impl AsRef<str> for Query {
    fn as_ref(&self) -> &str {
        &self.pattern
    }
}

impl fmt::Display for Query {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.pattern)
    }
}

/// The byte ranges of case-insensitive matches in the original text.
fn literal_ranges(text: &str, query: &str) -> Vec<std::ops::Range<usize>> {
    if query.is_empty() {
        return Vec::new();
    }
    let folded_text = text.to_lowercase();
    let mut matches = folded_text.match_indices(query).peekable();
    if text.is_ascii() || matches.peek().is_none() {
        return matches
            .map(|(start, matched)| start..start + matched.len())
            .collect();
    }

    // Lowercasing can expand or shrink individual characters. Map each
    // lowered boundary back to the source, including matches inside expansions.
    let mut boundaries = Vec::new();
    let mut folded_offset = 0;
    for (offset, ch) in text.char_indices() {
        boundaries.push((folded_offset, offset));
        folded_offset += ch.to_lowercase().map(char::len_utf8).sum::<usize>();
    }
    boundaries.push((folded_offset, text.len()));
    matches
        .map(|(start, matched)| {
            let end = start + matched.len();
            let first = boundaries.partition_point(|&(folded, _)| folded <= start) - 1;
            let after = boundaries.partition_point(|&(folded, _)| folded < end);
            boundaries[first].1..boundaries[after].1
        })
        .collect()
}
