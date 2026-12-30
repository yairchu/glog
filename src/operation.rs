//! Operations in progress in a worktree, such as a rebase or merge, read from
//! the state files `git status` reads to describe them.

use ratatui::text::Span;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

/// What `git status` reports beyond the changed files.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct State {
    /// The abbreviated commit of a detached HEAD.
    pub detached_at: Option<String>,
    /// Descriptions such as `Rebasing feature onto 1a2b3c4, 3/7`, the main
    /// operation first and a bisection last.
    pub operations: Vec<Text>,
    /// The commits being applied, such as the one a rebase stopped at.
    pub commits: Vec<Commit>,
    /// The commands of a rebase in progress, when it keeps them.
    pub steps: Option<Steps>,
}

/// The changed files that tell what an operation in progress waits for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    pub conflicts: bool,
    /// Whether tracked files have unstaged changes.
    pub unstaged: bool,
}

/// What `git status` reports of how the worktree was checked out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Checkout {
    pub origin: Option<Origin>,
    pub sparse: Option<Sparse>,
}

/// What a detached HEAD was checked out from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    /// A tag or branch, or otherwise an abbreviated commit.
    pub name: String,
    pub named: bool,
    /// Whether HEAD moved since.
    pub moved: bool,
}

/// A sparse checkout, with the percentage of tracked files present unless
/// a sparse index leaves the others uncounted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sparse {
    pub percentage: Option<usize>,
}

/// A rebase's progress through its commands, as `git status` summarizes it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Steps {
    pub done: usize,
    pub remaining: usize,
    /// The last commands done, then the next ones to do.
    pub nearest: Vec<Step>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Step {
    /// Its place among all the commands, which it keeps once done.
    pub position: usize,
    /// The commit it applies, if any.
    pub hash: Option<String>,
    /// Such as `Next: pick 1a2b3c4 # Fix the layout`.
    pub label: Text,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Commit {
    pub hash: String,
    /// Such as `Stopped at 1a2b3c4 Fix the layout`.
    pub label: Text,
}

/// Text whose commit hashes are highlighted as in Log.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Text {
    parts: Vec<(String, bool)>,
    pub action: Option<Action>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    Bisect,
}

impl Text {
    pub(crate) fn push(&mut self, text: &str) {
        self.parts.push((text.to_owned(), false));
    }
    fn push_hash(&mut self, hash: &str) {
        self.parts.push((hash.to_owned(), true));
    }
    fn hashes(&self) -> impl Iterator<Item = &str> {
        self.parts
            .iter()
            .filter(|(_, hash)| *hash)
            .map(|(text, _)| text.as_str())
    }
    fn abbreviate(&mut self, short: impl Fn(&str) -> String) {
        for (text, hash) in &mut self.parts {
            if *hash {
                *text = short(text);
            }
        }
    }
    pub fn spans(&self) -> Vec<Span<'static>> {
        self.parts
            .iter()
            .map(|(text, hash)| match hash {
                true => crate::log_format::field_span(crate::log_format::Field::Hash, text.clone()),
                false => Span::raw(text.clone()),
            })
            .collect()
    }
}

impl std::fmt::Display for Text {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.parts
            .iter()
            .try_for_each(|(text, _)| f.write_str(text))
    }
}

/// The operations in progress, before describing them takes Git processes.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
struct Operations(Vec<Operation>);

#[derive(Clone, PartialEq, Eq, Hash)]
enum Operation {
    Rebase {
        branch: Option<String>,
        onto: Option<String>,
        step: Option<String>,
        stopped: Option<String>,
        commands: Option<Commands>,
        stop: Box<Stop>,
    },
    Am {
        step: Option<String>,
        empty: bool,
    },
    Merge {
        heads: Vec<String>,
    },
    CherryPick {
        commit: Option<String>,
    },
    Revert {
        commit: Option<String>,
    },
    Bisect {
        start: String,
    },
}

/// What tells why a rebase stopped, together with the changed files.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Stop {
    /// Whether it stopped in the middle of applying a commit.
    applying: bool,
    /// The commit left to amend.
    amend: Option<String>,
    /// The rebased branch's commit, before the rebase.
    original: Option<String>,
    /// ORIG_HEAD, which resetting HEAD to split a commit sets.
    previous: Option<String>,
}

impl Stop {
    /// What the rebase waits for, as `git status` tells it, except for
    /// conflicts to resolve, which are listed.
    fn describe(&self, changes: Changes, detached: Option<&str>) -> Option<&'static str> {
        if changes.conflicts {
            return None;
        }
        if self.applying {
            return Some(CONFLICTS_FIXED);
        }
        let split = match (&self.amend, &self.original, detached, &self.previous) {
            _ if !changes.unstaged => false,
            (Some(amend), Some(original), Some(head), Some(_)) if amend == original => {
                head != amend
            }
            (Some(_), Some(original), Some(_), Some(previous)) => previous != original,
            _ => false,
        };
        Some(match split {
            true => "splitting a commit",
            false => "editing a commit",
        })
    }
}

const CONFLICTS_FIXED: &str = "all conflicts fixed";

/// The commands of a rebase nearest to where it is.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Commands {
    done: usize,
    remaining: usize,
    last: Vec<String>,
    next: Vec<String>,
}

impl Commands {
    /// How many commands to keep on each side, as many as `git status` shows.
    const NEAREST: usize = 2;

