//! Enclosing source definitions for displayed patch headers.

use std::collections::HashMap;

use tree_sitter::{Language, Parser, Query, QueryCursor, StreamingIterator};

use crate::{ansi, blame, git, hunk};

fn grammar(path: &[u8]) -> Option<(Language, std::borrow::Cow<'static, str>)> {
    let path = git::raw_path(path);
    let extension = path.extension()?.to_str()?;
    let (grammar, tags) = match extension {
        "py" | "pyi" => (tree_sitter_python::LANGUAGE, tree_sitter_python::TAGS_QUERY),
        "rs" => (tree_sitter_rust::LANGUAGE, tree_sitter_rust::TAGS_QUERY),
        "js" | "jsx" | "mjs" | "cjs" => (
            tree_sitter_javascript::LANGUAGE,
            tree_sitter_javascript::TAGS_QUERY,
        ),
        "ts" | "mts" | "cts" => (
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
            tree_sitter_typescript::TAGS_QUERY,
        ),
        "tsx" => (
            tree_sitter_typescript::LANGUAGE_TSX,
            tree_sitter_typescript::TAGS_QUERY,
        ),
        "go" => (tree_sitter_go::LANGUAGE, tree_sitter_go::TAGS_QUERY),
        "java" => (tree_sitter_java::LANGUAGE, tree_sitter_java::TAGS_QUERY),
        "c" | "h" => (tree_sitter_c::LANGUAGE, tree_sitter_c::TAGS_QUERY),
        "cc" | "cpp" | "cxx" | "hh" | "hpp" | "hxx" => {
            (tree_sitter_cpp::LANGUAGE, tree_sitter_cpp::TAGS_QUERY)
        }
        "rb" => (tree_sitter_ruby::LANGUAGE, tree_sitter_ruby::TAGS_QUERY),
        "cs" => (
            tree_sitter_c_sharp::LANGUAGE,
            tree_sitter_c_sharp::TAGS_QUERY,
        ),
        _ => return None,
    };
    let tags = if matches!(extension, "ts" | "mts" | "cts" | "tsx") {
        format!("{}\n{tags}", tree_sitter_javascript::TAGS_QUERY).into()
    } else {
        tags.into()
    };
    Some((grammar.into(), tags))
}

struct Definition {
    start: usize,
    end: usize,
    label: String,
}

fn definitions(source: &[u8], language: &Language, tags: &str) -> Option<Vec<Definition>> {
    let mut parser = Parser::new();
    parser.set_language(language).ok()?;
    let tree = parser.parse(source, None)?;
    let query = Query::new(language, tags).ok()?;
    let captures = query.capture_names();
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(&query, tree.root_node(), source);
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
            let node = capture.node;
            let first_line = node
                .utf8_text(source)
                .ok()
                .unwrap_or_default()
                .lines()
                .next()
                .unwrap_or_default()
                .trim();
            if !first_line.is_empty() && !first_line.chars().any(char::is_control) {
                definitions.push(Definition {
                    start: node.start_position().row + 1,
                    end: node.end_position().row + usize::from(node.end_position().column != 0),
                    label: first_line.chars().take(160).collect(),
                });
            }
        }
    }
    definitions.sort_by_key(|scope| (scope.start, std::cmp::Reverse(scope.end)));
    definitions.dedup_by(|a, b| a.start == b.start && a.end == b.end && a.label == b.label);
    Some(definitions)
}

fn targets(lines: &[&str]) -> Vec<(usize, Option<usize>, usize)> {
    let headers: Vec<_> = lines
        .iter()
        .enumerate()
        .filter_map(|(row, line)| {
            hunk::header(&ansi::plain(line)).map(|header| (row, header.old.len()))
        })
        .collect();
    headers
        .iter()
        .enumerate()
        .filter_map(|(index, &(start, parents))| {
            let end = headers.get(index + 1).map_or(lines.len(), |&(row, _)| row);
            let patch = &lines[start..end];
            let mut deletion = None;
            let mut addition = None;
            for (row, line) in patch.iter().enumerate().skip(1) {
                let plain = ansi::plain(line);
                let Some(prefix) = plain.as_bytes().get(..parents) else {
                    continue;
                };
                if prefix.contains(&b'-') {
                    deletion.get_or_insert(row);
                } else if prefix.contains(&b'+') {
                    addition = Some(row);
                    break;
                }
            }
            let row = addition.or(deletion)?;
            let (parent, line) = blame::patch_position(&patch.join("\n"), row)?;
            Some((start, parent, line))
        })
        .collect()
}

pub(crate) fn headers(
    lines: &[&str],
    path: &[u8],
    sides: &blame::PatchSides,
    repository: &git::Repository,
    textconv: bool,
) -> HashMap<usize, String> {
    if grammar(path).is_none() {
        return HashMap::new();
    }
    let mut snapshots = HashMap::new();
    let patch = lines.join("\n");
    let mut headers = HashMap::new();
    for (row, parent, line) in targets(lines) {
        let scopes = snapshots.entry(parent).or_insert_with(|| {
            let (version, path) =
                blame::patch_file(sides, &patch, parent, path, repository).ok()?;
            let (language, tags) = grammar(&path)?;
            let source = blame::snapshot_contents(&version, &path, repository, textconv).ok()?;
            if source.contains(&0) {
                return None;
            }
            let scopes = definitions(&source, &language, &tags)?;
            Some((scopes, language.name() == Some("python")))
        });
        let Some((scopes, python)) = scopes else {
            continue;
        };
        let labels: Vec<_> = scopes
            .iter()
            .filter(|scope| scope.start <= line && line <= scope.end)
            .map(|scope| scope.label.as_str())
            .collect();
        if labels.is_empty() {
            continue;
        }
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
        headers.insert(
            row,
            format!(
                "{}\x1b[m {}",
                &raw[..closing + delimiters],
                breadcrumb(&labels, *python)
            ),
        );
    }
    headers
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

        let assert_header = |app: &crate::app::App| {
            let header = app
                .show_rows
                .iter()
                .map(|row| ansi::plain(&row.text))
                .find(|line| line.starts_with("@@"))
                .unwrap();
            assert!(
                header.ends_with("class CompositeLspServer(LspServer): def __init__("),
                "{header}"
            );
        };

        std::fs::write("server.py", before.replace("        old = 1\n", "")).unwrap();
        assert_header(&git::load_diff_app(&[]).unwrap());
        git(&["commit", "-qam", "remove local"]);
        assert_header(&git::load_show_app(&["HEAD".into()]).unwrap());

        // Committed Show uses its snapshot even as the working file changes.
        std::fs::write(
            "server.py",
            before.replace("self.port = 4", "self.port = 5"),
        )
        .unwrap();
        assert_header(&git::load_diff_app(&[]).unwrap());
        git(&["commit", "-qam", "change port"]);
        std::fs::write("server.py", "unrelated = 0\n").unwrap();
        assert_header(&git::load_show_app(&["HEAD".into()]).unwrap());
    }

    #[test]
    fn typescript_includes_class_and_method_definitions() {
        let (language, query) = grammar(b"source.ts").unwrap();
        let scopes = definitions(
            b"class Example {\n  method(): number {\n    return 1;\n  }\n}\n",
            &language,
            &query,
        )
        .unwrap();
        let labels: Vec<_> = scopes
            .iter()
            .filter(|scope| scope.start <= 3 && 3 <= scope.end)
            .map(|scope| scope.label.as_str())
            .collect();
        assert_eq!(labels, ["class Example {", "method(): number {"]);
    }
}
