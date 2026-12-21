//! Enclosing source definitions for displayed patch headers.

use std::collections::HashMap;

use pulldown_cmark::{Event, HeadingLevel, Tag};
use tree_sitter::{Language, Parser, Query, QueryCursor, StreamingIterator};

use crate::{ansi, blame, git};

/// A parser language with its compiled tags query.
struct Grammar {
    language: Language,
    query: Query,
    python: bool,
}

/// The grammar for a path, compiled once per language since compiling a
/// tags query takes long enough to stall drawing.
fn grammar(path: &[u8]) -> Option<&'static Grammar> {
    use tree_sitter_typescript::{LANGUAGE_TSX, LANGUAGE_TYPESCRIPT};
    let path = git::raw_path(path);
    // The first part names the grammar in the cache.
    let (id, language, tags) = match path.extension()?.to_str()? {
        "py" | "pyi" => (
            "python",
            tree_sitter_python::LANGUAGE,
            tree_sitter_python::TAGS_QUERY,
        ),
        "rs" => (
            "rust",
            tree_sitter_rust::LANGUAGE,
            tree_sitter_rust::TAGS_QUERY,
        ),
        "js" | "jsx" | "mjs" | "cjs" => (
            "javascript",
            tree_sitter_javascript::LANGUAGE,
            tree_sitter_javascript::TAGS_QUERY,
        ),
        "ts" | "mts" | "cts" => (
            "typescript",
            LANGUAGE_TYPESCRIPT,
            tree_sitter_typescript::TAGS_QUERY,
        ),
        "tsx" => ("tsx", LANGUAGE_TSX, tree_sitter_typescript::TAGS_QUERY),
        "go" => ("go", tree_sitter_go::LANGUAGE, tree_sitter_go::TAGS_QUERY),
        "java" => (
            "java",
            tree_sitter_java::LANGUAGE,
            tree_sitter_java::TAGS_QUERY,
        ),
        "c" => ("c", tree_sitter_c::LANGUAGE, tree_sitter_c::TAGS_QUERY),
        // Headers of either language parse as C++, see `source_definitions`.
        "h" | "cc" | "cpp" | "cxx" | "hh" | "hpp" | "hxx" => (
            "cpp",
            tree_sitter_cpp::LANGUAGE,
            tree_sitter_cpp::TAGS_QUERY,
        ),
        "rb" => (
            "ruby",
            tree_sitter_ruby::LANGUAGE,
            tree_sitter_ruby::TAGS_QUERY,
        ),
        "cs" => (
            "c_sharp",
            tree_sitter_c_sharp::LANGUAGE,
            tree_sitter_c_sharp::TAGS_QUERY,
        ),
        _ => return None,
    };
    type Cache = Vec<(&'static str, Option<&'static Grammar>)>;
    static CACHE: std::sync::Mutex<Cache> = std::sync::Mutex::new(Vec::new());
    let mut cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(&(_, cached)) = cache.iter().find(|(cached, _)| *cached == id) {
        return cached;
    }
    let language = Language::from(language);
    let query = if matches!(id, "typescript" | "tsx") {
        Query::new(
            &language,
            &format!("{}\n{tags}", tree_sitter_javascript::TAGS_QUERY),
        )
    } else {
        Query::new(&language, tags)
    };
    let compiled = query.ok().map(|query| {
        &*Box::leak(Box::new(Grammar {
            language,
            query,
            python: id == "python",
        }))
    });
    cache.push((id, compiled));
    compiled
}

struct Definition {
    start: usize,
    end: usize,
    label: String,
    hidden: bool,
}

/// The full extent of a tagged definition. C and C++ tag a function by its
/// declarator, which covers only the name and parameters, so a definition
/// widens to include its body.
fn definition_extent(node: tree_sitter::Node) -> tree_sitter::Node {
    if node.kind() != "function_declarator" {
        return node;
    }
    let mut current = node;
    while let Some(parent) = current.parent() {
        match parent.kind() {
            "function_definition" => return parent,
            kind if kind.ends_with("_declarator") => current = parent,
            _ => break,
        }
    }
    node
}

