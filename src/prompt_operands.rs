//! Tracked paths and revisions offered as completions at the colon prompt.

use std::{borrow::Cow, sync::mpsc::TryRecvError};

use crate::{
    git::{self, BackgroundRead, Cancel},
    range_diff::suggestions::{self, Suggestion},
};

/// What the prompt can complete besides commands and options.
#[derive(Default)]
pub struct Candidates {
    names: Names,
    loading_names: Option<BackgroundRead<Names>>,
    commits: Commits,
    loading_commits: Option<(String, BackgroundRead<Vec<Commit>>)>,
    /// Range-diffs worth making, or None until the prompt needs them.
    comparisons: Option<Vec<Suggestion>>,
    loading_comparisons: Option<BackgroundRead<Vec<Suggestion>>>,
}

/// Read once each time the prompt opens.
#[derive(Default)]
struct Names {
    /// Relative to the current directory, as command arguments are, and sorted.
    paths: Vec<String>,
    /// HEAD, branches, remote branches, and tags, each with what it is.
    revisions: Vec<(String, &'static str)>,
}

/// The commits whose hashes start with `prefix`, looked up as it is typed.
#[derive(Default)]
struct Commits {
    /// Empty until the first lookup.
    prefix: String,
    found: Vec<Commit>,
}

struct Commit {
    hash: String,
    /// The length of the hash's unique abbreviation.
    abbreviation: usize,
    subject: String,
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
    pub summary: Cow<'static, str>,
}

impl Candidates {
    /// Read the names again, offering those already read until then, and
    /// forget what else was looked up.
    pub fn reload(&mut self) {
        self.loading_names = Some(BackgroundRead::start(Names::load));
        self.commits = Commits::default();
        self.loading_commits = None;
        self.comparisons = None;
        self.loading_comparisons = None;
    }

    /// Look for range-diffs to suggest, once each time the prompt opens.
    pub fn load_comparisons(&mut self) {
        if self.comparisons.is_none() && self.loading_comparisons.is_none() {
            self.loading_comparisons = Some(BackgroundRead::start(suggestions::load));
        }
    }

    pub fn comparisons(&self) -> &[Suggestion] {
        self.comparisons.as_deref().unwrap_or_default()
    }

    pub fn loading(&self) -> bool {
        self.loading_names.is_some()
            || self.loading_commits.is_some()
            || self.loading_comparisons.is_some()
    }

    /// Take what has been read, and look up commits for the hash being typed
    /// unless a lookup covers it. Returns whether candidates changed.
    pub fn poll(&mut self, hash_prefix: Option<&str>) -> bool {
        let mut changed = false;
        if let Some(names) = take_ready(&mut self.loading_names, |loading| loading) {
            self.names = names.unwrap_or_default();
            changed = true;
        }
        if let Some(found) = take_ready(&mut self.loading_comparisons, |loading| loading) {
            self.comparisons = Some(found.unwrap_or_default());
            changed = true;
        }
        if let Some(prefix) = hash_prefix {
            let covers = |lookup: &str| !lookup.is_empty() && prefix.starts_with(lookup);
            let pending = self.loading_commits.as_ref();
            if !covers(&self.commits.prefix) && !pending.is_some_and(|(lookup, _)| covers(lookup)) {
                let lookup = prefix.to_owned();
                self.loading_commits = Some((
                    prefix.to_owned(),
                    BackgroundRead::start(move |cancel| commits(&lookup, cancel)),
                ));
            }
        }
        let prefix = self
            .loading_commits
            .as_ref()
            .map(|(prefix, _)| prefix.clone());
        if let Some(found) = take_ready(&mut self.loading_commits, |(_, loading)| loading) {
            self.commits = Commits {
                prefix: prefix.unwrap_or_default(),
                found: found.unwrap_or_default(),
            };
            changed = true;
        }
        changed
    }

