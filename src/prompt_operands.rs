//! Tracked paths offered as completions at the colon prompt.

use crate::git::{self, BackgroundRead, Cancel};

/// What the prompt can complete besides commands and options, read once
/// each time it opens.
#[derive(Default)]
pub struct Candidates {
    /// Relative to the current directory, as command arguments are, and sorted.
    paths: Vec<String>,
}

/// One candidate continuing the word being typed.
#[derive(Debug, PartialEq, Eq)]
pub struct Match {
    /// The whole word, unquoted.
    pub word: String,
    /// What to show for it: for a path, just the component being completed.
    pub label: String,
}

impl Candidates {
    pub fn start_loading() -> BackgroundRead<Self> {
        BackgroundRead::start(Self::load)
    }

    /// Outside a repository there is nothing to offer, which isn't an error.
    fn load(cancel: &Cancel) -> Self {
        Self {
            paths: tracked_paths(cancel),
        }
    }

    #[cfg(test)]
    pub fn from_paths(paths: &[&str]) -> Self {
        let mut paths: Vec<_> = paths.iter().map(|path| (*path).to_owned()).collect();
        paths.sort_unstable();
        Self { paths }
    }

    /// Candidates continuing `word`, ignoring case only when none match exactly.
    pub fn matches(&self, word: &str) -> Vec<Match> {
        [false, true]
            .into_iter()
            .map(|ignore_case| self.matching_paths(word, ignore_case))
            .find(|matches| !matches.is_empty())
            .unwrap_or_default()
    }

    /// Paths continuing `word` through its next component, so directories
    /// complete one level at a time.
    fn matching_paths(&self, word: &str, ignore_case: bool) -> Vec<Match> {
        let depth = word.matches('/').count();
        let asks_for_hidden = word.rsplit('/').next().unwrap_or("").starts_with('.');
        let mut matches: Vec<Match> = Vec::new();
        for path in &self.paths {
            if !continues(path, word, ignore_case) {
                continue;
            }
            let end = path
                .match_indices('/')
                .nth(depth)
                .map_or(path.len(), |(index, _)| index + 1);
            let path = &path[..end];
            let name = path.trim_end_matches('/').rfind('/').map_or(0, |i| i + 1);
            // As in shells, hidden files and ../ wait for a typed dot.
            if path[name..].starts_with('.') && !asks_for_hidden {
                continue;
            }
            // Sorting keeps the files of a directory together.
            if matches.last().is_none_or(|last| last.word != path) {
                matches.push(Match {
                    word: path.to_owned(),
                    label: path[name..].to_owned(),
                });
            }
        }
        matches
    }
}

fn continues(text: &str, start: &str, ignore_case: bool) -> bool {
    if !ignore_case {
        return text.starts_with(start);
    }
    let mut text = text.chars().flat_map(char::to_lowercase);
    start
        .chars()
        .flat_map(char::to_lowercase)
        .all(|c| text.next() == Some(c))
}

fn tracked_paths(cancel: &Cancel) -> Vec<String> {
    // The whole repository, with ../ leading out of a subdirectory.
    let mut command = git::read_command();
    command.args(["ls-files", "-z", "--", ":/"]);
    let mut paths = read_names(command, 0, cancel);
    paths.sort_unstable();
    // Conflicted files are listed once for each side.
    paths.dedup();
    paths
}

/// The names a Git command lists, besides those that can't be typed at the
/// prompt. None if it fails.
fn read_names(mut command: std::process::Command, separator: u8, cancel: &Cancel) -> Vec<String> {
    let Ok(output) = git::output_cancellable(&mut command, cancel) else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    output
        .stdout
        .split(|byte| *byte == separator)
        .filter_map(|name| std::str::from_utf8(name).ok())
        .filter(|name| !name.is_empty() && !name.contains(char::is_control))
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(candidates: &Candidates, word: &str) -> Vec<String> {
        candidates
            .matches(word)
            .into_iter()
            .map(|found| found.label)
            .collect()
    }

    #[test]
    fn paths_complete_one_component_at_a_time() {
        let candidates =
            Candidates::from_paths(&["Source/a/x.c", "Source/a/y.c", "Source/b.c", "Sound.txt"]);
        assert_eq!(labels(&candidates, "Sou"), ["Sound.txt", "Source/"]);
        assert_eq!(labels(&candidates, "Source/"), ["a/", "b.c"]);
        assert_eq!(candidates.matches("Source/a/y")[0].word, "Source/a/y.c");
        // Case is ignored only when nothing matches it.
        assert_eq!(candidates.matches("source/B")[0].word, "Source/b.c");
        assert!(labels(&candidates, "missing").is_empty());
    }

    #[test]
    fn hidden_files_and_parent_directories_wait_for_a_dot() {
        let candidates = Candidates::from_paths(&["../../top.c", "../near.c", ".hidden", "here.c"]);
        assert_eq!(labels(&candidates, ""), ["here.c"]);
        assert_eq!(labels(&candidates, "."), ["../", ".hidden"]);
        assert_eq!(labels(&candidates, "../"), ["near.c"]);
        assert_eq!(labels(&candidates, "../."), ["../"]);
        assert_eq!(labels(&candidates, "../../"), ["top.c"]);
    }
}