/// A source file's definitions, and whether its grammar is Python's.
fn source_definitions(path: &[u8], source: &[u8]) -> Option<(Vec<Definition>, bool)> {
    let primary = grammar(path)?;
    let (found, clean) = definitions(source, primary)?;
    // C++ parses most C, but not C naming things by C++ keywords, such as
    // `new` or `class`. Such headers parse as C.
    let c_header = git::raw_path(path).extension().and_then(|ext| ext.to_str()) == Some("h");
    if !clean && c_header {
        if let Some((found, true)) = grammar(b"header.c").and_then(|c| definitions(source, c)) {
            return Some((found, false));
        }
    }
    Some((found, primary.python))
}

/// Definitions, and whether the source parsed without errors.
fn definitions(source: &[u8], grammar: &Grammar) -> Option<(Vec<Definition>, bool)> {
    let Grammar {
        language, query, ..
    } = grammar;
    let mut parser = Parser::new();
    parser.set_language(language).ok()?;
    let tree = parser.parse(source, None)?;
    let captures = query.capture_names();
    let name_capture = query.capture_index_for_name("name");
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(query, tree.root_node(), source);
    let mut definitions = Vec::new();
    while let Some(found) = matches.next() {
        for capture in found.captures {
            if !matches!(
                captures[capture.index as usize],
                "definition.class"
                    | "definition.function"
                    | "definition.method"
                    | "definition.interface"
                    | "definition.module"
                    | "definition.struct"
                    | "definition.impl"
                    | "definition.trait"
                    | "definition.namespace"
                    | "definition.type"
            ) {
                continue;
            }
            let node = definition_extent(capture.node);
            // Decorators, annotations, attributes, and template parameters
            // can precede a definition on lines of their own. Label it from
            // the line that names it.
            let label_start = found
                .captures
                .iter()
                .find(|name| Some(name.index) == name_capture)
                .filter(|name| name.node.start_position().row > node.start_position().row)
                .map_or(node.start_byte(), |name| {
                    name.node.start_byte() - name.node.start_position().column
                });
            let label_line = source[label_start..node.end_byte()]
                .split(|&byte| byte == b'\n')
                .next()
                .unwrap_or_default();
            let first_line = String::from_utf8_lossy(label_line)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if !first_line.is_empty() && !first_line.chars().any(char::is_control) {
                definitions.push(Definition {
                    start: node.start_position().row + 1,
                    end: node.end_position().row + usize::from(node.end_position().column != 0),
                    label: first_line.chars().take(160).collect(),
                    hidden: false,
                });
            }
        }
    }
    definitions.sort_by_key(|scope| (scope.start, std::cmp::Reverse(scope.end)));
    definitions.dedup_by(|a, b| a.start == b.start && a.end == b.end && a.label == b.label);
    Some((definitions, !tree.root_node().has_error()))
}

fn markdown(path: &[u8]) -> bool {
    matches!(
        git::raw_path(path).extension().and_then(|ext| ext.to_str()),
        Some("md" | "markdown")
    )
}

pub(crate) fn supports(path: &[u8]) -> bool {
    markdown(path) || grammar(path).is_some()
}

