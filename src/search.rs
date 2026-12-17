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

impl Query {
    pub fn compile(pattern: String, regex: bool) -> Result<Self, regex::Error> {
        if !regex {
            return Ok(pattern.into());
        }
        let matcher = regex::RegexBuilder::new(&pattern)
            .case_insensitive(true)
            .build()?;
        Ok(Self {
            pattern,
            matcher: Matcher::Regex(matcher),
        })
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
