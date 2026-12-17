//! A submitted pager search, shared by navigation and highlighting.
use std::{fmt, ops::Range};

#[derive(Clone)]
pub struct Query {
    pattern: String,
    matcher: Matcher,
    patch: bool,
    grep: bool,
    grep_invert: bool,
}

#[derive(Clone)]
enum Matcher {
    Literal {
        /// The lowercase pattern, which case-insensitive searches match.
        folded: String,
        exact: bool,
    },
    Regex {
        expression: regex::Regex,
        pattern_is_regex: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Case {
    /// Matches case only when the pattern has an uppercase letter.
    Smart,
    Sensitive,
    Insensitive,
}

/// A search as kept in history, so recalling it restores its kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saved {
    pub pattern: String,
    pub regex: bool,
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

/// A Git command's pattern, read as Git reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seed {
    pub pattern: String,
    pub regex: bool,
    pub ignore_case: bool,
}

impl Seed {
    /// The search the pattern seeds, unless the pager can't represent it.
    pub fn query(self) -> Option<Query> {
        if self.pattern.is_empty() || self.pattern.contains('\n') {
            return None;
        }
        let case = if self.ignore_case {
            Case::Insensitive
        } else {
            Case::Sensitive
        };
        Query::compile(self.pattern, self.regex, case).ok()
    }

    pub fn grep_query(self, whole_word: bool, invert: bool) -> Option<Query> {
        let ignore_case = self.ignore_case;
        let pattern_is_regex = self.regex;
        let mut query = self.query()?;
        if whole_word {
            let inner = if pattern_is_regex {
                query.pattern.clone()
            } else {
                regex::escape(&query.pattern)
            };
            // Git's word check looks at the adjacent characters even if
            // the matched text itself begins or ends with punctuation.
            let expression = regex::RegexBuilder::new(&format!(
                r"(?-u:\b{{start-half}})(?:{inner})(?-u:\b{{end-half}})",
            ))
            .case_insensitive(ignore_case)
            .build()
            .ok()?;
            query.matcher = Matcher::Regex {
                expression,
                pattern_is_regex,
            };
        }
        query.grep = true;
        query.grep_invert = invert;
        Some(query)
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
    /// The equivalent pager search.
    pub fn seed(self, pattern: String, ignore_case: bool) -> Seed {
        let (pattern, regex) = match self {
            Self::Basic => (basic_to_extended(&pattern), true),
            Self::Extended => (pattern, true),
            Self::Fixed => (pattern, false),
        };
        Seed {
            pattern,
            regex,
            ignore_case,
        }
    }
}

/// Git's basic regexes escape grouping and quantifier operators. Translate
/// those escapes outside bracket expressions to the pager's regex syntax.
fn basic_to_extended(pattern: &str) -> String {
    const OPERATORS: &str = "+?|(){}";
    let mut rest = pattern;
    let mut translated = String::with_capacity(pattern.len());
    while let Some(ch) = rest.chars().next() {
        rest = &rest[ch.len_utf8()..];
        match ch {
            '\\' => {
                if let Some(escaped) = rest.chars().next() {
                    if !OPERATORS.contains(escaped) {
                        translated.push(ch);
                    }
                    translated.push(escaped);
                    rest = &rest[escaped.len_utf8()..];
                } else {
                    translated.push(ch);
                }
            }
            '[' => {
                translated.push(ch);
                // A leading ] is literal, including after the negation.
                let content = rest.strip_prefix('^').unwrap_or(rest);
                let mut tail = content.strip_prefix(']').unwrap_or(content);
                while let Some(index) = tail.find(['[', ']']) {
                    let after = &tail[index..];
                    tail = &after[1..];
                    if after.starts_with(']') {
                        break;
                    }
                    // A POSIX named class has its own closing bracket.
                    if let Some(class) = tail.strip_prefix(':') {
                        if let Some(end) = class.find(":]") {
                            tail = &class[end + 2..];
                        }
                    }
                }
                translated.push_str(&rest[..rest.len() - tail.len()]);
                rest = tail;
            }
            _ => {
                if OPERATORS.contains(ch) {
                    translated.push('\\');
                }
                translated.push(ch);
            }
        }
    }
    translated
}

impl Query {
    /// Fails with a one-line description of an invalid regex.
    pub fn compile(pattern: String, regex: bool, case: Case) -> Result<Self, String> {
        if !regex {
            return Ok(Self::text(pattern, case));
        }
        let ignore_case = match case {
            Case::Smart => !regex_has_uppercase(&pattern),
            Case::Sensitive => false,
            Case::Insensitive => true,
        };
        // Inline flags such as (?-i) still override this.
        let matcher = regex::RegexBuilder::new(&pattern)
            .case_insensitive(ignore_case)
            .build()
            .map_err(|error| {
                let error = error.to_string();
                let detail = error.lines().last().unwrap_or(&error);
                format!("Invalid regex: {}", detail.trim_start_matches("error: "))
            })?;
        Ok(Self {
            pattern,
            matcher: Matcher::Regex {
                expression: matcher,
                pattern_is_regex: true,
            },
            patch: false,
            grep: false,
            grep_invert: false,
        })
    }