    /// Read the commands from an interactive rebase's `state` directory.
    fn read(root: &Path, state: &Path) -> Option<Self> {
        // These are aliases. Git applies the last one in config order.
        let config = output(
            root,
            &[
                "config",
                "--null",
                "--get-regexp",
                r"^core\.comment(char|string)$",
            ],
        );
        let comment = config
            .as_deref()
            .and_then(|config| config.split_terminator('\0').next_back())
            .and_then(|entry| entry.split_once('\n'))
            .map(|(_, value)| value)
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("auto"))
            .unwrap_or("#");
        // Subjects can be in any encoding. Before a rebase starts, or once
        // only its last command is left, a file can be missing.
        let lines = |name| -> Vec<String> {
            let bytes = fs::read(state.join(name)).unwrap_or_default();
            String::from_utf8_lossy(&bytes)
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with(comment))
                .map(str::to_owned)
                .collect()
        };
        let (mut last, mut next) = (lines("done"), lines("git-rebase-todo"));
        let (done, remaining) = (last.len(), next.len());
        last.drain(..done.saturating_sub(Self::NEAREST));
        next.truncate(Self::NEAREST);
        (done + remaining > 0).then_some(Self {
            done,
            remaining,
            last,
            next,
        })
    }

    /// The commands with whole hashes.
    fn describe(&self) -> Steps {
        let last = self.last.iter().map(|line| ("Done: ", line));
        let next = self.next.iter().map(|line| ("Next: ", line));
        let first = self.done - self.last.len();
        Steps {
            done: self.done,
            remaining: self.remaining,
            nearest: last
                .chain(next)
                .enumerate()
                .map(|(index, (prefix, line))| {
                    let mut label = Text::default();
                    label.push(prefix);
                    let hash = command_commit(line);
                    match hash {
                        Some(hash) => {
                            let (before, after) = line.split_once(hash).unwrap_or((line, ""));
                            label.push(before);
                            label.push_hash(hash);
                            label.push(after);
                        }
                        None => label.push(line),
                    }
                    Step {
                        position: first + index,
                        hash: hash.map(str::to_owned),
                        label,
                    }
                })
                .collect(),
        }
    }
}

/// The commit a rebase command such as `pick`, `fixup -C`, or `merge -C`
/// names. Git keeps their hashes whole in the rebase's state.
fn command_commit(line: &str) -> Option<&str> {
    let mut words = line.split_whitespace();
    let operand = match words.next()? {
        "pick" | "p" | "reword" | "r" | "edit" | "e" | "squash" | "s" | "drop" | "d" => {
            words.next()
        }
        "fixup" | "f" => match words.next()? {
            "-C" | "-c" => words.next(),
            hash => Some(hash),
        },
        "merge" | "m" => match words.next()? {
            "-C" | "-c" => words.next(),
            _ => None,
        },
        _ => None,
    };
    operand.filter(|word| is_hash(word))
}

/// Reads the operations in progress in one worktree. Status and watched
/// Logs read them every second, so this keeps what takes Git processes to
/// read or describe until the operations change.
pub struct Reader {
    root: PathBuf,
    /// Boxed, as views hold readers they may never use.
    cache: Box<Mutex<Cache>>,
}

#[derive(Default)]
struct Cache {
    /// The Git directory holding the operations, once found.
    git_dir: Option<PathBuf>,
    /// A reftable's pseudo-refs, with the table list they were read from.
    pseudo_refs: Option<(Vec<u8>, PseudoRefs)>,
    /// The last operations described, with the detached HEAD they were
    /// and changes they were described for.
    described: Option<(Operations, Option<String>, Changes, State)>,
    /// HEAD's last checkout, with the reflog it was read from.
    checked_out: Option<([Stamp; 2], Option<CheckedOut>)>,
    /// The sparse checkout when enabled, with the index it was counted in.
    sparse: Option<(Stamp, Option<Sparse>)>,
}

/// Changes whenever the file does.
type Stamp = Option<(u64, std::time::SystemTime)>;

fn stamp(path: &Path) -> Stamp {
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()?))
}

type PseudoRefs = [Option<String>; 4];

/// A clone starts with empty caches.
impl Clone for Reader {
    fn clone(&self) -> Self {
        Self::new(self.root.clone())
    }
}