fn markdown_definitions(source: &str) -> Vec<Definition> {
    let line_starts: Vec<_> = std::iter::once(0)
        .chain(source.match_indices('\n').map(|(offset, _)| offset + 1))
        .collect();
    let line_at = |offset| line_starts.partition_point(|&start| start <= offset);
    let mut scopes: Vec<Definition> = Vec::new();
    let mut headings: Vec<(HeadingLevel, usize)> = Vec::new();
    let mut paragraph = None;
    let mut heading = None;
    let mut text = String::new();
    let mut depth = 0;
    let mut collecting = false;
    for (event, range) in pulldown_cmark::Parser::new(source).into_offset_iter() {
        match event {
            Event::Start(tag) => {
                if depth == 0 {
                    let previous = paragraph.take();
                    text.clear();
                    collecting = matches!(tag, Tag::Heading { .. } | Tag::Paragraph);
                    match tag {
                        Tag::Heading { level, .. } => {
                            heading = Some((level, line_at(range.start)));
                        }
                        Tag::List(None) => {
                            if let Some(label) = previous {
                                scopes.push(Definition {
                                    start: line_at(range.start),
                                    end: line_at(range.end.saturating_sub(1)),
                                    label,
                                    hidden: false,
                                });
                            }
                        }
                        _ => {}
                    }
                }
                depth += 1;
            }
            Event::End(tag) => {
                depth -= 1;
                if depth != 0 {
                    continue;
                }
                if !collecting {
                    continue;
                }
                collecting = false;
                let label = text.split_whitespace().collect::<Vec<_>>().join(" ");
                let usable = !label.is_empty() && !label.chars().any(char::is_control);
                match tag {
                    pulldown_cmark::TagEnd::Heading(_) => {
                        let Some((level, start)) = heading.take() else {
                            continue;
                        };
                        while headings.last().is_some_and(|&(open, _)| open >= level) {
                            let (_, index) = headings.pop().unwrap();
                            scopes[index].end = start - 1;
                        }
                        if usable {
                            headings.push((level, scopes.len()));
                            scopes.push(Definition {
                                start,
                                end: line_starts.len(),
                                hidden: level == HeadingLevel::H1,
                                label: format!(
                                    "{} {}",
                                    "#".repeat(level as usize),
                                    label.chars().take(160).collect::<String>()
                                ),
                            });
                        }
                    }
                    pulldown_cmark::TagEnd::Paragraph if usable && label.chars().count() <= 80 => {
                        paragraph = Some(label);
                    }
                    _ => {}
                }
            }
            Event::Text(value) | Event::Code(value) if collecting => text.push_str(&value),
            Event::SoftBreak | Event::HardBreak if collecting => text.push(' '),
            _ if depth == 0 => paragraph = None,
            _ => {}
        }
    }
    scopes
}

fn targets(lines: &[&str]) -> Vec<(usize, Option<usize>, usize)> {
    lines
        .windows(2)
        .enumerate()
        .filter_map(|(row, pair)| {
            if !ansi::plain(pair[0]).starts_with("@@") {
                return None;
            }
            // Keep an empty first context row visible to str::lines.
            let patch = format!("{}\n{}\n", pair[0], pair[1]);
            let (parent, line) = blame::patch_position(&patch, 1)?;
            Some((row, parent, line))
        })
        .collect()
}

/// Larger files, typically generated, would take long enough to parse that
/// scrolling onto them would stall.
const MAX_SOURCE_BYTES: usize = 1 << 20;

/// Whether a breadcrumb drawn from `source` could contain the lowercase
/// `query`. Breadcrumbs keep the words of their source lines, so each word
/// of a match lies within a word of the source, of the lowercase hunk
/// `headers`, or of a separator or Markdown heading level. Markdown inline
/// markup joining words, as in `a**b**`, is rare enough to ignore.
fn could_match(source: &[u8], query: &str, headers: &str) -> bool {
    let source = String::from_utf8_lossy(source).to_lowercase();
    query.split_whitespace().all(|word| {
        word == "/"
            || word.bytes().all(|byte| byte == b'#')
            || source.contains(word)
            || headers.contains(word)
    })
}

