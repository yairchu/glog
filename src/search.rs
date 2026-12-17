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
    Perl {
        expression: pcre2::bytes::Regex,
        check_boundaries: bool,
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
    pub syntax: Syntax,
    pub ignore_case: bool,
}

impl Seed {
    /// The search the pattern seeds, unless the pager can't represent it.
    pub fn query(self) -> Option<Query> {
        self.compile(false)
    }

    pub fn grep_query(self, whole_word: bool, invert: bool) -> Option<Query> {
        let mut query = self.compile(whole_word)?;
        query.grep = true;
        query.grep_invert = invert;
        Some(query)
    }

    fn compile(self, whole_word: bool) -> Option<Query> {
        if self.pattern.is_empty() || self.pattern.contains('\n') {
            return None;
        }
        if self.syntax == Syntax::Perl {
            return self.perl_query(whole_word);
        }
        let pattern = if self.syntax == Syntax::Basic {
            basic_to_extended(&self.pattern)
        } else {
            self.pattern
        };
        let case = if self.ignore_case {
            Case::Insensitive
        } else {
            Case::Sensitive
        };
        let pattern_is_regex = self.syntax != Syntax::Fixed;
        if pattern_is_regex && !simple_posix_regex(&pattern) {
            return None;
        }
        if !whole_word {
            return Query::compile(pattern, pattern_is_regex, case).ok();
        }
        let inner = if pattern_is_regex {
            std::borrow::Cow::Borrowed(pattern.as_str())
        } else {
            std::borrow::Cow::Owned(regex::escape(&pattern))
        };
        // Git checks the adjacent characters even if the matched text
        // starts or ends with punctuation.
        let expression = regex::RegexBuilder::new(&format!(
            r"(?-u:\b{{start-half}})(?:{inner})(?-u:\b{{end-half}})",
        ))
        .case_insensitive(self.ignore_case)
        .build()
        .ok()?;
        Some(Query {
            pattern,
            matcher: Matcher::Regex {
                expression,
                pattern_is_regex,
            },
            patch: false,
            grep: false,
            grep_invert: false,
        })
    }

    fn perl_query(self, whole_word: bool) -> Option<Query> {
        let mut builder = pcre2::bytes::RegexBuilder::new();
        builder
            .caseless(self.ignore_case)
            .multi_line(true)
            .ucp(utf8_locale())
            .jit_if_available(true);
        // Let the engine backtrack to another alternative at the word
        // boundary. Some patterns require a directive at the very start,
        // so retain those and check their reported ranges separately.
        let wrapped = whole_word
            .then(|| {
                builder
                    .build(&format!(
                        r"(?<!(?-i:[A-Za-z0-9_]))(?:{})(?!(?-i:[A-Za-z0-9_]))",
                        self.pattern
                    ))
                    .ok()
            })
            .flatten();
        let check_boundaries = whole_word && wrapped.is_none();
        let expression = wrapped.or_else(|| builder.build(&self.pattern).ok())?;
        Some(Query {
            pattern: self.pattern,
            matcher: Matcher::Perl {
                expression,
                check_boundaries,
            },
            patch: false,
            grep: false,
            grep_invert: false,
        })
    }
}

fn utf8_locale() -> bool {
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|value| !value.is_empty());
    locale.map_or(cfg!(windows), |value| {
        let value = value.to_string_lossy();
        let encoding = value
            .split_once('.')
            .map_or(value.as_ref(), |(_, suffix)| suffix);
        let encoding = encoding.split('@').next().unwrap_or_default();
        encoding.eq_ignore_ascii_case("utf-8") || encoding.eq_ignore_ascii_case("utf8")
    })
}

/// How Git reads a pattern.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Syntax {
    #[default]
    Basic,
    Extended,
    Fixed,
    Perl,
}