impl Reader {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            cache: Box::default(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The state of the worktree, whose HEAD is the commit `detached` when
    /// detached.
    pub fn state(&self, detached: Option<&str>, changes: Changes) -> State {
        let mut cache = self.lock();
        let operations = self.operations(&mut cache);
        if let Some((described, at, with, state)) = &cache.described {
            if *described == operations && at.as_deref() == detached && *with == changes {
                return state.clone();
            }
        }
        let state = describe_state(&self.root, &operations, detached, changes);
        cache.described = Some((
            operations,
            detached.map(str::to_owned),
            changes,
            state.clone(),
        ));
        state
    }

    /// How the worktree was checked out, with its HEAD at the commit
    /// `detached` when detached.
    pub fn checkout(&self, detached: Option<&str>) -> Checkout {
        let mut cache = self.lock();
        let Some(directory) = self.git_dir(&mut cache) else {
            return Checkout::default();
        };
        let origin = detached
            // A rebase detaches HEAD by itself.
            .filter(|_| !matches!(replay(&directory), Some(Replay::Rebase { .. })))
            .and_then(|head| {
                let log =
                    ["logs/HEAD", "reftable/tables.list"].map(|name| stamp(&directory.join(name)));
                let checked_out = match &cache.checked_out {
                    Some((read, checked_out)) if *read == log => checked_out.clone(),
                    _ => {
                        let checked_out = read_checked_out(&self.root);
                        cache.checked_out = Some((log, checked_out.clone()));
                        checked_out
                    }
                };
                Some(checked_out?.origin(&self.root, head))
            });
        let index = stamp(&directory.join("index"));
        let sparse = match &cache.sparse {
            _ if !directory.join("info/sparse-checkout").exists() => None,
            // Not cached, as the setting can change without the index.
            _ if !config_enabled(&self.root, "core.sparseCheckout") => None,
            Some((read, sparse)) if *read == index => *sparse,
            _ => {
                let sparse = count_sparse(&self.root);
                cache.sparse = Some((index, sparse));
                sparse
            }
        };
        let sparse = sparse.map(|mut sparse| {
            if sparse.percentage.is_some()
                && config_enabled(&self.root, "core.sparseCheckoutCone")
                && config_enabled(&self.root, "index.sparse")
            {
                // Git can use a sparse index without any directory entries to collapse.
                sparse.percentage = None;
            }
            sparse
        });
        Checkout { origin, sparse }
    }

    /// Hash what `state` would describe, without the Git processes
    /// describing takes.
    pub fn fingerprint(&self, state: &mut impl std::hash::Hasher) {
        let mut cache = self.lock();
        std::hash::Hash::hash(&self.operations(&mut cache), state);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Operations only add detail to the changed files, so without a Git
    /// directory, none show rather than failing the view.
    fn operations(&self, cache: &mut Cache) -> Operations {
        let Some(directory) = self.git_dir(cache) else {
            return Operations::default();
        };
        let pseudo_refs = self.pseudo_refs(&directory, &mut cache.pseudo_refs);
        Operations(operations(&self.root, &directory, pseudo_refs))
    }

    fn git_dir(&self, cache: &mut Cache) -> Option<PathBuf> {
        if cache.git_dir.is_none() {
            cache.git_dir = git_dir(&self.root).ok();
        }
        cache.git_dir.clone()
    }

    /// The commits of the per-worktree refs CHERRY_PICK_HEAD, REVERT_HEAD,
    /// REBASE_HEAD and ORIG_HEAD. Unlike MERGE_HEAD, they are stored in the ref
    /// backend, which is files in `directory` unless it keeps a reftable.
    /// Reading a reftable takes Git, so its result is kept until its table
    /// list changes. Failing to read it loses only these refs, not the
    /// operations read from other files.
    fn pseudo_refs(
        &self,
        directory: &Path,
        cached: &mut Option<(Vec<u8>, PseudoRefs)>,
    ) -> PseudoRefs {
        let Ok(tables) = fs::read(directory.join("reftable/tables.list")) else {
            *cached = None;
            return PSEUDO_REFS
                .map(|name| read(&directory.join(name)).filter(|text| is_hash(text)));
        };
        match cached {
            Some((read, refs)) if *read == tables => refs.clone(),
            _ => {
                let refs = resolve(&self.root);
                // Keep only successful reads, retrying failures.
                *cached = refs.clone().ok().map(|refs| (tables, refs));
                refs.unwrap_or_default()
            }
        }
    }
}

const PSEUDO_REFS: [&str; 4] = [
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "REBASE_HEAD",
    "ORIG_HEAD",
];

/// Git's output for `args` in the worktree at `root`, when it succeeds.
fn output(root: &Path, args: &[&str]) -> Option<String> {
    let output = crate::git::read_command_in(root).args(args).output().ok()?;
    (output.status.success()).then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// A checkout as the reflog recorded it.
#[derive(Clone)]
struct CheckedOut {
    hash: String,
    short: String,
    /// The revision given to Git.
    target: String,
}

/// HEAD's last checkout, which `git status` tells a detached HEAD's origin by.
fn read_checked_out(root: &Path) -> Option<CheckedOut> {
    let entry = output(
        root,
        &[
            "log",
            "--walk-reflogs",
            "--max-count=1",
            "--no-show-signature",
            "--no-color",
            // Rather than what grep.patternType configures.
            "--basic-regexp",
            "--grep-reflog=^checkout: moving from ",
            "--format=%H %h %gs",
            "HEAD",
            "--",
        ],
    )?;
    let mut fields = entry.trim_end().splitn(3, ' ');
    let (hash, short, message) = (fields.next()?, fields.next()?, fields.next()?);
    let (_, target) = message.split_once(" to ")?;
    Some(CheckedOut {
        hash: hash.to_owned(),
        short: short.to_owned(),
        target: target.to_owned(),
    })
}

impl CheckedOut {
    /// What the detached `head` was checked out from. Refs can move without
    /// changing HEAD or its reflog, so this looks the name up each time.
    fn origin(self, root: &Path, head: &str) -> Origin {
        // HEAD is relative to when it was checked out.
        let name = Some(self.target.as_str())
            .filter(|target| *target != "HEAD" && !target.starts_with('-'))
            .and_then(|target| output(root, &["rev-parse", "--symbolic-full-name", target]))
            .and_then(|name| {
                let name = name.trim_end();
                let commit = format!("{name}^{{commit}}");
                // The name may since have moved to another commit.
                let at = output(root, &["rev-parse", "--verify", "--quiet", &commit])?;
                let short = ["refs/tags/", "refs/remotes/", "refs/heads/"]
                    .iter()
                    .find_map(|prefix| name.strip_prefix(prefix))?;
                (at.trim_end() == self.hash).then(|| short.to_owned())
            });
        Origin {
            named: name.is_some(),
            name: name.unwrap_or(self.short),
            moved: self.hash != head,
        }
    }
}

fn config_enabled(root: &Path, key: &str) -> bool {
    output(root, &["config", "--type=bool", key])
        .is_some_and(|enabled| enabled.trim_end() == "true")
}

/// How much of a sparse checkout is present, counted as `git status` does.
fn count_sparse(root: &Path) -> Option<Sparse> {
    let files = output(root, &["ls-files", "--sparse", "-t", "-z"])
        // Git before 2.36 has no sparse index to list.
        .or_else(|| output(root, &["ls-files", "-t", "-z"]))?;
    let (mut total, mut skipped, mut sparse_index) = (0, 0, false);
    for file in files.split_terminator('\0') {
        total += 1;
        skipped += usize::from(file.starts_with("S "));
        sparse_index |= file.ends_with('/');
    }
    (total > 0).then(|| Sparse {
        percentage: (!sparse_index).then(|| 100 - 100 * skipped / total),
    })
}

/// `operations` in the worktree at `root`, whose HEAD is the commit
/// `detached` when detached, as Status shows them.
fn describe_state(
    root: &Path,
    operations: &Operations,
    detached: Option<&str>,
    changes: Changes,
) -> State {
    let Operations(operations) = operations;
    let commits: Vec<_> = operations.iter().flat_map(commits).collect();
    let mut steps = operations.iter().find_map(|operation| match operation {
        Operation::Rebase { commands, .. } => commands.as_ref().map(Commands::describe),
        _ => None,
    });
    // Describe with whole hashes, then abbreviate the ones the text shows.
    let mut descriptions: Vec<_> = operations.iter().map(describe).collect();
    // A merge that a rebase recreates tells what both wait for.
    let merging = (operations.iter()).any(|operation| matches!(operation, Operation::Merge { .. }));
    for (operation, text) in operations.iter().zip(&mut descriptions) {
        let waiting = match operation {
            Operation::Rebase { stop, .. } if !merging => stop.describe(changes, detached),
            Operation::Merge { .. }
            | Operation::CherryPick { commit: Some(_) }
            | Operation::Revert { commit: Some(_) } => {
                (!changes.conflicts).then_some(CONFLICTS_FIXED)
            }
            Operation::Am { empty: true, .. } => Some("empty patch"),
            _ => None,
        };
        if let Some(waiting) = waiting {
            text.push(&format!(", {waiting}"));
        }
    }
    let hashes: Vec<_> = detached
        .into_iter()
        .chain(descriptions.iter().flat_map(Text::hashes))
        .chain(commits.iter().map(|(_, hash)| hash.as_str()))
        .chain(
            steps
                .iter()
                .flat_map(|steps| &steps.nearest)
                .filter_map(|step| step.hash.as_deref()),
        )
        .collect();
    let abbreviated = abbreviate(root, &hashes);
    let short = |hash: &str| {
        abbreviated
            .get(hash)
            .map_or_else(|| hash.to_owned(), |(short, _)| short.clone())
    };
    for description in &mut descriptions {
        description.abbreviate(short);
    }
    for step in steps.iter_mut().flat_map(|steps| &mut steps.nearest) {
        step.label.abbreviate(short);
    }
    State {
        detached_at: detached.map(short),
        operations: descriptions,
        commits: commits
            .into_iter()
            .map(|(verb, hash)| {
                let mut label = Text::default();
                label.push(&format!("{verb} "));
                label.push_hash(&short(hash));
                if let Some((_, subject)) = abbreviated.get(hash) {
                    label.push(&format!(" {subject}"));
                }
                Commit {
                    hash: hash.clone(),
                    label,
                }
            })
            .collect(),
        steps,
    }
}

/// The commits `operation` is applying, each with what it is doing with it.
fn commits(operation: &Operation) -> Vec<(&'static str, &String)> {
    match operation {
        Operation::Rebase { stopped, .. } => {
            stopped.iter().map(|hash| ("Stopped at", hash)).collect()
        }
        Operation::Merge { heads } => heads.iter().map(|hash| ("Merging", hash)).collect(),
        Operation::CherryPick { commit } => {
            commit.iter().map(|hash| ("Cherry-picking", hash)).collect()
        }
        Operation::Revert { commit } => commit.iter().map(|hash| ("Reverting", hash)).collect(),
        Operation::Am { .. } | Operation::Bisect { .. } => Vec::new(),
    }
}

/// `operation` as `git status` would summarise it, with whole hashes.
fn describe(operation: &Operation) -> Text {
    let mut text = Text {
        action: matches!(operation, Operation::Bisect { .. }).then_some(Action::Bisect),
        ..Text::default()
    };
    let commit = |text: &mut Text, prefix: &str, hash: &str| {
        text.push(prefix);
        text.push_hash(hash);
    };
    match operation {
        Operation::Rebase {
            branch, onto, step, ..
        } => {
            text.push("Rebasing");
            if let Some(branch) = branch {
                text.push(&format!(" {branch}"));
            }
            if let Some(onto) = onto {
                commit(&mut text, " onto ", onto);
            }
            if let Some(step) = step {
                text.push(&format!(", {step}"));
            }
        }
        Operation::Am { step, .. } => {
            text.push("Applying patches");
            if let Some(step) = step {
                text.push(&format!(", {step}"));
            }
        }
        Operation::Merge { heads } => {
            for (index, head) in heads.iter().enumerate() {
                commit(&mut text, if index == 0 { "Merging " } else { ", " }, head);
            }
        }
        Operation::CherryPick { commit: picked } => {
            text.push("Cherry-picking");
            if let Some(picked) = picked {
                commit(&mut text, " ", picked);
            }
        }
        Operation::Revert { commit: reverted } => {
            text.push("Reverting");
            if let Some(reverted) = reverted {
                commit(&mut text, " ", reverted);
            }
        }
        // Bisecting from a detached HEAD records its commit, otherwise the
        // branch name.
        Operation::Bisect { start } if is_hash(start) => {
            commit(&mut text, "Bisecting from ", start)
        }
        Operation::Bisect { start } => text.push(&format!("Bisecting from {start}")),
    }
    text
}

/// The Git directory of the worktree at `root`, which holds its operation
/// files, including in linked worktrees.
fn git_dir(root: &Path) -> Result<PathBuf, String> {
    absolute_git_dir(crate::git::read_command_in(root))
}

/// The Git directory of the repository glog was started in, honoring
/// `GIT_DIR` as given.
pub fn current_git_dir() -> Result<PathBuf, String> {
    absolute_git_dir(crate::git::read_command())
}

fn absolute_git_dir(mut command: std::process::Command) -> Result<PathBuf, String> {
    let output = command
        .args(["rev-parse", "--absolute-git-dir"])
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(crate::git::stderr_message(
            "git rev-parse failed",
            &output.stderr,
        ));
    }
    // Read one raw path: newlines can be part of its name.
    Ok(crate::git::raw_path(
        output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout),
    ))
}

/// The operations in progress in the Git directory `directory`, whose
/// `PSEUDO_REFS` point to `pseudo_refs`, in the order Status describes them.
fn operations(root: &Path, directory: &Path, pseudo_refs: PseudoRefs) -> Vec<Operation> {
    let [merge_head, todo, bisect_log, bisect_start] =
        ["MERGE_HEAD", "sequencer/todo", "BISECT_LOG", "BISECT_START"]
            .map(|name| directory.join(name));
    let [cherry_pick_head, revert_head, rebase_head, orig_head] = pseudo_refs;
    let mut operations = Vec::new();
    let step = |state: &Path, interactive| {
        let (current, total) = match interactive {
            true => ("msgnum", "end"),
            false => ("next", "last"),
        };
        Some(format!(
            "{}/{}",
            read(&state.join(current))?,
            read(&state.join(total))?
        ))
    };
    let rebase = |state: &Path, interactive| Operation::Rebase {
        branch: read(&state.join("head-name"))
            .and_then(|name| name.strip_prefix("refs/heads/").map(str::to_owned)),
        onto: read(&state.join("onto")),
        step: step(state, interactive),
        stopped: rebase_head.clone(),
        commands: interactive.then(|| Commands::read(root, state)).flatten(),
        stop: Box::new(Stop {
            applying: !interactive || directory.join("MERGE_MSG").exists(),
            amend: read(&state.join("amend")),
            original: read(&state.join("orig-head")),
            previous: orig_head.clone(),
        }),
    };
    let merge = read(&merge_head).map(|heads| Operation::Merge {
        heads: heads.lines().map(str::to_owned).collect(),
    });
    // Git's precedence: a merge hides the other operations, except an
    // interactive rebase, which stops on the merges it recreates.
    match (replay(directory), merge) {
        (
            Some(Replay::Rebase {
                state,
                interactive: true,
            }),
            merge,
        ) => {
            operations.push(rebase(&state, true));
            operations.extend(merge);
        }
        (_, Some(merge)) => operations.push(merge),
        (Some(Replay::Rebase { state, interactive }), None) => {
            operations.push(rebase(&state, interactive));
        }
        (Some(Replay::Am { state }), None) => operations.push(Operation::Am {
            step: step(&state, false),
            empty: fs::metadata(state.join("patch")).is_ok_and(|patch| patch.len() == 0),
        }),
        (None, None) => sequence(&mut operations, cherry_pick_head, revert_head, &todo),
    }
    if bisect_log.exists() {
        if let Some(start) = read(&bisect_start) {
            operations.push(Operation::Bisect { start });
        }
    }
    operations
}

/// A cherry-pick or revert, stopped at a commit or between them.
fn sequence(
    operations: &mut Vec<Operation>,
    cherry_pick_head: Option<String>,
    revert_head: Option<String>,
    todo: &Path,
) {
    if let Some(commit) = cherry_pick_head {
        operations.push(Operation::CherryPick {
            commit: Some(commit),
        });
    } else if let Some(commit) = revert_head {
        operations.push(Operation::Revert {
            commit: Some(commit),
        });
    } else if let Some(todo) = read(todo) {
        // A sequence of picks or reverts between commits, with no commit
        // currently stopped.
        let command = todo
            .lines()
            .find(|line| !line.is_empty() && !line.starts_with('#'))
            .and_then(|line| line.split_whitespace().next());
        match command {
            Some("pick" | "p") => operations.push(Operation::CherryPick { commit: None }),
            Some("revert") => operations.push(Operation::Revert { commit: None }),
            _ => {}
        }
    }
}

/// A rebase or `git am`, which share their state directories.
enum Replay {
    /// `interactive` rebases, including merge-backend ones without `-i`,
    /// keep their state in `rebase-merge`, the others in `rebase-apply`.
    Rebase {
        state: PathBuf,
        interactive: bool,
    },
    Am {
        state: PathBuf,
    },
}

/// The rebase or `git am` in progress in the Git directory `directory`.
fn replay(directory: &Path) -> Option<Replay> {
    let merge = directory.join("rebase-merge");
    if merge.is_dir() {
        return Some(Replay::Rebase {
            state: merge,
            interactive: true,
        });
    }
    let apply = directory.join("rebase-apply");
    if !apply.is_dir() {
        return None;
    }
    // Rebases mark their state with `rebasing`. `git am` marks it with
    // `applying`, but older versions left no marker.
    Some(match apply.join("rebasing").exists() {
        true => Replay::Rebase {
            state: apply,
            interactive: false,
        },
        false => Replay::Am { state: apply },
    })
}

/// Whether the repository glog was started in has a rebase in progress that
/// the reflog already records. Failing to tell only keeps ongoing amendments
/// folded in Reflog, so it does not fail it.
pub fn rebase_logged() -> bool {
    let Ok(directory) = current_git_dir() else {
        return false;
    };
    match replay(&directory) {
        // Git records each todo command in `done` before running it, and
        // logs the rebase's start first. Without it, e.g. while the todo is
        // edited, no reflog entry belongs to the rebase yet.
        Some(Replay::Rebase {
            state,
            interactive: true,
        }) => state.join("done").exists(),
        Some(Replay::Rebase { .. }) => true,
        Some(Replay::Am { .. }) | None => false,
    }
}

/// `PSEUDO_REFS` as a reftable in the worktree at `root` stores them. Name
/// them exactly, as resolving a revision would fall back to branches named
/// like them. Git that can create a reftable lists them.
fn resolve(root: &Path) -> Result<PseudoRefs, String> {
    let output = crate::git::read_command_in(root)
        .args([
            "for-each-ref",
            "--include-root-refs",
            "--format=%(refname) %(objectname)",
        ])
        .args(PSEUDO_REFS)
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(crate::git::stderr_message(
            "git for-each-ref failed",
            &output.stderr,
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let refs: HashMap<_, _> = stdout
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(_, hash)| is_hash(hash))
        .collect();
    Ok(PSEUDO_REFS.map(|name| refs.get(name).map(|hash| (*hash).to_owned())))
}

/// A state file's trimmed contents, or `None` when it is missing or empty.
fn read(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn is_hash(text: &str) -> bool {
    text.len() >= 40 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Each commit hash's abbreviation as Git would show it, with its subject.
/// These only add detail, so hashes Git cannot show, or a failure, stay whole.
fn abbreviate(root: &Path, hashes: &[&str]) -> HashMap<String, (String, String)> {
    if hashes.is_empty() {
        return HashMap::new();
    }
    let Ok(output) = crate::git::read_command_in(root)
        .args(["log", "--no-walk=unsorted", "--no-show-signature"])
        // Skip missing objects, as in a shallow clone, and non-commits,
        // without fetching what a partial clone omits for this detail.
        .arg("--ignore-missing")
        .env("GIT_NO_LAZY_FETCH", "1")
        .arg("--format=%H %h %s")
        .args(hashes)
        .arg("--")
        .output()
    else {
        return HashMap::new();
    };
    if !output.status.success() {
        return HashMap::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let (hash, rest) = line.split_once(' ')?;
            let (short, subject) = rest.split_once(' ').unwrap_or((rest, ""));
            Some((hash.to_owned(), (short.to_owned(), subject.to_owned())))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::{fail, git, git_command, CurrentDirGuard, TestDirectory};

    /// The changes of an operation stopped on a conflict.
    const STOPPED: Changes = Changes {
        conflicts: true,
        unstaged: true,
    };

    /// Run Git expecting it to stop, as on a conflict.
    fn stop(args: &[&str]) {
        fail(&mut git_command(args));
    }

    #[test]
    fn reflog_detects_a_rebase_in_a_repository_selected_by_git_dir() {
        // GIT_DIR would redirect Git in concurrently running tests, so set it
        // only for a child process running just this test.
        const CHILD: &str = "GLOG_TEST_REBASE_GIT_DIR_CHILD";
        if std::env::var_os(CHILD).is_some() {
            assert!(rebase_logged());
            return;
        }
        let directory = TestDirectory::new();
        let git_dir = directory.path().join("repo.git");
        let elsewhere = directory.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        crate::git::tests::succeed(
            git_command(&["init", "-q", "--bare"])
                .arg(&git_dir)
                .current_dir(directory.path()),
        );
        fs::create_dir(git_dir.join("rebase-apply")).unwrap();
        fs::write(git_dir.join("rebase-apply/rebasing"), "").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "operation::tests::reflog_detects_a_rebase_in_a_repository_selected_by_git_dir",
            ])
            .current_dir(&elsewhere)
            .env(CHILD, "1")
            .env("GIT_DIR", &git_dir)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains("1 passed"), "{stdout}");
    }

    #[test]
    fn rebase_steps_link_only_commit_operands() {
        let hash = "0123456789abcdef0123456789abcdef01234567";
        for (command, expected) in [
            ("label", None),
            ("reset", None),
            ("merge", None),
            ("exec", None),
            ("pick", Some(hash)),
            ("d", Some(hash)),
            ("fixup", Some(hash)),
            ("f -c", Some(hash)),
            ("merge -C", Some(hash)),
            ("m -c", Some(hash)),
        ] {
            let line = format!("{command} {hash}");
            assert_eq!(command_commit(&line), expected, "{line}");
        }
    }

    #[test]
    fn rebase_steps_skip_comments_with_a_configured_prefix() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "core.commentString", "NOTE"]);
        let rebase = Path::new(".git/rebase-merge");
        fs::create_dir(rebase).unwrap();
        fs::write(
            rebase.join("git-rebase-todo"),
            "NOTE later\nexec echo next\nbreak\n",
        )
        .unwrap();
        let reader = Reader::new(directory.path().to_owned());
        let steps = reader.state(None, Changes::default()).steps.unwrap();
        assert_eq!(steps.remaining, 2);
        assert_eq!(steps.nearest[0].label.to_string(), "Next: exec echo next");
        assert_eq!(steps.nearest[1].label.to_string(), "Next: break");
    }

    #[test]
    fn sparse_index_without_sparse_directories_omits_the_percentage() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file.txt", "text\n").unwrap();
        git(&["add", "file.txt"]);
        git(&["commit", "-qm", "first"]);
        git(&["sparse-checkout", "set", "--sparse-index"]);
        let reader = Reader::new(directory.path().to_owned());
        assert_eq!(
            reader.checkout(None).sparse,
            Some(Sparse { percentage: None })
        );
        git(&["config", "--worktree", "index.sparse", "false"]);
        assert_eq!(
            reader.checkout(None).sparse,
            Some(Sparse {
                percentage: Some(100)
            })
        );
    }

    #[test]
    fn sparse_checkout_counts_restored_files_without_an_index_write() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        for folder in ["included", "excluded"] {
            fs::create_dir(folder).unwrap();
            fs::write(format!("{folder}/file.txt"), "text\n").unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-qm", "first"]);
        git(&["sparse-checkout", "set", "--no-sparse-index", "included"]);
        let reader = Reader::new(directory.path().to_owned());
        assert_eq!(reader.checkout(None).sparse.unwrap().percentage, Some(50));

        let index = git_dir(directory.path()).unwrap().join("index");
        let before = stamp(&index);
        fs::create_dir_all("excluded").unwrap();
        fs::write("excluded/file.txt", "text\n").unwrap();
        assert_eq!(stamp(&index), before);
        assert_eq!(reader.checkout(None).sparse.unwrap().percentage, Some(100));
    }

    #[test]
    fn sparse_checkout_follows_its_setting_when_the_index_is_unchanged() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file.txt", "text\n").unwrap();
        git(&["add", "file.txt"]);
        git(&["commit", "-qm", "first"]);
        git(&["config", "core.sparseCheckout", "true"]);
        fs::create_dir_all(".git/info").unwrap();
        fs::write(".git/info/sparse-checkout", "/*\n").unwrap();
        let reader = Reader::new(directory.path().to_owned());
        assert!(reader.checkout(None).sparse.is_some());
        git(&["config", "core.sparseCheckout", "false"]);
        assert!(reader.checkout(None).sparse.is_none());
    }

    #[test]
    fn origin_follows_its_ref_and_ignores_the_configured_pattern_type() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        git(&["config", "grep.patternType", "fixed"]);
        git(&["commit", "-q", "--allow-empty", "-m", "first"]);
        git(&["branch", "topic"]);
        git(&["commit", "-q", "--allow-empty", "-m", "second"]);
        git(&["checkout", "-q", "--detach", "topic"]);
        let head = git(&["rev-parse", "HEAD"]);
        let reader = Reader::new(directory.path().to_owned());
        let origin = || reader.checkout(Some(&head)).origin.unwrap();
        assert_eq!(origin().name, "topic");
        git(&["branch", "-qf", "topic", "main"]);
        assert!(!origin().named);
    }

    // Windows file names cannot contain newlines.
    #[cfg(not(windows))]
    #[test]
    fn detects_operations_in_a_git_directory_containing_a_newline() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        let metadata = directory.path().join("meta\nrepo");
        git(&[
            "init",
            "-qb",
            "main",
            "--separate-git-dir",
            metadata.to_str().unwrap(),
            ".",
        ]);
        fs::write("file", "base\n").unwrap();
        git(&["add", "file"]);
        git(&["commit", "-qm", "base"]);
        git(&["checkout", "-qb", "feature"]);
        fs::write("file", "feature\n").unwrap();
        git(&["commit", "-qam", "feature"]);
        let merging = git(&["rev-parse", "HEAD"]);
        let short = git(&["rev-parse", "--short", "HEAD"]);
        git(&["checkout", "-q", "main"]);
        fs::write("file", "main\n").unwrap();
        git(&["commit", "-qam", "main"]);
        stop(&["merge", "feature"]);

        let state = Reader::new(directory.path().to_owned()).state(None, STOPPED);
        assert_eq!(
            state
                .operations
                .iter()
                .map(Text::to_string)
                .collect::<Vec<_>>(),
            [format!("Merging {short}")]
        );
        assert_eq!(state.commits.len(), 1);
        assert_eq!(state.commits[0].hash, merging);
    }

    #[test]
    fn abbreviates_the_commits_git_can_show_beside_missing_ones() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["commit", "--allow-empty", "-qm", "base"]);
        let head = git(&["rev-parse", "HEAD"]);
        let missing = "1".repeat(40);
        let abbreviated = abbreviate(Path::new("."), &[&missing, &head]);
        assert_eq!(
            abbreviated.get(&head),
            Some(&(git(&["rev-parse", "--short", "HEAD"]), "base".to_owned()))
        );
        assert!(!abbreviated.contains_key(&missing));
    }

    #[test]
    fn fingerprints_change_with_operations_alone() {
        use std::hash::Hasher;
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["commit", "--allow-empty", "-qm", "base"]);
        let reader = Reader::new(".".into());
        let hash = || {
            let mut state = std::collections::hash_map::DefaultHasher::new();
            reader.fingerprint(&mut state);
            state.finish()
        };
        let before = hash();
        git(&["bisect", "start"]);
        assert_ne!(hash(), before);
        git(&["bisect", "reset"]);
        assert_eq!(hash(), before);
    }

    #[test]
    fn describes_operations_from_real_git_state() {
        describe_operations(&[]);
        // Reftable keeps pseudo-refs such as CHERRY_PICK_HEAD out of files.
        // Git before 2.45 cannot create such repositories.
        let supported = git_command(&["init", "-q", "--ref-format=reftable"])
            .arg(TestDirectory::new().path())
            .output()
            .unwrap()
            .status
            .success();
        if supported {
            describe_operations(&["--ref-format=reftable"]);
        }
    }

    #[test]
    fn failing_to_read_reftable_pseudo_refs_keeps_other_operations() {
        let directory = TestDirectory::new();
        let repo = directory.path().join("repo");
        // Git fails here, unable to find the repository.
        let elsewhere = directory.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        let created = git_command(&["init", "-q", "-b", "main", "--ref-format=reftable"])
            .arg(&repo)
            .output()
            .unwrap();
        // Git before 2.45 cannot create reftable repositories.
        if !created.status.success() {
            return;
        }
        let _cwd = CurrentDirGuard::enter(&repo);
        git(&["commit", "--allow-empty", "-qm", "base"]);
        git(&["bisect", "start"]);
        let reader = Reader::new(elsewhere);
        let mut cache = reader.lock();
        cache.git_dir = Some(git_dir(&repo).unwrap());
        let Operations(operations) = reader.operations(&mut cache);
        assert_eq!(
            operations
                .iter()
                .map(|operation| describe(operation).to_string())
                .collect::<Vec<_>>(),
            ["Bisecting from main"]
        );
    }

    fn describe_operations(init: &[&str]) {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        // One reader throughout, as Status reads every second.
        let reader = Reader::new(".".into());
        let operations = || {
            let operations = reader.state(None, STOPPED).operations;
            operations.iter().map(Text::to_string).collect::<Vec<_>>()
        };
        git(&[&["init", "-q", "-b", "main"], init].concat());
        fs::write("file", "base\n").unwrap();
        git(&["add", "file"]);
        git(&["commit", "-qm", "base"]);
        git(&["checkout", "-qb", "feature"]);
        fs::write("file", "feature\n").unwrap();
        git(&["commit", "-qam", "feature"]);
        git(&["checkout", "-q", "main"]);
        fs::write("file", "main\n").unwrap();
        git(&["commit", "-qam", "main"]);
        let short = |revision: &str| git(&["rev-parse", "--short", revision]);
        assert_eq!(operations(), Vec::<String>::new());

        git(&["checkout", "-q", "feature"]);
        // This case asserts the progress of a linear rebase, independently
        // of the user's rebase.rebaseMerges setting. Merge rebases follow below.
        stop(&["rebase", "--no-rebase-merges", "main"]);
        let head = git(&["rev-parse", "HEAD"]);
        let state = reader.state(Some(&head), STOPPED);
        assert_eq!(state.detached_at, Some(short("HEAD")));
        assert_eq!(
            operations(),
            [format!("Rebasing feature onto {}, 1/1", short("main"))]
        );
        let [stopped] = &state.commits[..] else {
            panic!("{state:?}");
        };
        assert_eq!(stopped.hash, git(&["rev-parse", "feature"]));
        assert_eq!(
            stopped.label.to_string(),
            format!("Stopped at {} feature", short("feature"))
        );
        git(&["rebase", "--abort"]);

        git(&["checkout", "-q", "main"]);
        stop(&["merge", "feature"]);
        assert_eq!(operations(), [format!("Merging {}", short("feature"))]);
        git(&["merge", "--abort"]);

        stop(&["cherry-pick", "feature"]);
        assert_eq!(
            operations(),
            [format!("Cherry-picking {}", short("feature"))]
        );
        git(&["cherry-pick", "--abort"]);

        let patch = git(&["format-patch", "-1", "feature", "--stdout"]);
        fs::write("patch", patch + "\n").unwrap();
        stop(&["am", "patch"]);
        assert_eq!(operations(), ["Applying patches, 1/1"]);
        git(&["am", "--abort"]);

        // A rebase that recreates a merge stops on its conflict.
        git(&["checkout", "-qb", "side", "main"]);
        fs::write("other", "side\n").unwrap();
        git(&["add", "other"]);
        git(&["commit", "-qm", "side"]);
        git(&["checkout", "-qb", "topic", "main"]);
        fs::write("other", "topic\n").unwrap();
        git(&["add", "other"]);
        git(&["commit", "-qm", "topic"]);
        stop(&["merge", "side"]);
        fs::write("other", "merged\n").unwrap();
        git(&["commit", "-qam", "merged"]);
        git(&["checkout", "-q", "main"]);
        git(&["commit", "--allow-empty", "-qm", "later"]);
        git(&["checkout", "-q", "topic"]);
        stop(&["rebase", "--rebase-merges", "main"]);
        let [rebase, merge] = &operations()[..] else {
            panic!("{:?}", operations());
        };
        let rebasing = format!("Rebasing topic onto {}", short("main"));
        assert!(rebase.starts_with(&rebasing), "{rebase}");
        assert_eq!(merge, &format!("Merging {}", short("MERGE_HEAD")));
        git(&["rebase", "--abort"]);
        git(&["checkout", "-q", "main"]);

        git(&["bisect", "start"]);
        assert_eq!(operations(), ["Bisecting from main"]);
        git(&["bisect", "reset"]);

        // Branches named like pseudo-refs are not operations.
        for name in PSEUDO_REFS {
            git(&["branch", name]);
        }
        assert_eq!(operations(), Vec::<String>::new());
        assert!(reader.state(None, STOPPED).commits.is_empty());
    }
}
