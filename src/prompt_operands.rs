//! Tracked paths and revisions offered as completions at the colon prompt.

use crate::git::{self, BackgroundRead, Cancel};

/// What the prompt can complete besides commands and options, read once
/// each time it opens.
#[derive(Default)]
pub struct Candidates {
    /// Relative to the current directory, as command arguments are, and sorted.
    paths: Vec<String>,
    /// HEAD, branches, remote branches, and tags, each with what it is.
    revisions: Vec<(String, &'static str)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Path,
    Revision,
}

/// One candidate continuing the word being typed.
#[derive(Debug, PartialEq, Eq)]
pub struct Match {
    /// The whole word, unquoted.
    pub word: String,
    /// What to show for it: for a path, just the component being completed.
    pub label: String,
    pub summary: &'static str,
}

impl Candidates {
    pub fn start_loading() -> BackgroundRead<Self> {
        BackgroundRead::start(Self::load)
    }

    /// Outside a repository there is nothing to offer, which isn't an error.
    fn load(cancel: &Cancel) -> Self {
        Self {
            paths: tracked_paths(cancel),
            revisions: revisions(cancel),
        }
    }

    #[cfg(test)]
    pub fn from_paths(paths: &[&str]) -> Self {
        let mut paths: Vec<_> = paths.iter().map(|path| (*path).to_owned()).collect();
        paths.sort_unstable();
        Self {
            paths,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub fn with_branches(mut self, names: &[&str]) -> Self {
        self.revisions = names
            .iter()
            .map(|name| ((*name).to_owned(), "branch"))
            .collect();
        self
    }

    /// Candidates of `kinds`, in their order, continuing `word`, ignoring case only when none match exactly.
    pub fn matches(&self, word: &str, kinds: &[Kind]) -> Vec<Match> {
        [false, true]
            .into_iter()
            .map(|ignore_case| {
                kinds
                    .iter()
                    .flat_map(|kind| match kind {
                        Kind::Path => self.matching_paths(word, ignore_case),
                        Kind::Revision => self.matching_revisions(word, ignore_case),
                    })
                    .collect::<Vec<_>>()
            })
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
                    summary: "",
                });
            }
        }
        matches
    }

    /// Revisions continuing `word`, or its last endpoint if it is a range.
    fn matching_revisions(&self, word: &str, ignore_case: bool) -> Vec<Match> {
        let start = match word.rfind("..") {
            Some(dots) => dots + 2,
            None => usize::from(word.starts_with('^')),
        };
        let (before, name) = word.split_at(start);
        self.revisions
            .iter()
            .filter(|(revision, _)| continues(revision, name, ignore_case))
            .map(|(revision, summary)| Match {
                word: format!("{before}{revision}"),
                label: revision.clone(),
                summary,
            })
            .collect()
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

fn revisions(cancel: &Cancel) -> Vec<(String, &'static str)> {
    let mut command = git::read_command();
    command.args([
        "for-each-ref",
        "--format=%(refname) %(refname:short)",
        "refs/heads/",
        "refs/remotes/",
        "refs/tags/",
    ]);
    let refs = read_names(command, b'\n', cancel);
    let mut revisions = Vec::with_capacity(refs.len() + 1);
    if !refs.is_empty() {
        revisions.push(("HEAD".to_owned(), "current commit"));
    }
    revisions.extend(refs.iter().filter_map(|line| {
        let (full, short) = line.split_once(' ')?;
        let summary = if full.starts_with("refs/heads/") {
            "branch"
        } else if full.starts_with("refs/tags/") {
            "tag"
        } else if full.ends_with("/HEAD") {
            // An alias of a remote branch that is listed itself.
            return None;
        } else {
            "remote branch"
        };
        Some((short.to_owned(), summary))
    }));
    revisions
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
            .matches(word, &[Kind::Path])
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
        assert_eq!(
            candidates.matches("Source/a/y", &[Kind::Path])[0].word,
            "Source/a/y.c"
        );
        // Case is ignored only when nothing matches it.
        assert_eq!(
            candidates.matches("source/B", &[Kind::Path])[0].word,
            "Source/b.c"
        );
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