    pub fn text(pattern: String, case: Case) -> Self {
        let exact = match case {
            Case::Smart => pattern.chars().any(char::is_uppercase),
            Case::Sensitive => true,
            Case::Insensitive => false,
        };
        let folded = pattern.to_lowercase();
        Self {
            pattern,
            matcher: Matcher::Literal { folded, exact },
            patch: false,
            grep: false,
            grep_invert: false,
        }
    }

    pub fn for_patch(mut self) -> Self {
        self.patch = true;
        self
    }

    pub fn is_patch(&self) -> bool {
        self.patch
    }

    pub fn is_grep(&self) -> bool {
        self.grep
    }

    pub fn is_inverted_grep(&self) -> bool {
        self.grep_invert
    }

    pub fn saved(&self) -> Saved {
        Saved {
            pattern: self.pattern.clone(),
            regex: matches!(
                self.matcher,
                Matcher::Regex {
                    pattern_is_regex: true,
                    ..
                }
            ),
        }
    }

    /// The lowercase literal for optimizations that depend on exact text.
    /// Matches contain it whether or not case matters.
    pub fn literal(&self) -> Option<&str> {
        match &self.matcher {
            Matcher::Literal { folded, .. } => Some(folded),
            Matcher::Regex { .. } => None,
        }
    }

    pub fn matches(&self, text: &str) -> bool {
        match &self.matcher {
            _ if self.pattern.is_empty() => false,
            Matcher::Literal { exact: true, .. } => text.contains(&self.pattern),
            Matcher::Literal { folded, .. } => text.to_lowercase().contains(folded),
            Matcher::Regex { expression, .. } => expression.is_match(text),
        }
    }

    pub fn ranges(&self, text: &str) -> Vec<Range<usize>> {
        match &self.matcher {
            _ if self.pattern.is_empty() => Vec::new(),
            Matcher::Literal { exact: true, .. } => text
                .match_indices(&self.pattern)
                .map(|(start, matched)| start..start + matched.len())
                .collect(),
            Matcher::Literal { folded, .. } => literal_ranges(text, folded),
            Matcher::Regex { expression, .. } => {
                expression.find_iter(text).map(|m| m.range()).collect()
            }
        }
    }
}

/// Whether a regex spells out an uppercase letter, unlike in escapes such as
/// `\W` or `\p{Lu}`. An unparsable one has none, as it won't compile anyway.
fn regex_has_uppercase(pattern: &str) -> bool {
    use regex_syntax::ast::{self, Ast, ClassSetItem, Literal, LiteralKind};
    struct Uppercase(bool);
    fn typed(literal: &Literal) -> bool {
        literal.kind == LiteralKind::Verbatim && literal.c.is_uppercase()
    }
    impl ast::Visitor for Uppercase {
        type Output = bool;
        type Err = ();
        fn finish(self) -> Result<bool, ()> {
            Ok(self.0)
        }
        fn visit_pre(&mut self, ast: &Ast) -> Result<(), ()> {
            if let Ast::Literal(literal) = ast {
                self.0 |= typed(literal);
            }
            Ok(())
        }
        fn visit_class_set_item_pre(&mut self, item: &ClassSetItem) -> Result<(), ()> {
            match item {
                ClassSetItem::Literal(literal) => self.0 |= typed(literal),
                ClassSetItem::Range(range) => self.0 |= typed(&range.start) || typed(&range.end),
                _ => {}
            }
            Ok(())
        }
    }
    ast::parse::Parser::new()
        .parse(pattern)
        .is_ok_and(|ast| ast::visit(&ast, Uppercase(false)).unwrap_or(false))
}

/// A literal search with smart case, as typed at the prompt.
impl From<String> for Query {
    fn from(pattern: String) -> Self {
        Self::text(pattern, Case::Smart)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smart_case_matches_case_only_for_typed_uppercase() {
        let smart = |pattern: &str, regex| {
            let query = Query::compile(pattern.into(), regex, Case::Smart).unwrap();
            query.matches("ab")
        };
        assert!(smart("ab", false) && !smart("aB", false));
        assert!(smart("a", true) && !smart("A", true) && !smart("[A-Z]", true));
        // Uppercase escapes and classes name no letter.
        assert!(smart(r"a\S", true) && smart(r"\p{Ll}\x42", true));
        assert!(smart("(?i)AB", true) && !smart("(?-i)Ab", true));
    }
}