/// Breadcrumb headers of a file's hunks, keyed by row within the patch.
/// Given a lowercase query, sources that can hold no breadcrumb matching it
/// are left unparsed, and the returned flag reports whether none were.
pub(crate) fn headers(
    lines: &[&str],
    path: &[u8],
    sides: &blame::PatchSides,
    repository: &git::Repository,
    textconv: bool,
    query: Option<&str>,
) -> (HashMap<usize, String>, bool) {
    if !supports(path) {
        return (HashMap::new(), true);
    }
    let mut snapshots = HashMap::new();
    let patch = lines.join("\n");
    let hunk_headers = query.map(|_| {
        lines
            .iter()
            .map(|line| ansi::plain(line).to_lowercase())
            .filter(|line| line.starts_with("@@"))
            .collect::<Vec<_>>()
            .join("\n")
    });
    let mut complete = true;
    let mut headers = HashMap::new();
    let mut previous_markdown_path: Vec<String> = Vec::new();
    for (row, parent, line) in targets(lines) {
        let scopes = snapshots.entry(parent).or_insert_with(|| {
            let (version, path) =
                blame::patch_file(sides, &patch, parent, path, repository).ok()?;
            let source = blame::snapshot_contents(&version, &path, repository, textconv).ok()?;
            if source.len() > MAX_SOURCE_BYTES || source.contains(&0) {
                return None;
            }
            if let Some((query, hunk_headers)) = query.zip(hunk_headers.as_deref()) {
                if !could_match(&source, query, hunk_headers) {
                    complete = false;
                    return None;
                }
            }
            if markdown(&path) {
                return Some((
                    markdown_definitions(&String::from_utf8_lossy(&source)),
                    false,
                    true,
                ));
            }
            let (scopes, python) = source_definitions(&path, &source)?;
            Some((scopes, python, false))
        });
        let Some((scopes, python, is_markdown)) = scopes else {
            previous_markdown_path.clear();
            continue;
        };
        let labels: Vec<_> = scopes
            .iter()
            .filter(|scope| scope.start <= line && line <= scope.end)
            .collect();
        let shared = if *is_markdown {
            let shared = labels
                .iter()
                .zip(&previous_markdown_path)
                .take_while(|(current, previous)| current.label == **previous)
                .count();
            let returned = shared == labels.len() && shared < previous_markdown_path.len();
            previous_markdown_path = labels.iter().map(|scope| scope.label.clone()).collect();
            if returned {
                // An empty suffix would read as still being in the section
                // just left, so name the one returned to.
                labels
                    .iter()
                    .rposition(|scope| !scope.hidden)
                    .unwrap_or(shared)
            } else {
                shared
            }
        } else {
            previous_markdown_path.clear();
            if labels.is_empty() {
                continue;
            }
            0
        };
        let raw = lines[row];
        let Some((closing, delimiters)) =
            raw.match_indices(|c: char| c.is_whitespace())
                .find_map(|(index, space)| {
                    let delimiters = raw[index + space.len()..]
                        .bytes()
                        .take_while(|&byte| byte == b'@')
                        .count();
                    (delimiters >= 2).then_some((index + space.len(), delimiters))
                })
        else {
            continue;
        };
        let mut header = format!("{}\x1b[m", &raw[..closing + delimiters]);
        let suffix: Vec<_> = labels[shared..]
            .iter()
            .filter(|scope| !scope.hidden)
            .map(|scope| scope.label.as_str())
            .collect();
        if !suffix.is_empty() {
            header.push(' ');
            header.push_str(&breadcrumb(&suffix, *python));
        }
        headers.insert(row, header);
    }
    (headers, complete)
}

