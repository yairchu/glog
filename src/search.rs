//! A submitted pager search, shared by navigation and highlighting.
use std::{fmt, ops::Range};

#[derive(Clone)]
pub struct Query {
    pattern: String,
    matcher: Matcher,
    patch: bool,
    grep: bool,
}

#[derive(Clone)]
enum Matcher {
    Literal {
        /// The lowercase pattern, which case-insensitive searches match.
        folded: String,
        exact: bool,
    },
    Regex(regex::Regex),
    GitRegex(regex::bytes::Regex),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Case {
    /// Matches case only when the pattern has an uppercase letter.
    Smart,
    Sensitive,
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
    /// Git's case folding depends on the command and locale.
    pub fn query(self) -> Option<Query> {
        if (self.ignore_case && !self.regex)
            || self.pattern.is_empty()
            // A replacement character can come from decoding the patch.
            || self.pattern.contains(['\n', char::REPLACEMENT_CHARACTER])
            || (self.regex && !simple_posix_regex(&self.pattern))
        {
            return None;
        }
        if !self.regex {
            return Some(Query::text(self.pattern, Case::Sensitive));
        }
        // Git runs log in the C locale, where regexes operate on bytes.
        let matcher = regex::bytes::RegexBuilder::new(&self.pattern)
            .unicode(false)
            .case_insensitive(self.ignore_case)
            .build()
            .ok()?;
        Some(Query {
            pattern: self.pattern,
            matcher: Matcher::GitRegex(matcher),
            patch: false,
            grep: false,
        })
    }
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
            matcher: Matcher::Regex(matcher),
            patch: false,
            grep: false,
        })
    }

    pub fn text(pattern: String, case: Case) -> Self {
        let exact = match case {
            Case::Smart => pattern.chars().any(char::is_uppercase),
            Case::Sensitive => true,
        };
        let folded = pattern.to_lowercase();
        Self {
            pattern,
            matcher: Matcher::Literal { folded, exact },
            patch: false,
            grep: false,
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

    pub fn for_grep(mut self) -> Self {
        self.grep = true;
        self
    }

    pub fn saved(&self) -> Saved {
        Saved {
            pattern: self.pattern.clone(),
            regex: matches!(self.matcher, Matcher::Regex(_) | Matcher::GitRegex(_)),
        }
    }

    /// The lowercase literal for optimizations that depend on exact text.
    /// Matches contain it whether or not case matters.
    pub fn literal(&self) -> Option<&str> {
        match &self.matcher {
            Matcher::Literal { folded, .. } => Some(folded),
            Matcher::Regex(_) | Matcher::GitRegex(_) => None,
        }
    }

    pub fn matches(&self, text: &str) -> bool {
        match &self.matcher {
            _ if self.pattern.is_empty() => false,
            Matcher::Literal { exact: true, .. } => text.contains(&self.pattern),
            Matcher::Literal { folded, .. } => text.to_lowercase().contains(folded),
            Matcher::Regex(expression) => expression.is_match(text),
            Matcher::GitRegex(expression) => expression.is_match(text.as_bytes()),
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
            Matcher::Regex(expression) => expression.find_iter(text).map(|m| m.range()).collect(),
            Matcher::GitRegex(expression) => expression
                .find_iter(text.as_bytes())
                .filter(|matched| !matched.is_empty())
                .map(|matched| {
                    // A byte match can end inside a character. Highlight the
                    // whole character so rendering can slice the UTF-8 text.
                    text.floor_char_boundary(matched.start())
                        ..text.ceil_char_boundary(matched.end())
                })
                .collect(),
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

/// Only import the common subset of Git's POSIX syntax and the pager's
/// regex syntax. Successful compilation alone doesn't imply the same meaning.
fn simple_posix_regex(pattern: &str) -> bool {
    use regex_syntax::ast::{self, Ast, ClassSet, ClassSetItem, LiteralKind};

    struct Simple {
        variable_repeat: bool,
    }
    impl ast::Visitor for Simple {
        type Output = ();
        type Err = ();

        fn finish(self) -> Result<(), ()> {
            Ok(())
        }

        fn visit_pre(&mut self, ast: &Ast) -> Result<(), ()> {
            match ast {
                Ast::Empty(_) | Ast::Concat(_) => Ok(()),
                Ast::Literal(l) if matches!(l.kind, LiteralKind::Verbatim | LiteralKind::Meta) => {
                    Ok(())
                }
                Ast::Assertion(a)
                    if matches!(
                        a.kind,
                        ast::AssertionKind::StartLine | ast::AssertionKind::EndLine
                    ) =>
                {
                    Ok(())
                }
                Ast::Group(g) if matches!(g.kind, ast::GroupKind::CaptureIndex(_)) => Ok(()),
                // POSIX chooses the longest match at a given start. A lone
                // greedy variable repeat of a fixed-width atom can do the same.
                Ast::Repetition(r) => {
                    let fixed_width_atom = match r.ast.as_ref() {
                        // The C locale repeats the last byte of a multibyte
                        // literal, while the pager repeats the character.
                        Ast::Literal(l) => l.c.is_ascii(),
                        Ast::ClassBracketed(_) => true,
                        _ => false,
                    };
                    if !r.greedy || !fixed_width_atom {
                        return Err(());
                    }
                    use ast::{RepetitionKind::Range, RepetitionRange::Exactly};
                    if matches!(r.op.kind, Range(Exactly(_))) {
                        return Ok(());
                    }
                    if std::mem::replace(&mut self.variable_repeat, true) {
                        return Err(());
                    }
                    Ok(())
                }
                // A wildcard or negated class can consume arbitrary source bytes.
                // Show decodes the patch as UTF-8, which can replace those bytes.
                // Git also treats &&, -- and ~~ as literal bracket contents.
                Ast::ClassBracketed(c) if !c.negated && matches!(c.kind, ClassSet::Item(_)) => {
                    Ok(())
                }
                _ => Err(()),
            }
        }

        // Named classes depend on Git's locale. Escapes and nested brackets
        // also have different meanings inside POSIX bracket expressions.
        fn visit_class_set_item_pre(&mut self, item: &ClassSetItem) -> Result<(), ()> {
            match item {
                ClassSetItem::Union(_) => Ok(()),
                ClassSetItem::Literal(l) if l.kind == LiteralKind::Verbatim => Ok(()),
                ClassSetItem::Range(r)
                    if r.start.kind == LiteralKind::Verbatim
                        && r.end.kind == LiteralKind::Verbatim =>
                {
                    Ok(())
                }
                _ => Err(()),
            }
        }
    }

    ast::parse::Parser::new().parse(pattern).is_ok_and(|ast| {
        ast::visit(
            &ast,
            Simple {
                variable_repeat: false,
            },
        )
        .is_ok()
    })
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
    fn imported_git_patterns_exclude_matches_that_depend_on_undecodable_bytes() {
        let seed = |pattern: &str, regex| {
            Seed {
                pattern: pattern.into(),
                regex,
                ignore_case: false,
            }
            .query()
        };
        assert!(seed("^.$", true).is_none());
        assert!(seed("^[^a]$", true).is_none());
        assert!(seed("�", true).is_none());
        assert!(seed("�", false).is_none());
        assert!(seed("^é$", true).unwrap().matches("é"));
        assert!(seed(r"^\.$", true).unwrap().matches("."));
        assert!(seed("^[a-z]+$", true).unwrap().matches("abc"));
    }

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