    #[cfg(test)]
    pub fn from_paths(paths: &[&str]) -> Self {
        let mut candidates = Self::default();
        candidates.names.paths = paths.iter().map(|path| (*path).to_owned()).collect();
        candidates.names.paths.sort_unstable();
        candidates
    }

    #[cfg(test)]
    pub fn with_branches(mut self, names: &[&str]) -> Self {
        self.names.revisions = names
            .iter()
            .map(|name| ((*name).to_owned(), "branch"))
            .collect();
        self
    }

    /// Candidates of `kinds`, in their order, continuing `word`, then commits.
    /// Case is ignored only when no name matches it.
    pub fn matches(&self, word: &str, kinds: &[Kind]) -> Vec<Match> {
        let mut matches = [false, true]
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
            .unwrap_or_default();
        if kinds.contains(&Kind::Revision) {
            matches.extend(self.matching_commits(word));
        }
        matches
    }

    /// Paths continuing `word` through its next component, so directories
    /// complete one level at a time.
    fn matching_paths(&self, word: &str, ignore_case: bool) -> Vec<Match> {
        let depth = word.matches('/').count();
        let asks_for_hidden = word.rsplit('/').next().unwrap_or("").starts_with('.');
        let mut matches: Vec<Match> = Vec::new();
        for path in &self.names.paths {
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
                    label: crate::diff::display_path(&path.as_bytes()[name..]),
                    summary: "".into(),
                });
            }
        }
        matches
    }

    /// Revisions continuing `word`, or its last endpoint if it is a range.
    fn matching_revisions(&self, word: &str, ignore_case: bool) -> Vec<Match> {
        let (before, name) = split_endpoint(word);
        self.names
            .revisions
            .iter()
            .filter(|(revision, _)| continues(revision, name, ignore_case))
            .map(|(revision, summary)| Match {
                word: format!("{before}{revision}"),
                label: revision.clone(),
                summary: (*summary).into(),
            })
            .collect()
    }

    fn matching_commits(&self, word: &str) -> Vec<Match> {
        let Some(prefix) = hash_prefix(word) else {
            return Vec::new();
        };
        let (before, _) = split_endpoint(word);
        self.commits
            .found
            .iter()
            .filter(|commit| commit.hash.starts_with(&prefix))
            .map(|commit| {
                // Never shorten what was typed.
                let hash = &commit.hash[..commit.abbreviation.max(prefix.len())];
                Match {
                    word: format!("{before}{hash}"),
                    label: hash.to_owned(),
                    summary: commit.subject.clone().into(),
                }
            })
            .collect()
    }
}

impl Names {
    /// Outside a repository there is nothing to offer, which isn't an error.
    fn load(cancel: &Cancel) -> Self {
        Self {
            paths: tracked_paths(cancel),
            revisions: revisions(cancel),
        }
    }
}

/// The read's result once it is ready, or None if it failed, clearing `slot`.
fn take_ready<S, T: Send + 'static>(
    slot: &mut Option<S>,
    read: impl Fn(&S) -> &BackgroundRead<T>,
) -> Option<Option<T>> {
    let result = match read(slot.as_ref()?).try_recv() {
        Ok(result) => Some(result),
        Err(TryRecvError::Empty) => return None,
        Err(TryRecvError::Disconnected) => None,
    };
    *slot = None;
    Some(result)
}

/// Split a range before its last endpoint, or an exclusion after its `^`.
fn split_endpoint(word: &str) -> (&str, &str) {
    let start = match word.rfind("..") {
        Some(dots) => dots + 2,
        None => usize::from(word.starts_with('^')),
    };
    word.split_at(start)
}