fn breadcrumb(labels: &[&str], python: bool) -> String {
    let mut text = String::from(labels.first().copied().unwrap_or_default());
    for pair in labels.windows(2) {
        let separator = if python && pair[0].ends_with(':') {
            " "
        } else {
            " / "
        };
        text.push_str(separator);
        text.push_str(pair[1]);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::{git, CurrentDirGuard, TestDirectory};

    /// Hunk headers as displayed once scopes are resolved for every row.
    fn resolved_headers(mut app: crate::app::App) -> Vec<String> {
        app.resolve_hunk_scopes(0..app.show_rows.len());
        app.show_rows
            .iter()
            .map(|row| ansi::plain(&row.text))
            .filter(|line| line.starts_with("@@"))
            .collect()
    }

    #[test]
    fn hunk_scope_follows_leading_context_across_function_boundaries() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let before = "def preceding():\n    value = 1\n    return value\n\n\ndef old_name():\n    return 2\n";
        std::fs::write("example.py", before).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        std::fs::write("example.py", before.replace("old_name", "new_name")).unwrap();

        let headers = resolved_headers(git::load_diff_app(&[]).unwrap());
        assert_eq!(headers.len(), 1, "{headers:?}");
        assert!(headers[0].ends_with("def preceding():"), "{headers:?}");
    }

    #[test]
    fn markdown_hunks_include_heading_ancestry_and_bullet_list_intro() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let source = "Guide\n=====\n\n## Setup\n\nRun these *checks*:\n\n- Overview\n- Check one\n- Check two\n- First\n- Second\n\n```\n## Sample heading\n```\n\n## Usage\n\nExample\nBefore\n";
        std::fs::write("guide.md", source).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        std::fs::write(
            "guide.md",
            source
                .replace("- First", "- Updated")
                .replace("Before", "After"),
        )
        .unwrap();
        let headers = resolved_headers(git::load_diff_app(&[]).unwrap());
        assert_eq!(headers.len(), 2, "{headers:?}");
        assert!(
            headers[0].ends_with("## Setup / Run these checks:"),
            "{headers:?}"
        );
        assert!(headers[1].ends_with("## Usage"), "{headers:?}");
    }

    #[test]
    fn markdown_hunks_show_only_the_changed_suffix_of_the_path() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let gap = "filler\n".repeat(10);
        let source = format!(
            "# Guide\n\nTop old\n{gap}## Setup\n\n### First\n\nExample\nOne old\n{gap}Two old\n{gap}### Second\n\nExample\nThree old\n"
        );
        std::fs::write("guide.md", &source).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        std::fs::write("guide.md", source.replace(" old", " new")).unwrap();

        let headers: Vec<_> = resolved_headers(git::load_diff_app(&[]).unwrap())
            .into_iter()
            .map(|line| line.split_once(" @@").unwrap().1.trim_start().to_owned())
            .collect();
        assert_eq!(headers, ["", "## Setup / ### First", "", "### Second"]);
    }

    #[test]
    fn markdown_hunks_name_the_parent_they_return_to() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let gap = "filler\n\n".repeat(5);
        let source =
            format!("## Setup\n\nRun these:\n\n- Overview\n- Check one\n- Check two\n- One old\n- Two\n\n{gap}Last old\n");
        std::fs::write("guide.md", &source).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        std::fs::write("guide.md", source.replace(" old", " new")).unwrap();

        let headers: Vec<_> = resolved_headers(git::load_diff_app(&[]).unwrap())
            .into_iter()
            .map(|line| line.split_once(" @@").unwrap().1.trim_start().to_owned())
            .collect();
        assert_eq!(headers, ["## Setup / Run these:", "## Setup"]);
    }

    #[test]
    fn markdown_hunks_keep_breadcrumbs_despite_invalid_utf8() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let source = b"## Setup\n\nCaf\xe9 menu\n\nBefore\n";
        std::fs::write("guide.md", source).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        std::fs::write("guide.md", b"## Setup\n\nCaf\xe9 menu\n\nAfter\n").unwrap();

        let headers = resolved_headers(git::load_diff_app(&[]).unwrap());
        assert_eq!(headers.len(), 1, "{headers:?}");
        assert!(headers[0].ends_with("## Setup"), "{headers:?}");
    }

    #[test]
    fn reopening_a_patch_in_stat_mode_keeps_its_resolved_breadcrumb() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("guide.md", "## Setup\n\nBefore\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        std::fs::write("guide.md", "## Setup\n\nAfter\n").unwrap();
        let mut app = git::load_diff_app(&[]).unwrap();
        app.resolve_hunk_scopes(0..app.show_rows.len());
        let header = app
            .show_rows
            .iter()
            .find(|row| ansi::plain(&row.text).starts_with("@@"))
            .unwrap()
            .text
            .clone();
        assert!(header.ends_with("## Setup"));
        app.toggle_show_stat();
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        crate::input::handle(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut app,
        );
        app.resolve_hunk_scopes(0..app.show_rows.len());
        assert!(app.show_rows.iter().any(|row| row.text == header));
    }

    #[test]
    fn search_jumps_between_breadcrumbs_before_drawing_the_patch() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let before = format!("## Setup\n\n{}Before\n", "filler\n".repeat(12));
        let paths = ["first.md", "second.md"];
        for path in paths {
            std::fs::write(path, &before).unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        for path in paths {
            std::fs::write(path, before.replace("Before", "After")).unwrap();
        }

        let mut app = git::load_diff_app(&[]).unwrap();
        let headers: Vec<_> = app
            .show_rows
            .iter()
            .enumerate()
            .filter(|(_, row)| ansi::plain(&row.text).starts_with("@@"))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(headers.len(), 2);

        app.search = Some("## Setup".into());
        let first = headers[0];
        let second = headers[1];
        let unresolved = app.show_rows[second].text.clone();
        app.repeat_search(false);
        assert_eq!(app.search_match, Some((crate::app::Mode::Show, first)));
        assert_eq!(app.show_cursor, first);
        assert_eq!(app.show_rows[second].text, unresolved);

        app.repeat_search(false);
        assert_eq!(app.search_match, Some((crate::app::Mode::Show, second)));
        assert_eq!(app.show_cursor, second);
        assert_ne!(app.show_rows[second].text, unresolved);

        let mut app = git::load_diff_app(&[]).unwrap();
        app.show_cursor = app.show_rows.len() - 1;
        app.search = Some("Before".into());
        app.repeat_search(true);
        assert!(app.show_cursor > second);
        assert!(ansi::plain(&app.show_rows[app.show_cursor].text).starts_with("-Before"));
        assert_eq!(app.show_rows[second].text, unresolved);
    }

    #[test]
    fn drawing_stays_lazy_and_patch_search_can_be_cancelled() {
        use crossterm::event::{Event, KeyCode, KeyEvent};
        use ratatui::{backend::TestBackend, Terminal};

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let source = |value| format!("def function():\n    return {value}\n");
        let paths: Vec<_> = (0..40).map(|index| format!("file {index:02}.py")).collect();
        for path in &paths {
            std::fs::write(path, source(0)).unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        for path in &paths {
            std::fs::write(path, source(1)).unwrap();
        }

        let mut app = git::load_diff_app(&[]).unwrap();
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        let mut headers = |app: &mut crate::app::App| {
            terminal.draw(|frame| crate::ui::draw(frame, app)).unwrap();
            app.show_rows
                .iter()
                .map(|row| ansi::plain(&row.text))
                .filter(|line| line.starts_with("@@"))
                .map(|line| line.ends_with("def function():"))
                .collect::<Vec<_>>()
        };
        let resolved = headers(&mut app);
        assert!(resolved[0], "{resolved:?}");
        assert!(!resolved[resolved.len() - 1], "{resolved:?}");

        app.show_cursor = app.show_rows.len() - 1;
        let resolved = headers(&mut app);
        assert!(resolved[resolved.len() - 1], "{resolved:?}");

        app.search = Some("no such text".into());
        app.repeat_search(false);
        assert!(app.searching_hunks());
        crate::input::handle(Event::Key(KeyEvent::from(KeyCode::Esc)), &mut app);
        assert!(!app.searching_hunks());
        assert!(!app.poll_hunk_search());
        assert_eq!(app.search_match, None);

        app.repeat_search(false);
        while app.searching_hunks() {
            app.poll_hunk_search();
        }
        assert_eq!(app.message(), Some("Pattern not found: no such text"));

        // Parsing is skipped only for sources that cannot match, so a match
        // spanning the hunk header and its breadcrumb is still found.
        let mut app = git::load_diff_app(&[]).unwrap();
        app.search = Some("@@ def function".into());
        app.repeat_search(false);
        while app.searching_hunks() {
            app.poll_hunk_search();
        }
        let first = app
            .show_rows
            .iter()
            .position(|row| ansi::plain(&row.text).starts_with("@@"));
        assert_eq!(Some(app.show_cursor), first);
        let found = ansi::plain(&app.show_rows[app.show_cursor].text);
        assert!(found.ends_with("@@ def function():"), "{found}");
    }

    #[test]
    fn loading_an_untracked_file_cancels_patch_search() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let source = |value| format!("def function():\n    return {value}\n");
        let paths: Vec<_> = (0..40).map(|index| format!("file {index:02}.py")).collect();
        for path in &paths {
            std::fs::write(path, source(0)).unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        for path in &paths {
            std::fs::write(path, source(1)).unwrap();
        }
        std::fs::write("notes.txt", "untracked\n").unwrap();

        let mut app = git::load_diff_app(&[]).unwrap();
        app.search = Some("no such text".into());
        app.repeat_search(false);
        assert!(app.searching_hunks());
        // Loading the file shifts the source lines the search continues from.
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.text.contains("contents not loaded"))
            .unwrap();
        app.toggle_show_file();
        assert!(!app.show_text.contains("glog-lazy-untracked:"));
        assert!(!app.searching_hunks());
    }

    #[test]
    fn python_uses_a_space_only_after_a_displayed_colon() {
        let labels = ["class Example:", "def method(", "def nested():"];
        assert_eq!(
            breadcrumb(&labels, true),
            "class Example: def method( / def nested():"
        );
        assert_eq!(
            breadcrumb(&labels, false),
            "class Example: / def method( / def nested():"
        );
    }

    #[test]
    fn show_uses_enclosing_scopes_from_each_patch_side() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let before = "class CompositeLspServer(LspServer):\n    def __init__(\n        self,\n    ):\n        old = 1\n        self.port = 4\n";
        std::fs::write("server.py", before).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);

        let assert_header = |app| {
            let header = resolved_headers(app).swap_remove(0);
            assert!(
                header.ends_with("class CompositeLspServer(LspServer): def __init__("),
                "{header}"
            );
        };

        std::fs::write("server.py", before.replace("        old = 1\n", "")).unwrap();
        assert_header(git::load_diff_app(&[]).unwrap());
        git(&["commit", "-qam", "remove local"]);
        assert_header(git::load_show_app(&["HEAD".into()]).unwrap());

        // Committed Show uses its snapshot even as the working file changes.
        std::fs::write(
            "server.py",
            before.replace("self.port = 4", "self.port = 5"),
        )
        .unwrap();
        assert_header(git::load_diff_app(&[]).unwrap());
        git(&["commit", "-qam", "change port"]);
        std::fs::write("server.py", "unrelated = 0\n").unwrap();
        assert_header(git::load_show_app(&["HEAD".into()]).unwrap());
    }

    /// Labels of the definitions enclosing a 1-based line of a source file.
    fn labels_at(path: &str, source: impl AsRef<[u8]>, line: usize) -> Vec<String> {
        source_definitions(path.as_bytes(), source.as_ref())
            .unwrap()
            .0
            .into_iter()
            .filter(|scope| scope.start <= line && line <= scope.end)
            .map(|scope| scope.label)
            .collect()
    }

    #[test]
    fn typescript_includes_class_and_method_definitions() {
        let source = "class Example {\n  method(): number {\n    return 1;\n  }\n}\n";
        assert_eq!(
            labels_at("source.ts", source, 3),
            ["class Example {", "method(): number {"]
        );
    }

    #[test]
    fn labels_start_at_the_definition_name_line_past_decorators() {
        let java = "class Task {\n  @Override\n  public void run() {\n    work();\n  }\n}\n";
        assert_eq!(
            labels_at("Task.java", java, 4),
            ["class Task {", "public void run() {"]
        );
        let csharp = "[Serializable]\nclass Task {\n  void Run() {\n    Work();\n  }\n}\n";
        assert_eq!(
            labels_at("Task.cs", csharp, 4),
            ["class Task {", "void Run() {"]
        );
        let typescript = "@Component({})\nclass Task {\n  run() {\n    work();\n  }\n}\n";
        assert_eq!(
            labels_at("task.ts", typescript, 4),
            ["class Task {", "run() {"]
        );
        let cpp = "template <typename T>\nT twice(T value) {\n  return value * 2;\n}\n";
        assert_eq!(labels_at("twice.cpp", cpp, 3), ["T twice(T value) {"]);
    }

    #[test]
    fn labels_collapse_tabs_in_signatures() {
        let source = "static\tint\tadd(void) {\n\treturn 1;\n}\n";
        assert_eq!(labels_at("add.c", source, 2), ["static int add(void) {"]);
    }

    #[test]
    fn labels_ignore_invalid_utf8_in_definition_bodies() {
        let source = b"int parse(void) {\n    /* caf\xe9 */\n    return 1;\n}\n";
        assert_eq!(labels_at("parse.c", source, 3), ["int parse(void) {"]);
    }

    #[test]
    fn headers_parse_as_cpp_or_c() {
        // C would end the struct at the member function's body.
        let source = "struct Gain\n{\n    void copy() noexcept\n    {\n        auto x = 1;\n    }\n\n    double gain = 1.0;\n};\n";
        assert_eq!(labels_at("gain.h", source, 8), ["struct Gain"]);
        let source = "int renew(int new) {\n    return new + 1;\n}\n";
        assert_eq!(labels_at("renew.h", source, 2), ["int renew(int new) {"]);
    }

    #[test]
    fn c_and_cpp_functions_enclose_their_bodies() {
        let source = "int add(int a, int b) {\n    int sum = a + b;\n    return sum;\n}\n";
        assert_eq!(labels_at("math.c", source, 3), ["int add(int a, int b) {"]);
        let source = "class Example {\n  void run() {\n    work();\n  }\n};\n\nvoid Example::stop() {\n  rest();\n}\n";
        assert_eq!(
            labels_at("example.cpp", source, 3),
            ["class Example {", "void run() {"]
        );
        assert_eq!(
            labels_at("example.cpp", source, 8),
            ["void Example::stop() {"]
        );
    }
}