impl Syntax {
    /// The equivalent pager search.
    pub fn seed(self, pattern: String, ignore_case: bool) -> Seed {
        Seed {
            pattern,
            syntax: self,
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
                } | Matcher::Perl { .. }
            ),
        }
    }

    /// The lowercase literal for optimizations that depend on exact text.
    /// Matches contain it whether or not case matters.
    pub fn literal(&self) -> Option<&str> {
        match &self.matcher {
            Matcher::Literal { folded, .. } => Some(folded),
            Matcher::Regex { .. } | Matcher::Perl { .. } => None,
        }
    }

    pub fn matches(&self, text: &str) -> bool {
        match &self.matcher {
            _ if self.pattern.is_empty() => false,
            Matcher::Literal { exact: true, .. } => text.contains(&self.pattern),
            Matcher::Literal { folded, .. } => text.to_lowercase().contains(folded),
            Matcher::Regex { expression, .. } => expression.is_match(text),
            Matcher::Perl {
                expression,
                check_boundaries: false,
            } => expression.is_match(text.as_bytes()).unwrap_or(false),
            Matcher::Perl {
                expression,
                check_boundaries: true,
            } => perl_matches(expression, text, true).next().is_some(),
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
            Matcher::Perl {
                expression,
                check_boundaries,
            } => perl_matches(expression, text, *check_boundaries)
                .map(|range| {
                    let start = text.floor_char_boundary(range.start);
                    let end = if range.is_empty() {
                        start
                    } else {
                        text.ceil_char_boundary(range.end)
                    };
                    start..end
                })
                .collect(),
        }
    }
}

fn perl_matches<'a>(
    expression: &'a pcre2::bytes::Regex,
    text: &'a str,
    check_boundaries: bool,
) -> impl Iterator<Item = Range<usize>> + 'a {
    let bytes = text.as_bytes();
    let word_byte = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'_';
    expression
        .find_iter(bytes)
        .map_while(Result::ok)
        .map(|matched| matched.start()..matched.end())
        .filter(move |range| {
            !check_boundaries
                || (!range
                    .start
                    .checked_sub(1)
                    .and_then(|index| bytes.get(index))
                    .is_some_and(word_byte)
                    && !bytes.get(range.end).is_some_and(word_byte))
        })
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

    struct Simple;
    impl ast::Visitor for Simple {
        type Output = ();
        type Err = ();

        fn finish(self) -> Result<(), ()> {
            Ok(())
        }

        fn visit_pre(&mut self, ast: &Ast) -> Result<(), ()> {
            match ast {
                Ast::Empty(_) | Ast::Dot(_) | Ast::Concat(_) | Ast::Alternation(_) => Ok(()),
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
                Ast::Repetition(r) if r.greedy => Ok(()),
                // Git treats &&, -- and ~~ as bracket contents, not set operations.
                Ast::ClassBracketed(c) if matches!(c.kind, ClassSet::Item(_)) => Ok(()),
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

    ast::parse::Parser::new()
        .parse(pattern)
        .is_ok_and(|ast| ast::visit(&ast, Simple).is_ok())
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
    fn perl_byte_matches_highlight_complete_characters() {
        let query = Query {
            pattern: r"\C".into(),
            matcher: Matcher::Perl {
                expression: pcre2::bytes::Regex::new(r"\C").unwrap(),
                check_boundaries: false,
            },
            patch: false,
            grep: true,
            grep_invert: false,
        };
        assert!(query.matches("é"));
        let ranges = query.ranges("é");
        assert!(!ranges.is_empty());
        assert!(ranges.into_iter().all(|range| &"é"[range] == "é"));
    }

    #[test]
    fn perl_whole_word_search_preserves_backreferences_and_start_directives() {
        for pattern in [r"(ab)\1", r"(*NO_JIT)(ab)\1"] {
            let query = Syntax::Perl
                .seed(pattern.into(), false)
                .grep_query(true, false)
                .unwrap();
            assert!(!query.matches("ababx"));
            let text = "xabab abab ababx";
            let matches: Vec<_> = query
                .ranges(text)
                .into_iter()
                .map(|range| &text[range])
                .collect();
            assert_eq!(matches, ["abab"]);
        }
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