/// The start of a commit hash that `word` ends with, if it is long enough
/// for Git to look up.
pub fn hash_prefix(word: &str) -> Option<String> {
    let (_, name) = split_endpoint(word);
    (name.len() >= 4 && name.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| name.to_ascii_lowercase())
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

fn commits(prefix: &str, cancel: &Cancel) -> Vec<Commit> {
    let mut command = git::read_command();
    command.args(["rev-parse", &format!("--disambiguate={prefix}")]);
    let objects = read_names(command, b'\n', cancel);
    // Files, trees, and tags can share the prefix.
    let kinds = git::batch_check(&objects, "%(objecttype)", None);
    let hashes: Vec<_> = objects
        .into_iter()
        .zip(kinds)
        .filter(|(_, kind)| kind.as_deref() == Some("commit"))
        .map(|(hash, _)| hash)
        .collect();
    // Without commits, Git would show HEAD.
    if hashes.is_empty() || cancel.is_cancelled() {
        return Vec::new();
    }
    let mut command = git::read_command();
    command
        .args([
            "log",
            "--no-walk",
            "--no-show-signature",
            "--no-color",
            "-z",
        ])
        .arg("--format=%H %h %s")
        .args(hashes)
        .arg("--");
    let Ok(output) = git::output_cancellable(&mut command, cancel) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter_map(|line| {
            let mut fields = line.splitn(3, ' ');
            let (hash, abbreviated) = (fields.next()?, fields.next()?);
            Some(Commit {
                hash: hash.to_owned(),
                abbreviation: abbreviated.len().min(hash.len()),
                subject: fields.next()?.replace(char::is_control, " "),
            })
        })
        .collect()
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
        .filter(|name| {
            // NUL-delimited paths may contain tabs and newlines in a filename.
            !name.is_empty()
                && !name.contains(|c: char| {
                    c.is_control() && !(separator == 0 && matches!(c, '\t' | '\n'))
                })
        })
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

    #[test]
    fn hashes_complete_to_commits_with_their_subjects() {
        use crate::git::tests::{git_command, succeed, trimmed, CurrentDirGuard, TestDirectory};
        let git = |args: &[&str]| trimmed(succeed(&mut git_command(args)));
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "feat: a subject"]);
        let hash = git(&["rev-parse", "HEAD"]);
        let tree = git(&["rev-parse", "HEAD^{tree}"]);
        let mut candidates = Candidates::default();
        let mut complete = |word: &str| {
            candidates.poll(hash_prefix(word).as_deref());
            while candidates.loading() {
                std::thread::sleep(std::time::Duration::from_millis(5));
                candidates.poll(None);
            }
            candidates
                .matches(word, &[Kind::Path, Kind::Revision])
                .into_iter()
                .map(|found| (found.word, found.summary.into_owned()))
                .collect::<Vec<_>>()
        };
        let found = |word: String| vec![(word, "feat: a subject".to_owned())];
        assert_eq!(complete(&hash[..3]), []);
        assert_eq!(complete(&hash[..4]), found(hash[..7].to_owned()));
        assert_eq!(complete(&hash[..12]), found(hash[..12].to_owned()));
        assert_eq!(
            complete(&format!("main..{}", hash[..5].to_uppercase())),
            found(format!("main..{}", &hash[..7]))
        );
        assert_eq!(complete(&tree[..12]), []);
    }

    #[test]
    fn reopening_the_prompt_finds_commits_fetched_since() {
        use crate::git::tests::{git_command, succeed, trimmed, CurrentDirGuard, TestDirectory};
        let git = |args: &[&str]| trimmed(succeed(&mut git_command(args)));
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["init", "-q", "other"]);
        git(&["-C", "other", "commit", "-q", "--allow-empty", "-m", "new"]);
        let hash = git(&["-C", "other", "rev-parse", "HEAD"]);
        let mut candidates = Candidates::default();
        let mut reopen = || {
            candidates.reload();
            candidates.poll(hash_prefix(&hash[..8]).as_deref());
            while candidates.loading() {
                std::thread::sleep(std::time::Duration::from_millis(5));
                candidates.poll(None);
            }
            candidates.matches(&hash[..8], &[Kind::Revision]).len()
        };
        assert_eq!(reopen(), 0);
        git(&["fetch", "-q", "./other", "HEAD"]);
        assert_eq!(reopen(), 1);
    }
}
