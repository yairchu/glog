//! `glog blame`: one row per line of a file, each carrying the commit that
//! last changed it.

use std::{
    collections::HashMap,
    io::{Read, Write},
    process::Stdio,
    sync::{mpsc::RecvTimeoutError, Arc},
    time::Duration,
};

#[cfg(test)]
use std::process::Command;

use ratatui::{
    style::{Color, Style},
    text::Span,
};

use crate::{
    diff::FileSection,
    git::{self, Annotation, Collaborators, Commit, CommitKind, Version},
    log_format::{pad, Field, LogFormat},
};

mod moves;

const UNCOMMITTED_AUTHOR: &str = "Not committed yet";
const MAX_AUTHOR_WIDTH: usize = 20;
const USAGE: &str = "use glog blame [-L LINE] [--date=STYLE] [revision] [--] file";

/// The date style a command's arguments request for Blames opened from its
/// view. As in Git, the last `--date` or `--relative-date` before `--` wins.
pub(crate) fn date_style(
    args: &[String],
    options: crate::log_format::GitOptions,
) -> Option<String> {
    let mut style = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        } else if arg == "--date" {
            style = args.next().cloned();
        } else if let Some(value) = arg.strip_prefix("--date=") {
            style = Some(value.to_owned());
        } else if arg == "--relative-date" {
            style = Some("relative".to_owned());
        } else if options.takes_value(arg) {
            args.next();
        }
    }
    style
}

/// The date style to blame with: the view's, or else Git's configured one.
fn date_at(style: Option<&str>, repository: Option<&git::Repository>) -> Result<String, String> {
    match style {
        Some(date) => Ok(date.to_owned()),
        None => git::configured_log_date_at("format-local:%Y-%m-%d", repository),
    }
}

/// A pinned file snapshot whose attribution has not been requested yet.
pub struct FileSnapshot {
    pinned: Pinned,
    path: Vec<u8>,
    repository: git::Repository,
    textconv: bool,
}

enum Pinned {
    Revision {
        revision: String,
        historical_attributes: bool,
    },
    Contents(Contents),
}

/// Uncommitted file contents, kept because later edits or staging replace them.
struct Contents {
    bytes: Vec<u8>,
    editor_source: crate::editor::Source,
}

impl FileSnapshot {
    pub fn blame(&self, date: Option<&str>) -> Result<Vec<Commit>, String> {
        let date = date_at(date, Some(&self.repository))?;
        let (revision, contents, lookup) = match &self.pinned {
            Pinned::Revision {
                revision,
                historical_attributes: true,
            } => (Some(&**revision), None, BlameLookup::HistoricalAttributes),
            Pinned::Revision { revision, .. } => (Some(&**revision), None, BlameLookup::Standard),
            Pinned::Contents(contents) => (None, Some(contents), BlameLookup::Standard),
        };
        try_blame(
            revision,
            &self.path,
            Some(&self.repository),
            &date,
            self.textconv,
            contents,
            lookup,
        )
        .map_err(BlameError::message)
    }
}

/// The file versions a patch compares.
#[derive(Clone)]
pub enum PatchSides {
    /// A commit's patch. Its parent column N shows `{hash}^N`.
    Commit(String),
    /// A two-way patch. New files have no old side.
    Pair {
        old: Option<Version>,
        new: Version,
    },
    Conflict,
}

impl PatchSides {
    /// The sides of the patch shown for a revision or stash `commit`, in the
    /// section of `file`. `glog diff` resolves its sides when it loads.
    pub fn of(commit: &Commit, file: &FileSection) -> Result<Self, String> {
        let revision = |revision: String| Some(Version::Revision(revision));
        match (commit.kind, &commit.annotation, file.stash_layer) {
            (CommitKind::Revision, Some(Annotation::Stash(_)), Some(layer)) => {
                let (old, new) = crate::stash::layer_revisions(&commit.hash, layer);
                Ok(Self::Pair {
                    old: old.and_then(revision),
                    new: Version::Revision(new),
                })
            }
            (CommitKind::Revision, Some(Annotation::Stash(_)), None) => {
                Err("Select a stash file".into())
            }
            (CommitKind::Revision, ..) => Ok(Self::Commit(commit.hash.clone())),
            _ => Err("Select a patch to blame".into()),
        }
    }

    /// The version shown by a parent column, or by the result for None.
    pub(crate) fn side(&self, parent: Option<usize>) -> Result<Version, String> {
        match (self, parent) {
            (Self::Commit(hash), None) => Ok(Version::Revision(hash.clone())),
            (Self::Commit(hash), Some(parent)) => {
                Ok(Version::Revision(format!("{hash}^{}", parent + 1)))
            }
            (Self::Conflict, None) => Ok(Version::Worktree),
            (Self::Conflict, Some(0)) => Ok(Version::ConflictStage(2)),
            (Self::Conflict, Some(1)) => Ok(Version::ConflictStage(3)),
            (Self::Conflict, Some(_)) => Err("Unexpected combined patch".into()),
            (Self::Pair { new, .. }, None) => Ok(new.clone()),
            (Self::Pair { old, .. }, Some(0)) => old
                .clone()
                .ok_or_else(|| "The file is new in this patch".into()),
            (Self::Pair { .. }, Some(_)) => Err("Unexpected combined patch".into()),
        }
    }
}

/// Open the full file at the selected patch line, using its old side for deletions.
pub fn load_patch(
    sides: PatchSides,
    textconv: bool,
    patch: &str,
    row: usize,
    path: &[u8],
    repository: git::Repository,
    date: Option<&str>,
) -> Result<crate::app::App, String> {
    let (parent, number) =
        patch_position(patch, row).ok_or("Select a code line or hunk to blame")?;
    let (version, path) = patch_file(&sides, patch, parent, path, &repository)?;
    load_version_at_line(version, textconv, number, &path, repository, date)
}

pub(crate) fn patch_file(
    sides: &PatchSides,
    patch: &str,
    parent: Option<usize>,
    path: &[u8],
    repository: &git::Repository,
) -> Result<(Version, Vec<u8>), String> {
    let version = sides.side(parent)?;
    let path = match (sides, &version) {
        _ if parent.is_none() => path.to_vec(),
        (PatchSides::Conflict, _) => path.to_vec(),
        (PatchSides::Commit(hash), Version::Revision(revision)) if !is_two_way(patch) => {
            // Combined diffs normally show only the result's name, even when
            // this parent used another name. Ask Git for the rename mapping.
            parent_path(revision, hash, path, repository)?
        }
        _ => crate::hunk::file_headers(patch)
            .find_map(|line| {
                // Renames that change no lines have no `---` header.
                if let Some(path) = line.strip_prefix("rename from ") {
                    return Some(crate::diff::unquote_path(path)?.0);
                }
                let path = line.strip_prefix("--- ")?;
                let (path, _) = crate::diff::unquote_path(path.trim_end_matches('\t'))?;
                path.strip_prefix(b"a/").map(<[u8]>::to_vec)
            })
            .ok_or("Could not locate the parent file")?,
    };
    Ok((version, path))
}

pub fn load_version_at_line(
    version: Version,
    textconv: bool,
    number: usize,
    path: &[u8],
    repository: git::Repository,
    date: Option<&str>,
) -> Result<crate::app::App, String> {
    let version = match version {
        Version::ConflictStage(stage) => conflict_version(stage, path, &repository),
        version => version,
    };
    let date = date_at(date, Some(&repository))?;
    let rows = blame_version(&version, path, &repository, &date, textconv)?;
    if rows.is_empty() {
        return Err("The file is empty at this revision".into());
    }
    let mut app = crate::app::App::new(rows);
    app.set_repository(Some(repository));
    app.selected = number.saturating_sub(1).min(app.commits.len() - 1);
    app.center_selection = true;
    app.context = blame_title(&version, path).into();
    Ok(app)
}

/// Use commit history when the operation's revision contains the exact stage.
fn conflict_version(stage: u8, path: &[u8], repository: &git::Repository) -> Version {
    let resolve = |spec: &std::ffi::OsStr| {
        let output = git::read_command_at(Some(repository))
            .args(["rev-parse", "--verify"])
            .arg(spec)
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(output.stdout.trim_ascii()).into_owned())
    };
    if let Some(blob) = resolve(&blob_spec(&format!(":{stage}"), path)) {
        let candidates: &[_] = if stage == 2 {
            &["HEAD"]
        } else {
            &[
                "MERGE_HEAD",
                "CHERRY_PICK_HEAD",
                "REBASE_HEAD",
                "REVERT_HEAD^",
            ]
        };
        for revision in candidates {
            if let Some(hash) = resolve(revision.as_ref()) {
                if resolve(&blob_spec(&hash, path)).as_ref() == Some(&blob) {
                    return Version::Revision(hash);
                }
            }
        }
    }
    Version::ConflictStage(stage)
}

fn is_two_way(patch: &str) -> bool {
    crate::hunk::file_headers(patch)
        .next()
        .is_some_and(|line| line.starts_with("diff --git "))
}

/// Abbreviate the hash that starts a revision, keeping suffixes like `^2`.
fn short_revision(revision: &str) -> String {
    let hex = revision
        .find(|c: char| !c.is_ascii_hexdigit())
        .unwrap_or(revision.len());
    format!("{}{}", &revision[..hex.min(7)], &revision[hex..])
}

/// The command that blames a file version, or a description of versions in the
/// index, which Git has no simple command for.
fn blame_title(version: &Version, path: &[u8]) -> String {
    let path = crate::diff::display_path(path);
    match version {
        Version::Revision(revision) => format!("blame {} -- {path}", short_revision(revision)),
        Version::Index => format!("blame index -- {path}"),
        Version::ConflictStage(stage) => format!("blame index stage {stage} -- {path}"),
        Version::Worktree | Version::Untracked => format!("blame {path}"),
    }
}

/// Where to look for the commits that changed a file or folder: the versions
/// it may have a history up to, with its path in each. Views use the same one
/// to offer the history and to open it.
#[derive(Clone, Debug)]
pub(crate) struct PathHistory {
    pub versions: Vec<(Version, Vec<u8>)>,
    pub repository: Option<git::Repository>,
}

impl PathHistory {
    /// Whether to offer the history. A path that was never committed has none,
    /// but is offered it when telling so takes too long.
    pub fn exists(&self) -> bool {
        // Tests expect a definite answer, even on a busy machine.
        let limit = if cfg!(test) { 30_000 } else { 300 };
        self.exists_within(Duration::from_millis(limit))
    }

    fn exists_within(&self, limit: Duration) -> bool {
        let versions = || {
            (self.versions.iter()).filter_map(|(version, path)| {
                Some((version, path, std::str::from_utf8(path).ok()?))
            })
        };
        if versions().any(|(version, path, _)| self.has_path(version, path)) {
            return true;
        }
        // Only a path missing from the revision needs a walk to tell whether
        // it was there before. Without a match, it walks the whole history.
        let mut walks: Vec<_> = versions()
            .map(|(version, _, path)| {
                let mut command = git::read_command_at(self.repository.as_ref());
                command
                    .args(["rev-list", "-1"])
                    .arg(history_revision(version).unwrap_or("HEAD"))
                    .args(["--", &format!(":(top,literal){path}")]);
                command
            })
            .collect();
        let found = git::BackgroundRead::start(move |cancel| {
            walks.iter_mut().any(|walk| {
                git::output_cancellable(walk, cancel)
                    .is_ok_and(|out| out.status.success() && !out.stdout.is_empty())
            })
        });
        match found.within(limit) {
            Ok(found) => found,
            Err(error) => error == RecvTimeoutError::Timeout,
        }
    }

    /// Whether the revision that a version's history starts from has the path.
    fn has_path(&self, version: &Version, path: &[u8]) -> bool {
        let revision = history_revision(version).unwrap_or("HEAD");
        has_path(revision, path, self.repository.as_ref())
    }

    /// The versions in the order to look for commits in. A new name that isn't
    /// committed may have been another file's, so HEAD's name goes before it.
    fn by_preference(&self) -> Vec<&(Version, Vec<u8>)> {
        let mut versions: Vec<_> = self.versions.iter().collect();
        let uncommitted = |(version, _): &(Version, Vec<u8>)| history_revision(version).is_none();
        if versions.len() > 1 && uncommitted(versions[0]) {
            versions.sort_by_cached_key(|(version, path)| !self.has_path(version, path));
        }
        versions
    }

    /// The commits up to the first of the versions with any.
    pub fn load(&self) -> Result<crate::app::App, String> {
        for (version, path) in self.by_preference() {
            let path = std::str::from_utf8(path).map_err(|_| "History requires a UTF-8 path")?;
            let revision = history_revision(version);
            let args: Vec<_> = revision
                .map(str::to_owned)
                .into_iter()
                .chain(["--".into(), format!(":(top,literal){path}")])
                .collect();
            let loaded = git::load_log_at(&args, self.repository.as_ref())?;
            if !loaded.commits.is_empty() {
                let mut app = crate::app::App::new(loaded);
                app.set_repository(self.repository.clone());
                app.context = match revision {
                    Some(revision) => format!("log {} -- {path}", short_revision(revision)),
                    None => format!("log -- {path}"),
                }
                .into();
                return Ok(app);
            }
        }
        Err("No commits matched this path".into())
    }
}

/// The revision a version's history starts from. Versions which aren't
/// committed start from HEAD, where a renamed file may only have its old path.
fn history_revision(version: &Version) -> Option<&str> {
    match version {
        Version::Revision(revision) => Some(revision),
        _ => None,
    }
}

/// Whether a revision has a file, folder, or submodule at a path. Unlike
/// `cat-file`, this doesn't need the object, which submodules keep elsewhere.
fn has_path(revision: &str, path: &[u8], repository: Option<&git::Repository>) -> bool {
    git::read_command_at(repository)
        .args(["rev-parse", "--verify", "--quiet", "--end-of-options"])
        .arg(blob_spec(revision, path))
        .output()
        .is_ok_and(|out| out.status.success())
}

/// The command that shows a file version, if Git has one.
fn file_title(version: &Version, path: &[u8]) -> crate::app::Title {
    let path = crate::diff::display_path(path);
    let command = match version {
        Version::Revision(revision) => format!("show {}:{path}", short_revision(revision)),
        Version::Index => format!("show :{path}"),
        Version::ConflictStage(stage) => format!("show :{stage}:{path}"),
        Version::Worktree | Version::Untracked => return crate::app::Title::Path(path),
    };
    command.into()
}

fn blame_version(
    version: &Version,
    path: &[u8],
    repository: &git::Repository,
    date: &str,
    textconv: bool,
) -> Result<Vec<Commit>, String> {
    if !has_history(version, repository)? {
        let contents = snapshot_contents(version, path, repository, textconv)?;
        return Ok(unattributed_rows(
            &contents, version, path, repository, date, textconv,
        ));
    }
    match version {
        Version::Revision(revision) => {
            blame_with_textconv(Some(revision), path, Some(repository), date, textconv, None)
        }
        Version::Worktree => {
            blame_with_textconv(None, path, Some(repository), date, textconv, None)
        }
        Version::Index | Version::ConflictStage(_) | Version::Untracked => blame_with_textconv(
            None,
            path,
            Some(repository),
            date,
            textconv,
            Some(&Contents {
                // Blame reads --contents as is, so convert them as the patch did.
                bytes: snapshot_contents(version, path, repository, textconv)?,
                editor_source: crate::editor::Source::capture(repository, path, version),
            }),
        ),
    }
}

/// Whether Git can attribute any of the version's lines to commits. It blames
/// uncommitted versions against HEAD, so not before the first commit.
fn has_history(version: &Version, repository: &git::Repository) -> Result<bool, String> {
    Ok(match version {
        Version::Revision(_) => true,
        Version::Index | Version::Worktree => git::head_commit(Some(repository))?.is_some(),
        Version::ConflictStage(_) | Version::Untracked => false,
    })
}

/// The version's lines without attribution, each from the version itself.
fn unattributed_rows(
    contents: &[u8],
    version: &Version,
    path: &[u8],
    repository: &git::Repository,
    date: &str,
    textconv: bool,
) -> Vec<Commit> {
    let uncommitted = "0".repeat(40);
    let hash = match version {
        Version::Revision(revision) => revision,
        _ => &uncommitted,
    };
    render_lines(
        unattributed_lines(contents, hash, path),
        HashMap::new(),
        repository.clone(),
        date,
        path,
        textconv,
        crate::editor::Source::capture(repository, path, version),
    )
}

pub(crate) fn snapshot_contents(
    version: &Version,
    path: &[u8],
    repository: &git::Repository,
    textconv: bool,
) -> Result<Vec<u8>, String> {
    let revision = match version {
        Version::Revision(revision) => revision.clone(),
        Version::Index => String::new(),
        Version::ConflictStage(stage) => format!(":{stage}"),
        Version::Worktree if textconv => return converted_worktree(path, repository),
        Version::Worktree | Version::Untracked => {
            let file = repository.work_tree()?.join(git::raw_path(path));
            // Git records a symlink as its target path.
            let read = || {
                if file.symlink_metadata()?.is_symlink() {
                    return Ok(git::path_bytes(&std::fs::read_link(&file)?).into_owned());
                }
                std::fs::read(file)
            };
            return read()
                .map_err(|error| format!("could not read the working tree file: {error}"));
        }
    };
    let output = git::read_command_at(Some(repository))
        .args(["cat-file", if textconv { "--textconv" } else { "blob" }])
        .arg(blob_spec(&revision, path))
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(git::stderr_message("could not read file", &output.stderr));
    }
    Ok(output.stdout)
}

fn empty_tree(repository: &git::Repository) -> Result<String, String> {
    let empty_tree = git::read_command_at(Some(repository))
        .args(["hash-object", "-t", "tree", "--stdin"])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("could not run git hash-object: {error}"))?;
    if !empty_tree.status.success() {
        return Err(git::stderr_message(
            "git hash-object failed",
            &empty_tree.stderr,
        ));
    }
    Ok(String::from_utf8_lossy(empty_tree.stdout.trim_ascii()).into_owned())
}

/// A tracked working tree file as textconv converts it.
fn converted_worktree(path: &[u8], repository: &git::Repository) -> Result<Vec<u8>, String> {
    // A diff from the empty tree adds every converted line.
    let output = git::read_command_at(Some(repository))
        .args([
            "--literal-pathspecs",
            "diff",
            "--textconv",
            "--no-ext-diff",
            "--no-color",
            "--no-relative",
        ])
        .arg(empty_tree(repository)?)
        .arg("--")
        .arg(git::raw_path(path))
        .output()
        .map_err(|error| format!("could not run git diff: {error}"))?;
    if !output.status.success() {
        return Err(git::stderr_message("git diff failed", &output.stderr));
    }
    let mut contents = Vec::new();
    for line in output
        .stdout
        .split(|&byte| byte == b'\n')
        .skip_while(|line| !line.starts_with(b"@@"))
    {
        if let Some(code) = line.strip_prefix(b"+") {
            contents.extend_from_slice(code);
            contents.push(b'\n');
        }
    }
    Ok(contents)
}

/// The parent column (None for the result) and its one-based line number.
pub(crate) type PatchPosition = (Option<usize>, usize);

pub(crate) fn patch_position(patch: &str, row: usize) -> Option<PatchPosition> {
    let position = crate::hunk::position(patch, row)?;
    let (parent, number) = match position.row {
        crate::hunk::Row::Header { old, new: (0, 0) } => {
            let parent = old.iter().position(|&(_, count)| count > 0)?;
            (Some(parent), position.old[parent])
        }
        crate::hunk::Row::Header { .. } => (None, position.new),
        crate::hunk::Row::Line { result: true, .. } => (None, position.new),
        crate::hunk::Row::Line { parents, .. } => {
            let parent = parents.iter().position(|&present| present)?;
            (Some(parent), position.old[parent])
        }
        crate::hunk::Row::Other => return None,
    };
    Some((parent, number as usize))
}

fn parent_path(
    revision: &str,
    result: &str,
    path: &[u8],
    repository: &git::Repository,
) -> Result<Vec<u8>, String> {
    let output = git::read_command_at(Some(repository))
        .args([
            "diff",
            "--name-status",
            "-z",
            "--find-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--no-relative",
            "--no-exit-code",
            "--no-quiet",
            revision,
            result,
            "--",
        ])
        .output()
        .map_err(|error| format!("Could not locate the parent file: {error}"))?;
    if !output.status.success() {
        return Err(git::stderr_message(
            "Could not locate the parent file",
            &output.stderr,
        ));
    }
    let mut fields = output.stdout.split(|&byte| byte == 0);
    while let Some(status) = fields.next() {
        let Some(old) = fields.next() else { break };
        if status.starts_with(b"R") || status.starts_with(b"C") {
            let new = fields.next().ok_or("Missing rename destination")?;
            if new == path {
                return Ok(old.to_vec());
            }
        }
    }
    Ok(path.to_vec())
}

/// Resolve a caller-relative path before running commands at the root.
pub(crate) fn prefixed_path(path: &[u8]) -> Result<Vec<u8>, String> {
    let prefix = crate::git::read_command()
        .args(["rev-parse", "--show-prefix"])
        .output()
        .map_err(|error| format!("could not resolve file path: {error}"))?;
    if !prefix.status.success() {
        return Err(git::stderr_message(
            "could not resolve file path",
            &prefix.stderr,
        ));
    }
    let mut full = prefix
        .stdout
        .strip_suffix(b"\n")
        .unwrap_or(&prefix.stdout)
        .to_vec();
    full.extend_from_slice(path);
    let mut parts = Vec::new();
    for part in full.split(|&byte| byte == b'/') {
        match part {
            b"" | b"." => {}
            b".." => {
                parts.pop().ok_or("file path is outside the repository")?;
            }
            _ => parts.push(part),
        }
    }
    Ok(parts.join(&b'/'))
}

/// Open `path` as it is in `revision`, a resolved commit hash.
pub(crate) fn reopen_file(args: &[String]) -> Result<crate::app::App, String> {
    let invalid = || "Invalid arguments for reopening a file".to_owned();
    match args {
        [separator, path] if separator == "--" => {
            load_typed_file(path).ok_or_else(|| format!("Could not reopen {path}"))?
        }
        [separator, revision, path, directory, bare, textconv, line] if separator == "--" => {
            let path = git::hex_decode(path).ok_or_else(invalid)?;
            let directory = git::hex_decode(directory).ok_or_else(invalid)?;
            let bare = bare.parse().map_err(|_| invalid())?;
            let textconv = textconv.parse().map_err(|_| invalid())?;
            let line = line.parse().map_err(|_| invalid())?;
            let repository = git::Repository::from_location(git::raw_path(&directory), bare);
            read_file_at(
                revision.clone(),
                path,
                repository,
                Some(line),
                false,
                textconv,
            )
        }
        _ => Err(invalid()),
    }
}

pub fn load_file(revision: String, path: &str) -> Result<crate::app::App, String> {
    if path.is_empty() {
        return Err("use glog show REV:path to read a committed text file".into());
    }
    let mut path = path.as_bytes().to_vec();
    // REV:path is rooted at the repository, except for Git's explicit ./ and
    // ../ forms. Resolve those before moving commands to the repository root.
    if path.starts_with(b"./") || path.starts_with(b"../") {
        path = prefixed_path(&path)?;
    }
    let repository = git::Repository::main()?;
    load_file_at(revision, path, repository, None, false)
}

pub(crate) fn load_file_at(
    revision: String,
    path: Vec<u8>,
    repository: git::Repository,
    line: Option<usize>,
    preview_binary: bool,
) -> Result<crate::app::App, String> {
    read_file_at(revision, path, repository, line, preview_binary, true)
}

pub(crate) fn read_file_at(
    revision: String,
    path: Vec<u8>,
    repository: git::Repository,
    line: Option<usize>,
    preview_binary: bool,
    textconv: bool,
) -> Result<crate::app::App, String> {
    // Unlike `cat-file blob`, --textconv also accepts trees. Keep this view
    // restricted to files before asking Git to convert their contents.
    let output = git::read_command_at(Some(&repository))
        .args(["cat-file", "-t"])
        .arg(blob_spec(&revision, &path))
        .output()
        .map_err(|error| format!("could not inspect file: {error}"))?;
    if !output.status.success() {
        return Err(git::stderr_message(
            "could not inspect file",
            &output.stderr,
        ));
    }
    if output.stdout != b"blob\n" {
        return Err("the path is not a file; this view supports text files".into());
    }
    let binary = if preview_binary {
        revision_file_is_binary(&revision, &path, &repository)
    } else {
        None
    };
    if binary == Some(true) && (!textconv || !has_revision_textconv(&revision, &path, &repository))
    {
        return load_binary_preview(&revision, &path, &repository);
    }
    let mut command = git::read_command_at(Some(&repository));
    if binary.is_some() {
        command.arg(format!("--attr-source={revision}"));
    }
    let output = command
        // Match blame's text conversion so loading attribution keeps the
        // displayed lines and their positions unchanged.
        .args(["cat-file", if textconv { "--textconv" } else { "blob" }])
        .arg(blob_spec(&revision, &path))
        .output()
        .map_err(|error| format!("could not read file: {error}"))?;
    if binary == Some(true) && !output.status.success() {
        return load_binary_preview(&revision, &path, &repository);
    }
    if !output.status.success() {
        return Err(git::stderr_message("could not read file", &output.stderr));
    }
    if output.stdout.contains(&0) {
        if preview_binary {
            return load_binary_preview(&revision, &path, &repository);
        }
        return Err("the file is binary; this view supports text files".into());
    }
    if binary == Some(true)
        && conversion_matches_blob(&revision, &path, &repository, &output.stdout)
    {
        return load_binary_preview(&revision, &path, &repository);
    }
    let version = Version::Revision(revision.clone());
    let rows = unattributed_rows(&output.stdout, &version, &path, &repository, "", textconv);
    let mut app = file_view(rows, line.unwrap_or(1), repository.clone());
    app.context = file_title(&version, &path);
    app.pending_blame = Some(FileSnapshot {
        pinned: Pinned::Revision {
            revision,
            historical_attributes: binary.is_some(),
        },
        path,
        repository,
        textconv,
    });
    Ok(app)
}

/// Show lines without attribution columns.
fn file_view(rows: Vec<Commit>, line: usize, repository: git::Repository) -> crate::app::App {
    let mut app = crate::app::App::new(rows);
    app.selected = line_index(line, app.commits.len());
    app.center_selection = true;
    app.set_repository(Some(repository));
    app.history = crate::app::History::Blame;
    for field in Field::ATTRIBUTION {
        app.log_format.toggle(field);
    }
    app
}

/// Compare with the empty tree so Git classifies files unchanged in this commit.
/// Older Git versions without --attr-source fall back to the content check.
fn revision_file_is_binary(
    revision: &str,
    path: &[u8],
    repository: &git::Repository,
) -> Option<bool> {
    let output = git::read_command_at(Some(repository))
        .arg(format!("--attr-source={revision}"))
        .args([
            "--literal-pathspecs",
            "diff-tree",
            "-r",
            "--numstat",
            "-z",
            "--no-relative",
            "--no-ext-diff",
            "--no-textconv",
        ])
        .arg(empty_tree(repository).ok()?)
        .arg(revision)
        .arg("--")
        .arg(git::raw_path(path))
        .output()
        .ok()?;
    (output.status.success() && !output.stdout.is_empty())
        .then(|| output.stdout.starts_with(b"-\t-\t"))
}

fn has_revision_textconv(revision: &str, path: &[u8], repository: &git::Repository) -> bool {
    let Ok(attributes) = git::read_command_at(Some(repository))
        .arg(format!("--attr-source={revision}"))
        .args(["check-attr", "-z", "diff", "--"])
        .arg(git::raw_path(path))
        .output()
    else {
        return true;
    };
    let Some(driver) = attributes
        .stdout
        .split(|&byte| byte == 0)
        .nth(2)
        .filter(|_| attributes.status.success())
    else {
        return true;
    };
    let mut key = b"diff.".to_vec();
    key.extend_from_slice(driver);
    key.extend_from_slice(b".textconv");
    git::read_command_at(Some(repository))
        .args(["config", "--get"])
        .arg(git::raw_path(&key))
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Recognize an unchanged conversion without loading the raw blob a second time.
fn conversion_matches_blob(
    revision: &str,
    path: &[u8],
    repository: &git::Repository,
    converted: &[u8],
) -> bool {
    let Ok(original) = git::read_command_at(Some(repository))
        .args(["rev-parse", "--verify"])
        .arg(blob_spec(revision, path))
        .output()
    else {
        return false;
    };
    original.status.success()
        && git::pipe_through_bytes(
            git::read_command_at(Some(repository)).args(["hash-object", "--stdin"]),
            converted,
        )
        .is_some_and(|hash| hash == original.stdout)
}

fn load_binary_preview(
    revision: &str,
    path: &[u8],
    repository: &git::Repository,
) -> Result<crate::app::App, String> {
    const PREVIEW_LIMIT: u64 = 4096;
    let spec = blob_spec(revision, path);
    let size = git::read_command_at(Some(repository))
        .args(["cat-file", "-s"])
        .arg(&spec)
        .output()
        .map_err(|error| format!("could not inspect file size: {error}"))?;
    if !size.status.success() {
        return Err(git::stderr_message(
            "could not inspect file size",
            &size.stderr,
        ));
    }
    let size: u64 = String::from_utf8_lossy(size.stdout.trim_ascii())
        .parse()
        .map_err(|_| "Git returned an invalid file size")?;

    let mut child = git::read_command_at(Some(repository))
        .args(["cat-file", "blob"])
        .arg(spec)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("could not read file: {error}"))?;
    let limit = size.min(PREVIEW_LIMIT);
    let mut preview = Vec::with_capacity(limit as usize);
    let read = child
        .stdout
        .take()
        .unwrap()
        .take(limit)
        .read_to_end(&mut preview);
    // Close the pipe and reap Git once the prefix has been read.
    let truncated = size > limit && read.as_ref().is_ok_and(|&read| read as u64 == limit);
    if truncated || read.is_err() {
        let _ = child.kill();
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("could not read file: {error}"))?;
    read.map_err(|error| format!("could not read file: {error}"))?;
    if !truncated && (!output.status.success() || preview.len() as u64 != size) {
        return Err(git::stderr_message("could not read file", &output.stderr));
    }
    let mut app = binary_preview(path, size, &preview);
    app.context = file_title(&Version::Revision(revision.to_owned()), path);
    Ok(app)
}

fn binary_preview(path: &[u8], size: u64, preview: &[u8]) -> crate::app::App {
    use std::fmt::Write;
    const ROW_WIDTH: usize = 16;

    let mut text = String::new();
    for (index, row) in preview.chunks(ROW_WIDTH).enumerate() {
        let _ = write!(text, "{:08x} ", index * ROW_WIDTH);
        for byte in row {
            let _ = write!(text, " {byte:02x}");
        }
        text.push('\n');
    }
    if (preview.len() as u64) < size {
        let _ = writeln!(text, "Showing the first {} bytes.", preview.len());
    }
    let mut view = crate::range_diff::View::new(&text);
    view.set_heading(format!(
        "{} · Binary file · {} bytes",
        crate::diff::display_path(path),
        size,
    ));
    crate::app::App::range_diff(view)
}

/// Rows for file contents without blame, taking every line from `hash`.
fn unattributed_lines(contents: &[u8], hash: &str, path: &[u8]) -> Vec<PorcelainLine> {
    contents
        .split_inclusive(|&byte| byte == b'\n')
        .enumerate()
        .map(|(index, code)| PorcelainLine {
            hash: hash.to_owned(),
            number: index + 1,
            code: code.strip_suffix(b"\n").unwrap_or(code).to_vec(),
            source_path: path.to_vec(),
            source_number: index + 1,
            previous: None,
        })
        .collect()
}

/// The blamed file version and what its rows share.
#[derive(Debug, PartialEq, Eq)]
pub struct BlameFile {
    /// Paths in Git's blame output are relative to the repository root.
    /// In bare repositories, run historical queries from the Git directory.
    pub repository: git::Repository,
    pub(crate) date: String,
    pub textconv: bool,
    path: Vec<u8>,
    editor_source: crate::editor::Source,
    /// What the file points to, if it is a symlink.
    symlink: Option<Vec<u8>>,
    /// Hunk headers captured with the uncommitted snapshot, before later edits
    /// or staging can change the meaning of its line numbers.
    uncommitted_diff: Option<Result<String, String>>,
    hash_width: usize,
    date_width: usize,
    author_width: usize,
    number_width: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlameLine {
    pub file: Arc<BlameFile>,
    pub number: usize,
    pub code: Vec<Span<'static>>,
    /// The previous line came from a different commit.
    pub starts_chunk: bool,
    /// The file's path and this line's number in the commit that last
    /// changed it.
    pub source_path: Vec<u8>,
    pub source_number: usize,
    /// That commit's parent and the file's path there, unless the commit
    /// added the file without history to follow.
    pub previous: Option<(String, Vec<u8>)>,
}

impl BlameLine {
    pub(crate) fn file_restart_args(&self) -> Option<Vec<String>> {
        let crate::editor::Source::Revision(revision) = &self.file.editor_source else {
            return None;
        };
        let repository = &self.file.repository;
        Some(vec![
            "--open-file".into(),
            "--".into(),
            revision.clone(),
            git::hex_encode(&self.file.path),
            git::hex_encode(&git::path_bytes(repository.directory())),
            repository.is_bare().to_string(),
            self.file.textconv.to_string(),
            self.number.to_string(),
        ])
    }

    pub(crate) fn path(&self) -> &[u8] {
        &self.file.path
    }

    /// The history of the file, up to the version shown.
    pub(crate) fn path_history(&self) -> PathHistory {
        let path = self.file.path.as_slice();
        let versions = match &self.file.editor_source {
            crate::editor::Source::Revision(revision) => {
                vec![(Version::Revision(revision.clone()), path.to_vec())]
            }
            // Renames that aren't committed yet fall back to the old name.
            _ => [path, &self.source_path]
                .into_iter()
                .chain(self.previous.as_ref().map(|(_, path)| path.as_slice()))
                .map(|path| (Version::Worktree, path.to_vec()))
                .collect(),
        };
        PathHistory {
            versions,
            repository: Some(self.file.repository.clone()),
        }
    }

    pub fn is_symlink(&self) -> bool {
        self.file.symlink.is_some()
    }

    /// The source text, marking a symlink, which Enter follows where there
    /// is no blame to open commits from.
    pub(crate) fn text(&self, format: &LogFormat) -> Vec<Span<'static>> {
        let mut spans = self.code.clone();
        if self.is_symlink() {
            let blamed = Field::ATTRIBUTION
                .into_iter()
                .any(|field| format.shows(field));
            if !blamed {
                for span in &mut spans {
                    span.style = span
                        .style
                        .add_modifier(ratatui::style::Modifier::UNDERLINED);
                }
            }
            spans.insert(0, Span::styled("→ ", Style::default().fg(Color::DarkGray)));
        }
        spans
    }

    pub fn editor_target(&self) -> Result<crate::editor::Target, String> {
        crate::editor::Target::from_file(
            &self.file.repository,
            &self.file.path,
            Some(u32::try_from(self.number).map_err(|_| "Line number is too large")?),
            &self.file.editor_source,
            if self.file.textconv {
                crate::editor::Textconv::Allowed
            } else {
                crate::editor::Textconv::Disabled
            },
        )
    }
}

/// The version of a file on disk, depending on whether HEAD or the index has
/// it. Git follows renames in the index to their history.
pub(crate) fn worktree_version(path: &[u8], repository: &git::Repository) -> Version {
    let staged = || {
        let mut pathspec = std::ffi::OsString::from(":(top,literal)");
        pathspec.push(git::raw_path(path));
        git::read_command_at(Some(repository))
            .args(["ls-files", "-z", "--"])
            .arg(pathspec)
            .output()
            .is_ok_and(|out| out.status.success() && !out.stdout.is_empty())
    };
    if has_path("HEAD", path, Some(repository)) || staged() {
        Version::Worktree
    } else {
        Version::Untracked
    }
}

/// Open a file on disk for `path` or `path:LINE` as typed, or None if there
/// is no such file. A file whose name ends like a line number wins.
pub fn load_typed_file(typed: &str) -> Option<Result<crate::app::App, String>> {
    let exists = |path: &str| std::path::Path::new(path).exists();
    let (path, line) = if exists(typed) {
        (typed, None)
    } else {
        let (path, line) = split_path_line(typed).filter(|(path, _)| exists(path))?;
        (path, Some(line))
    };
    Some((|| {
        let line = line.map_or(Ok(1), positive_line_number)?;
        if !std::path::Path::new(path).is_file() {
            return Err(format!("{path} is not a file"));
        }
        let repository = git::Repository::main()?;
        load_worktree_file(root_path(path, &repository)?, repository, line)
    })())
}

fn load_worktree_file(
    path: Vec<u8>,
    repository: git::Repository,
    line: usize,
) -> Result<crate::app::App, String> {
    let path = tracked_spelling(path, &repository);
    let version = worktree_version(&path, &repository);
    load_text_version(version, &path, repository, line)
}

fn load_text_version(
    version: Version,
    path: &[u8],
    repository: git::Repository,
    line: usize,
) -> Result<crate::app::App, String> {
    if snapshot_contents(&version, path, &repository, false)?.contains(&0) {
        return Err("the file is binary; this view supports text files".into());
    }
    load_version(version, path, repository, line)
}

fn is_symlink(path: &[u8], source: &crate::editor::Source, repository: &git::Repository) -> bool {
    let mut command = git::read_command_at(Some(repository));
    match source {
        crate::editor::Source::Worktree => {
            return repository.work_tree().is_ok_and(|root| {
                root.join(git::raw_path(path))
                    .symlink_metadata()
                    .is_ok_and(|metadata| metadata.is_symlink())
            })
        }
        crate::editor::Source::Revision(revision) => command
            .args(["ls-tree", "-z", "--full-tree", revision, "--"])
            .arg(git::raw_path(path)),
        crate::editor::Source::Index(_) => {
            let mut pathspec = std::ffi::OsString::from(":(top,literal)");
            pathspec.push(git::raw_path(path));
            command.args(["ls-files", "-s", "-z", "--"]).arg(pathspec)
        }
    };
    command
        .output()
        .is_ok_and(|output| output.stdout.starts_with(b"120000 "))
}

/// Open the file that the symlink `link` points to, in the same version.
pub fn load_symlink_target(link: &BlameFile) -> Result<crate::app::App, String> {
    let target = link.symlink.as_deref().ok_or("The file isn't a symlink")?;
    let repository = link.repository.clone();
    let shown = crate::diff::display_path(target);
    if let crate::editor::Source::Worktree = link.editor_source {
        let path = repository
            .work_tree()?
            .join(git::raw_path(&link.path))
            .parent()
            .ok_or("The file has no directory")?
            .join(git::raw_path(target));
        // Another symlink opens as one, even if its own target is missing.
        let metadata = path
            .symlink_metadata()
            .map_err(|error| format!("Could not open {shown}: {error}"))?;
        if !metadata.is_symlink() && !metadata.is_file() {
            return Err(format!("{shown} is not a file"));
        }
        return load_worktree_file(absolute_root_path(&path, &repository)?, repository, 1);
    }
    let outside = || format!("{shown} is outside the repository");
    if target.starts_with(b"/") {
        return Err(outside());
    }
    let mut parts: Vec<&[u8]> = link.path.split(|&byte| byte == b'/').collect();
    parts.pop();
    for part in target.split(|&byte| byte == b'/') {
        match part {
            b"" | b"." => {}
            b".." => {
                parts.pop().ok_or_else(outside)?;
            }
            _ => parts.push(part),
        }
    }
    let path = parts.join(&b'/');
    if path.is_empty() {
        return Err(format!("{shown} is not a file"));
    }
    match &link.editor_source {
        crate::editor::Source::Revision(revision) => read_file_at(
            revision.clone(),
            path,
            repository,
            None,
            false,
            link.textconv,
        ),
        _ => load_text_version(Version::Index, &path, repository, 1),
    }
}

/// The path as Git tracks it, where the filesystem ignores the case typed.
fn tracked_spelling(path: Vec<u8>, repository: &git::Repository) -> Vec<u8> {
    let ignores_case = git::read_command_at(Some(repository))
        .args(["config", "--type=bool", "--get", "core.ignorecase"])
        .output()
        .is_ok_and(|output| output.stdout.trim_ascii() == b"true");
    if !ignores_case {
        return path;
    }
    let mut pathspec = std::ffi::OsString::from(":(top,literal,icase)");
    pathspec.push(git::raw_path(&path));
    let Ok(output) = git::read_command_at(Some(repository))
        .args(["ls-files", "-z", "--full-name", "--"])
        .arg(pathspec)
        .output()
    else {
        return path;
    };
    let tracked = || {
        output
            .stdout
            .split(|&byte| byte == 0)
            .filter(|name| !name.is_empty())
    };
    if tracked().any(|name| name == path) {
        return path;
    }
    tracked().next().map_or(path, <[u8]>::to_vec)
}

/// The path from the repository root of one typed in the current directory.
fn root_path(path: &str, repository: &git::Repository) -> Result<Vec<u8>, String> {
    let absolute = std::path::Path::new(path);
    if !absolute.is_absolute() {
        return prefixed_path(path.as_bytes());
    }
    absolute_root_path(absolute, repository)
}

fn absolute_root_path(
    absolute: &std::path::Path,
    repository: &git::Repository,
) -> Result<Vec<u8>, String> {
    let outside = || "file path is outside the repository".to_owned();
    let (Some(directory), Some(name)) = (absolute.parent(), absolute.file_name()) else {
        return Err(outside());
    };
    let canonical = |path: &std::path::Path| path.canonicalize().map_err(|e| e.to_string());
    let directory = canonical(directory)?;
    let directory = directory
        .strip_prefix(canonical(repository.work_tree()?)?)
        .map_err(|_| outside())?;
    Ok(git::path_bytes(&directory.join(name)).into_owned())
}

/// Open a file version at a line, retaining raw path bytes. Attribution loads
/// only once a column needs it.
pub fn load_version(
    version: Version,
    path: &[u8],
    repository: git::Repository,
    line: usize,
) -> Result<crate::app::App, String> {
    let bytes = snapshot_contents(&version, path, &repository, false)?;
    let rows = unattributed_rows(&bytes, &version, path, &repository, "", false);
    if rows.is_empty() {
        return Err("The file is empty".into());
    }
    let mut app = file_view(rows, line, repository.clone());
    if has_history(&version, &repository)? {
        app.pending_blame = Some(FileSnapshot {
            pinned: match &version {
                Version::Revision(revision) => Pinned::Revision {
                    revision: revision.clone(),
                    historical_attributes: false,
                },
                _ => Pinned::Contents(Contents {
                    bytes,
                    editor_source: crate::editor::Source::capture(&repository, path, &version),
                }),
            },
            path: path.to_vec(),
            repository,
            textconv: false,
        });
    }
    app.context = file_title(&version, path);
    Ok(app)
}

/// The view for `glog blame` arguments, dated as they request or else in
/// the inherited `date` style.
pub fn load_app(args: &[String], date: Option<&str>) -> Result<crate::app::App, String> {
    let (rows, selected) = load(args, date)?;
    let mut app = crate::app::App::new(rows);
    // Blame resolved its repository for the rows.
    app.set_repository(
        app.commits
            .first()
            .and_then(Commit::blame)
            .map(|line| line.file.repository.clone()),
    );
    app.selected = selected;
    app.center_selection = true;
    Ok(app)
}

/// Rows for `glog blame` arguments, and the row to select.
fn load(args: &[String], inherited_date: Option<&str>) -> Result<(Vec<Commit>, usize), String> {
    let mut line = None;
    let mut date = None;
    let mut positional = Vec::new();
    let mut separated = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" => {
                let rest: Vec<_> = args.by_ref().collect();
                let [path] = rest[..] else {
                    return Err(format!("expected one file after --; {USAGE}"));
                };
                separated = Some(path.clone());
            }
            "-L" | "--date" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("{arg} requires a value"))?;
                if arg == "-L" {
                    line = Some(parse_line(value)?);
                } else {
                    date = Some(value.clone());
                }
            }
            _ if arg.starts_with("--date=") => date = Some(arg["--date=".len()..].to_owned()),
            _ if arg.starts_with("-L") => line = Some(parse_line(&arg[2..])?),
            _ if arg.starts_with('-') => {
                return Err(format!("unsupported blame argument {arg:?}; {USAGE}"))
            }
            _ => positional.push(arg.clone()),
        }
    }
    let literal_path = separated.is_some() || line.is_some();
    if let Some(path) = separated {
        positional.push(path);
    }
    let (revision, path) = match positional.as_slice() {
        [path] => (None, path),
        [revision, path] => (Some(revision.as_str()), path),
        [] => return Err(format!("missing file; {USAGE}")),
        _ => return Err(format!("too many arguments; {USAGE}")),
    };
    let date = match date {
        Some(date) => date,
        None => date_at(inherited_date, None)?,
    };
    let rows = if let Some((file, number)) = split_path_line(path).filter(|_| !literal_path) {
        match try_blame(
            revision,
            path.as_bytes(),
            None,
            &date,
            true,
            None,
            BlameLookup::CheckLineSuffix,
        ) {
            Err(BlameError::UnavailablePath(_)) => {
                line = Some(positive_line_number(number)?);
                blame(revision, file.as_bytes(), None, &date)?
            }
            result => result.map_err(BlameError::message)?,
        }
    } else {
        blame(revision, path.as_bytes(), None, &date)?
    };
    let selected = line_index(line.unwrap_or(1), rows.len());
    Ok((rows, selected))
}

pub(crate) fn split_path_line(path: &str) -> Option<(&str, &str)> {
    path.rsplit_once(':').filter(|(file, suffix)| {
        !file.is_empty() && !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
    })
}

pub(crate) fn positive_line_number(number: &str) -> Result<usize, String> {
    number
        .parse()
        .ok()
        .filter(|&line| line > 0)
        .ok_or_else(|| format!("invalid line number {number:?}"))
}

pub(crate) fn line_index(line: usize, len: usize) -> usize {
    line.saturating_sub(1).min(len.saturating_sub(1))
}

/// Accept Git's `-L START,END` form, but only to choose where to start.
fn parse_line(value: &str) -> Result<usize, String> {
    let start = value.split_once(',').map_or(value, |(start, _)| start);
    start
        .parse()
        .ok()
        .filter(|&line| line > 0)
        .ok_or_else(|| format!("-L takes a line number, not {value:?}"))
}

pub struct ParentBlame {
    pub commits: Vec<Commit>,
    pub selected: usize,
    pub context: String,
}

/// Blame before the commit that last changed `line`, following moved code to
/// its origin or mapping edits and insertions through the same-file diff.
pub fn load_parent(commit: &Commit, line: &BlameLine) -> Result<ParentBlame, String> {
    if commit.kind == CommitKind::WorkingTree {
        let (parent, path) = line
            .previous
            .as_ref()
            .ok_or("No earlier version of this file at HEAD")?;
        let diff = line
            .file
            .uncommitted_diff
            .as_ref()
            .ok_or("No earlier version of this file at HEAD")?
            .as_ref()
            .map_err(Clone::clone)?;
        return load_parent_file(commit, line, parent, path, parent_line(diff, line.number));
    }
    let no_history = || {
        format!(
            "{} added this file; nothing earlier to blame",
            commit.short_hash
        )
    };
    let (parent, path) = match &line.previous {
        Some((parent, path)) => (parent.as_str(), path.as_slice()),
        None => (
            commit.parents.first().ok_or_else(no_history)?.as_str(),
            line.source_path.as_slice(),
        ),
    };
    // Move detection diffs the whole commit, so any file in it can fail it.
    // That must not hide what the line's own file history shows.
    if let Ok(Some((path, number))) = moves::origin(commit, line, parent) {
        return load_parent_file(commit, line, parent, &path, number);
    }
    // A new file can contain moved code, but has no same-file fallback.
    if line.previous.is_none() {
        return Err(no_history());
    }
    let diff = parent_diff_command(&line.file.repository, line.file.textconv)
        .arg(blob_spec(parent, path))
        .arg(blob_spec(&commit.hash, &line.source_path))
        .output()
        .map_err(|error| format!("could not run git diff: {error}"))?;
    if !diff.status.success() {
        return Err(git::stderr_message("git diff failed", &diff.stderr));
    }
    let number = parent_line(&String::from_utf8_lossy(&diff.stdout), line.source_number);
    load_parent_file(commit, line, parent, path, number)
}

fn parent_diff_command(repository: &git::Repository, textconv: bool) -> std::process::Command {
    let mut command = git::read_command_at(Some(repository));
    command.env("LC_ALL", "C").args([
        "--literal-pathspecs",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-relative",
        "--no-renames",
        "--no-exit-code",
        "--no-quiet",
        if textconv {
            "--textconv"
        } else {
            "--no-textconv"
        },
        "-U0",
        "--inter-hunk-context=0",
    ]);
    command
}

fn uncommitted_diff(
    repository: &git::Repository,
    textconv: bool,
    parent: &str,
    path: &[u8],
    snapshot: &[PorcelainLine],
) -> Result<String, String> {
    let original = git::read_command_at(Some(repository))
        .arg("cat-file")
        .arg(if textconv { "--textconv" } else { "blob" })
        .arg(blob_spec(parent, path))
        .output()
        .map_err(|error| format!("could not read the HEAD file: {error}"))?;
    if !original.status.success() {
        return Err(git::stderr_message(
            "could not read the HEAD file",
            &original.stderr,
        ));
    }

    // Compare the contents Git blamed. A worktree diff can skip entries
    // marked assume-unchanged and can see edits made after blame ran.
    let diff = || -> std::io::Result<_> {
        let directory = tempfile::tempdir()?;
        let old = directory.path().join("before");
        let new = directory.path().join("after");
        let mut original = original.stdout;
        // Porcelain ends every source line with a newline, even at EOF.
        if !original.is_empty() && !original.ends_with(b"\n") {
            original.push(b'\n');
        }
        std::fs::write(&old, original)?;
        let mut displayed = Vec::new();
        for line in snapshot {
            displayed.extend_from_slice(&line.code);
            displayed.push(b'\n');
        }
        std::fs::write(&new, displayed)?;
        parent_diff_command(repository, false)
            .args(["--no-index", "--text", "--"])
            .arg(old)
            .arg(new)
            .output()
    };
    let output = diff().map_err(|error| format!("could not diff the blame snapshot: {error}"))?;
    if !output.status.success() && output.status.code() != Some(1) {
        return Err(git::stderr_message("git diff failed", &output.stderr));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.starts_with("@@ ") && crate::hunk::header(line).is_some())
        .collect::<Vec<_>>()
        .join("\n"))
}

fn load_parent_file(
    commit: &Commit,
    line: &BlameLine,
    parent: &str,
    path: &[u8],
    number: usize,
) -> Result<ParentBlame, String> {
    let commits = blame_with_textconv(
        Some(parent),
        path,
        Some(&line.file.repository),
        &line.file.date,
        line.file.textconv,
        None,
    )?;
    let selected = number
        .saturating_sub(1)
        .min(commits.len().saturating_sub(1));
    Ok(ParentBlame {
        commits,
        selected,
        context: format!(
            "blame {} -- {}",
            &parent[..commit.short_hash.len().min(parent.len())],
            crate::diff::display_path(path)
        ),
    })
}

/// Build a revision:path argument without converting path bytes to text.
fn blob_spec(revision: &str, path: &[u8]) -> std::ffi::OsString {
    let mut spec = std::ffi::OsString::from(format!("{revision}:"));
    spec.push(git::raw_path(path));
    spec
}

/// Map a line through the hunks of a `-U0` diff to the old version: changed
/// lines map to the start of what they replaced, and added lines to the line
/// before them.
fn parent_line(diff: &str, line: usize) -> usize {
    let mut offset = 0isize;
    for header in diff.lines().filter_map(crate::hunk::header) {
        let [(old_start, old_count)] = header.old[..] else {
            continue;
        };
        let (new_start, new_count) = header.new;
        let [old_start, old_count, new_start, new_count] =
            [old_start, old_count, new_start, new_count].map(|n| n as usize);
        // An empty range names the line before the position it refers to.
        let (old_first, old_end) = if old_count == 0 {
            (old_start + 1, old_start + 1)
        } else {
            (old_start, old_start + old_count)
        };
        let (new_first, new_end) = if new_count == 0 {
            (new_start + 1, new_start + 1)
        } else {
            (new_start, new_start + new_count)
        };
        if line < new_first {
            break;
        }
        if line < new_end {
            return old_first.min(old_end.saturating_sub(1)).max(1);
        }
        offset = old_end as isize - new_end as isize;
    }
    line.saturating_add_signed(offset).max(1)
}

fn blame(
    revision: Option<&str>,
    path: &[u8],
    repository: Option<&git::Repository>,
    date: &str,
) -> Result<Vec<Commit>, String> {
    blame_with_textconv(revision, path, repository, date, true, None)
}

fn blame_with_textconv(
    revision: Option<&str>,
    path: &[u8],
    repository: Option<&git::Repository>,
    date: &str,
    textconv: bool,
    // Blame these file contents in place of the working tree's.
    contents: Option<&Contents>,
) -> Result<Vec<Commit>, String> {
    try_blame(
        revision,
        path,
        repository,
        date,
        textconv,
        contents,
        BlameLookup::Standard,
    )
    .map_err(BlameError::message)
}

enum BlameLookup {
    Standard,
    CheckLineSuffix,
    HistoricalAttributes,
    /// Blame the contents without applying the path's clean filter to them.
    Unfiltered,
}

enum BlameError {
    UnavailablePath(String),
    Other(String),
}

impl BlameError {
    fn is_unavailable_path(stderr: &[u8]) -> bool {
        // Git uses the same exit status for path lookup and other fatal
        // errors. Match its C-locale diagnostics, including the error for a
        // tracked file replaced by a directory in the working tree.
        stderr
            .split(|&byte| byte == b'\n')
            .find(|line| line.starts_with(b"fatal: "))
            .is_some_and(|line| {
                line.starts_with(b"fatal: no such path ")
                    || line.starts_with(b"fatal: unsupported file type ")
                    || (line.starts_with(b"fatal: Cannot lstat ")
                        && stderr
                            .trim_ascii_end()
                            .ends_with(b": No such file or directory"))
            })
    }

    fn message(self) -> String {
        match self {
            Self::UnavailablePath(message) | Self::Other(message) => message,
        }
    }
}

impl From<String> for BlameError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

/// The name of the filter that attributes assign to `path`.
fn filter_driver(path: &[u8], repository: Option<&git::Repository>) -> Option<String> {
    let output = git::read_command_at(repository)
        .args(["check-attr", "-z", "filter", "--"])
        .arg(git::raw_path(path))
        .output()
        .ok()?;
    let value = output.stdout.split(|&byte| byte == 0).nth(2)?;
    String::from_utf8(value.to_vec()).ok()
}

fn try_blame(
    revision: Option<&str>,
    path: &[u8],
    repository: Option<&git::Repository>,
    date: &str,
    textconv: bool,
    contents: Option<&Contents>,
    lookup: BlameLookup,
) -> Result<Vec<Commit>, BlameError> {
    let pinned = revision.map(|revision| {
        git::resolve_names([revision], repository)
            .remove(revision)
            .unwrap_or_else(|| revision.to_owned())
    });
    let revision = pinned.as_deref();
    let displayed_path = if repository.is_some() || git::raw_path(path).is_absolute() {
        path.to_vec()
    } else {
        prefixed_path(path)?
    };
    let editor_source = match (revision, contents) {
        (Some(revision), _) => crate::editor::Source::Revision(revision.to_owned()),
        (None, Some(contents)) => contents.editor_source.clone(),
        (None, None) => crate::editor::Source::Worktree,
    };
    let mut command = git::read_command_at(repository);
    if let (BlameLookup::HistoricalAttributes, Some(revision)) = (&lookup, revision) {
        command.arg(format!("--attr-source={revision}"));
    }
    if matches!(lookup, BlameLookup::Unfiltered) {
        if let Some(filter) = filter_driver(path, repository) {
            for setting in ["clean=", "process=", "required=false"] {
                command.args(["-c", &format!("filter.{filter}.{setting}")]);
            }
        }
    }
    command.args(["-c", "core.quotepath=true", "blame", "--porcelain"]);
    if !textconv {
        command.arg("--no-textconv");
    }
    if contents.is_some() {
        command.args(["--contents", "-"]).stdin(Stdio::piped());
    } else {
        // Unlike output(), spawn() would share the terminal's input.
        command.stdin(Stdio::null());
    }
    let mut child = command
        .args(revision)
        .arg("--")
        .arg(git::raw_path(path))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("could not run git blame: {error}"))?;
    let stdin = child.stdin.take();
    let output = std::thread::scope(|scope| {
        if let (Some(contents), Some(mut stdin)) = (contents, stdin) {
            // Write while reading, so Git can't block on a full stderr pipe
            // before it reads all contents. It closes its input early only on
            // errors, which its exit status reports.
            scope.spawn(move || {
                let _ = stdin.write_all(&contents.bytes);
            });
        }
        child.wait_with_output()
    })
    .map_err(|error| format!("could not run git blame: {error}"))?;
    if !output.status.success() {
        let message = git::stderr_message("git blame failed", &output.stderr);
        // Only the diagnostic probe needs a fixed locale. Disable textconv
        // there so converters always run with the caller's environment.
        if matches!(lookup, BlameLookup::CheckLineSuffix)
            && git::read_command_at(repository)
                .env("LC_ALL", "C")
                .args(["blame", "--porcelain", "--no-textconv"])
                .args(revision)
                .arg("--")
                .arg(git::raw_path(path))
                .output()
                .is_ok_and(|probe| {
                    !probe.status.success() && BlameError::is_unavailable_path(&probe.stderr)
                })
        {
            return Err(BlameError::UnavailablePath(message));
        }
        return Err(BlameError::Other(message));
    }
    let lines = parse_porcelain(&output.stdout)?;
    // Git applies clean filters to the contents. One that adds or drops lines
    // would leave the blame out of step with the contents shown.
    if contents.is_some_and(|contents| {
        contents
            .bytes
            .split_inclusive(|&byte| byte == b'\n')
            .count()
            != lines.len()
    }) && !matches!(lookup, BlameLookup::Unfiltered)
    {
        return try_blame(
            revision,
            path,
            repository,
            date,
            textconv,
            contents,
            BlameLookup::Unfiltered,
        );
    }
    let repository = match repository {
        Some(repository) => repository.clone(),
        None => git::Repository::main()?,
    };
    let details = commit_details(&lines, date, &repository)?;
    Ok(render_lines(
        lines,
        details,
        repository,
        date,
        &displayed_path,
        textconv,
        editor_source,
    ))
}

fn render_lines(
    lines: Vec<PorcelainLine>,
    details: HashMap<String, Details>,
    repository: git::Repository,
    date: &str,
    path: &[u8],
    textconv: bool,
    editor_source: crate::editor::Source,
) -> Vec<Commit> {
    let mut highlighted = highlight(&crate::diff::display_path(path), &lines).map(Vec::into_iter);
    let width = |text: &str| Span::raw(text).width();
    let symlink = match &lines[..] {
        // Git stores a symlink as its target, without a newline.
        [line] if is_symlink(path, &editor_source, &repository) => Some(line.code.clone()),
        _ => None,
    };
    let file = Arc::new(BlameFile {
        symlink,
        editor_source,
        uncommitted_diff: lines.iter().find_map(|line| {
            let (parent, path) = line.previous.as_ref().filter(|_| line.is_uncommitted())?;
            Some(uncommitted_diff(
                &repository,
                textconv,
                parent,
                path,
                &lines,
            ))
        }),
        repository,
        date: date.to_owned(),
        textconv,
        path: path.to_vec(),
        hash_width: details
            .values()
            .map(|d| d.short_hash.len())
            .max()
            .unwrap_or(7),
        date_width: details.values().map(|d| width(&d.date)).max().unwrap_or(0),
        author_width: details
            .values()
            .map(|d| {
                width(&crate::log_format::author_label(&d.author)) + badge_width(&d.collaborators)
            })
            .chain(
                lines
                    .iter()
                    .any(PorcelainLine::is_uncommitted)
                    .then(|| width(UNCOMMITTED_AUTHOR)),
            )
            .max()
            .unwrap_or(0)
            .min(MAX_AUTHOR_WIDTH),
        number_width: lines.len().to_string().len(),
    });
    let mut previous_hash = None;
    lines
        .into_iter()
        .map(|line| {
            let starts_chunk = previous_hash.as_ref() != Some(&line.hash);
            previous_hash = Some(line.hash.clone());
            let mut commit = Commit {
                // Enter opens Status for lines changed in the working tree.
                kind: if line.is_uncommitted() {
                    CommitKind::WorkingTree
                } else {
                    CommitKind::Revision
                },
                annotation: None,
                diff_args: Vec::new(),
                hash: line.hash.clone(),
                short_hash: line.hash[..file.hash_width.min(line.hash.len())].to_owned(),
                decorations: Default::default(),
                subject: String::new(),
                author: if line.is_uncommitted() {
                    UNCOMMITTED_AUTHOR.to_owned()
                } else {
                    String::new()
                },
                author_email: String::new(),
                author_date: String::new(),
                collaborators: Collaborators::default(),
                graph: vec![String::new()],
                traversal: git::Traversal::default(),
                graph_node: '*',
                forks: Vec::new(),
                parents: Vec::new(),
            };
            if let Some(details) = details.get(&line.hash) {
                commit.parents = details.parents.clone();
                commit.short_hash = details.short_hash.clone();
                commit.author = details.author.clone();
                commit.author_email = details.author_email.clone();
                commit.author_date = details.date.clone();
                commit.collaborators = details.collaborators.clone();
            }
            commit.annotation = Some(Annotation::Blame(BlameLine {
                file: file.clone(),
                number: line.number,
                code: crate::ansi::display_spans(
                    match highlighted.as_mut().and_then(Iterator::next) {
                        Some(spans) => spans,
                        None => vec![Span::raw(String::from_utf8_lossy(&line.code).into_owned())],
                    },
                ),
                starts_chunk,
                source_path: line.source_path,
                source_number: line.source_number,
                previous: line.previous,
            }));
            commit
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
struct PorcelainLine {
    hash: String,
    number: usize,
    code: Vec<u8>,
    source_path: Vec<u8>,
    source_number: usize,
    previous: Option<(String, Vec<u8>)>,
}

impl PorcelainLine {
    fn is_uncommitted(&self) -> bool {
        self.hash.bytes().all(|byte| byte == b'0')
    }
}

/// Git describes each commit once, and again only where its lines came
/// from another path, so origins carry over between line groups.
fn parse_porcelain(output: &[u8]) -> Result<Vec<PorcelainLine>, String> {
    let invalid = || "invalid Git blame output".to_owned();
    let unquote = |path: &str| {
        crate::diff::unquote_path(path)
            .map(|(bytes, _)| bytes)
            .ok_or_else(invalid)
    };
    #[derive(Clone)]
    struct Origin {
        source_path: Vec<u8>,
        previous: Option<(String, Vec<u8>)>,
    }
    let mut origins: HashMap<String, Origin> = HashMap::new();
    let mut header: Option<(String, usize, usize)> = None;
    let mut previous = None;
    let mut lines = Vec::new();
    for line in output.split(|&byte| byte == b'\n') {
        if let Some(code) = line.strip_prefix(b"\t") {
            let (hash, source_number, number) = header.take().ok_or_else(invalid)?;
            let Origin {
                source_path,
                previous,
            } = origins.get(&hash).cloned().ok_or_else(invalid)?;
            lines.push(PorcelainLine {
                hash,
                number,
                code: code.to_vec(),
                source_path,
                source_number,
                previous,
            });
        } else if let Some((hash, _, _)) = &header {
            let line = String::from_utf8_lossy(line);
            if let Some(rest) = line.strip_prefix("previous ") {
                let (parent, path) = rest.split_once(' ').ok_or_else(invalid)?;
                previous = Some((parent.to_owned(), unquote(path)?));
            } else if let Some(path) = line.strip_prefix("filename ") {
                origins.insert(
                    hash.clone(),
                    Origin {
                        source_path: unquote(path)?,
                        previous: previous.take(),
                    },
                );
            }
            // Authors and dates come from Git's log formatting instead.
        } else if !line.is_empty() {
            let line = std::str::from_utf8(line).map_err(|_| invalid())?;
            let mut fields = line.split(' ');
            let hash = fields
                .next()
                .filter(|hash| hash.len() >= 40 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or_else(invalid)?;
            let mut number = || {
                fields
                    .next()
                    .and_then(|field| field.parse().ok())
                    .ok_or_else(invalid)
            };
            let source_number = number()?;
            let final_number = number()?;
            header = Some((hash.to_owned(), source_number, final_number));
        }
    }
    if header.is_some() {
        return Err(invalid());
    }
    Ok(lines)
}

struct Details {
    parents: Vec<String>,
    short_hash: String,
    author: String,
    author_email: String,
    date: String,
    collaborators: Collaborators,
}

/// Format authors, dates, and coauthors as Log does.
fn commit_details(
    lines: &[PorcelainLine],
    date: &str,
    repository: &git::Repository,
) -> Result<HashMap<String, Details>, String> {
    let mut input = String::new();
    let mut seen = std::collections::HashSet::new();
    for line in lines {
        if !line.is_uncommitted() && seen.insert(&line.hash) {
            input.push_str(&line.hash);
            input.push('\n');
        }
    }
    if input.is_empty() {
        return Ok(HashMap::new());
    }
    let output = git::pipe_through(
        git::read_command_at(Some(repository))
            .env("LC_ALL", "C")
            .args(["log", "--no-walk=unsorted", "--stdin", "--no-show-signature"])
            .arg(format!("--date={date}"))
            .arg("--format=%x1e%H%x1f%h%x1f%an%x1f%ae%x1f%ad%x1f%P%x1f%(trailers:key=Co-authored-by,valueonly,unfold,separator=%x1d)"),
        input.as_bytes(),
    )
    .ok_or("could not read the blamed commits")?;
    output
        .split('\x1e')
        .skip(1)
        .map(|record| {
            let fields: Vec<_> = record.trim_end_matches('\n').split('\x1f').collect();
            let [hash, short_hash, author, email, date, parents, trailers] = fields[..] else {
                return Err("invalid Git log output".to_owned());
            };
            if date.chars().any(char::is_control) {
                return Err("Git blame dates must fit on one line; use --date=iso-strict".into());
            }
            Ok((
                hash.to_owned(),
                Details {
                    parents: parents.split_whitespace().map(str::to_owned).collect(),
                    short_hash: short_hash.to_owned(),
                    author: author.to_owned(),
                    author_email: email.to_owned(),
                    date: date.to_owned(),
                    collaborators: Collaborators::parse(trailers, email),
                },
            ))
        })
        .collect()
}

/// Syntax-highlight lines with delta, as unchanged lines of a diff of the
/// file, so they share Show's theme.
fn highlight(path: &str, lines: &[PorcelainLine]) -> Option<Vec<Vec<Span<'static>>>> {
    // Escape sequences in the file would be indistinguishable from delta's.
    if !git::delta_enabled() || lines.iter().any(|line| line.code.contains(&0x1b)) {
        return None;
    }
    let mut diff = format!(
        "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1,{0} +1,{0} @@\n",
        lines.len()
    );
    for line in lines {
        diff.push(' ');
        diff.push_str(&String::from_utf8_lossy(&line.code));
        diff.push('\n');
    }
    let output = git::run_delta(diff.as_bytes())?;
    let highlighted: Vec<_> = output
        .lines()
        .skip(4)
        .map(|line| {
            let mut spans = crate::ansi::parse_line(line).spans;
            // Drop the column that marks an unchanged line.
            if let Some(first) = spans.first_mut() {
                first.content = first.content.get(1..).unwrap_or_default().to_owned().into();
            }
            spans
        })
        .collect();
    (highlighted.len() == lines.len()).then_some(highlighted)
}

fn badge_width(collaborators: &Collaborators) -> usize {
    crate::log_format::coauthor_badge(collaborators)
        .iter()
        .map(Span::width)
        .sum()
}

/// Commit details, or blanks in their place, then the line itself. The Log
/// format's field toggles choose which details are shown.
/// Shortened and blank details stand for their full texts, which search
/// matches.
pub fn row(
    commit: &Commit,
    line: &BlameLine,
    details: bool,
    format: &LogFormat,
) -> crate::log_format::Row {
    let (mut spans, stand_ins) = gutter(commit, line, details, format, true);
    spans.extend(line.text(format));
    crate::log_format::Row {
        spans,
        stand_ins,
        links: Vec::new(),
        urls: Vec::new(),
        forks: Vec::new(),
    }
}

/// The attribution and line number before the source text.
pub(crate) fn gutter(
    commit: &Commit,
    line: &BlameLine,
    details: bool,
    format: &LogFormat,
    show_line_number: bool,
) -> (Vec<Span<'static>>, crate::ui::StandIns) {
    let file = &line.file;
    let mut spans = Vec::new();
    let mut stand_ins = crate::ui::StandIns::default();
    // Lines after a chunk's first leave its details blank, standing for them.
    let mut blank = 0;
    let mut hidden = Vec::new();
    if format.shows(Field::Hash) {
        if details {
            stand_ins.push(0..commit.short_hash.len(), commit.hash.clone());
            spans.push(Span::styled(
                pad(&commit.short_hash, file.hash_width),
                Style::default().fg(Color::Yellow),
            ));
        } else {
            blank += file.hash_width + 1;
            hidden.push(commit.hash.clone());
        }
    } else {
        stand_ins.push_undrawn(commit.hash.clone());
    }
    if format.shows(Field::Date) {
        if details {
            spans.push(Span::styled(
                pad(&commit.author_date, file.date_width),
                Style::default().fg(Color::Gray),
            ));
        } else {
            blank += file.date_width + 1;
            hidden.push(commit.author_date.clone());
        }
    }
    if format.shows(Field::Author) {
        // Uncommitted lines keep their placeholder whole.
        let label = if commit.kind == CommitKind::Revision {
            crate::log_format::author_label(&commit.author)
        } else {
            commit.author.as_str().into()
        };
        if details {
            let badge = crate::log_format::coauthor_badge(&commit.collaborators);
            let badge_width: usize = badge.iter().map(Span::width).sum();
            let cell = crate::log_format::AuthorCell::new(
                &commit.author,
                &label,
                file.author_width,
                badge_width,
            );
            let start: usize = spans.iter().map(|span: &Span| span.content.len()).sum();
            stand_ins.append(cell.stand_ins(start));
            spans.push(Span::styled(cell.text, Style::default().fg(Color::Cyan)));
            spans.extend(badge);
            spans.push(Span::raw(" ".repeat(cell.padding + 1)));
        } else {
            blank += file.author_width + 1;
            hidden.push(commit.author.clone());
            if label != commit.author {
                hidden.push(label.into_owned());
            }
        }
    }
    if blank > 0 {
        let start: usize = spans.iter().map(|span| span.content.len()).sum();
        for text in hidden {
            stand_ins.push(start..start + blank, text);
        }
        spans.push(Span::raw(" ".repeat(blank)));
    }
    if show_line_number {
        spans.push(Span::styled(
            format!("{:>width$} ", line.number, width = file.number_width),
            Style::default().fg(Color::DarkGray),
        ));
    }
    (spans, stand_ins)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::{App, History, Mode},
        git::tests::{git_command, succeed, trimmed, CurrentDirGuard, TestDirectory},
        input,
    };
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use std::fs;

    fn code(line: &BlameLine) -> String {
        line.code.iter().map(|span| span.content.as_ref()).collect()
    }

    fn git(args: &[&str]) {
        succeed(
            git_command(args)
                .env("GIT_AUTHOR_NAME", "Alice")
                .env("GIT_AUTHOR_EMAIL", "alice@example.com")
                .env("GIT_COMMITTER_NAME", "Alice")
                .env("GIT_COMMITTER_EMAIL", "alice@example.com"),
        );
    }

    #[test]
    fn slow_searches_for_a_history_offer_it() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["commit", "-qm", "base", "--allow-empty"]);
        let history = PathHistory {
            versions: vec![(Version::Worktree, b"new.txt".to_vec())],
            repository: None,
        };
        assert!(!history.exists());
        assert!(history.exists_within(Duration::ZERO));
    }

    #[test]
    fn blame_preserves_textconv_locale() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write(".gitattributes", "*.dat diff=locale\n").unwrap();
        fs::write("sample.dat", "raw\n").unwrap();
        git(&[
            "config",
            "diff.locale.textconv",
            r#"printf '%s\n' "$LC_ALL" <"#,
        ]);
        git(&["add", "."]);
        git(&[
            "commit",
            "-qm",
            "add file with locale-sensitive text conversion",
        ]);

        let original = std::env::var_os("LC_ALL");
        std::env::set_var("LC_ALL", "POSIX");
        let ordinary = load(&["HEAD".into(), "sample.dat".into()], None);
        let with_suffix = load(&["HEAD".into(), "sample.dat:1".into()], None);
        match original {
            Some(value) => std::env::set_var("LC_ALL", value),
            None => std::env::remove_var("LC_ALL"),
        }

        for result in [ordinary, with_suffix] {
            let (rows, _) = result.unwrap();
            assert_eq!(code(rows[0].blame().unwrap()), "POSIX");
        }
    }

    #[test]
    fn blame_opens_at_and_jumps_to_source_lines() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write(
            "source file.txt",
            format!("{}\nsecond\nthird\n", "long ".repeat(40)),
        )
        .unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);

        let mut app = load_app(&["HEAD".into(), "source file.txt:2".into()], None).unwrap();
        assert_eq!(app.selected, 1);
        assert_eq!(app.commits.len(), 3);

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(30, 6)).unwrap();
        let press = |app: &mut App, code| input::handle(Event::Key(KeyEvent::from(code)), app);
        let jump = |app: &mut App, value: char, finish| {
            press(app, KeyCode::Char(':'));
            press(app, KeyCode::Char(value));
            press(app, finish);
        };

        press(&mut app, KeyCode::Char('S'));
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        jump(&mut app, '1', KeyCode::Enter);
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        press(&mut app, KeyCode::Down);
        assert_eq!(app.blame_wrap.cursor, (0, 1));
        jump(&mut app, '1', KeyCode::Enter);
        assert_eq!(app.blame_wrap.cursor, (0, 0));
        jump(&mut app, '3', KeyCode::Esc);
        assert_eq!(app.selected, 0);
        jump(&mut app, '0', KeyCode::Enter);
        assert_eq!(app.selected, 0);
        assert_eq!(app.message(), Some("Enter a positive line number"));

        for field in crate::log_format::Field::ATTRIBUTION {
            app.log_format.toggle(field);
        }
        assert!(app.file_view());
        jump(&mut app, '9', KeyCode::Enter);
        assert_eq!(app.selected, 2);
        assert_eq!(app.message(), None);
    }

    #[cfg(unix)]
    #[test]
    fn blame_prefers_exact_colon_number_paths() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file:2", "first\nsecond\n").unwrap();
        fs::write("file", "other first\nother second\nother third\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);
        fs::remove_file("file:2").unwrap();

        let (rows, selected) = load(&["file:2".into()], None).unwrap();
        assert_eq!((rows.len(), selected), (3, 1));
        let (rows, selected) = load(&["HEAD".into(), "file:2".into()], None).unwrap();
        assert_eq!((rows.len(), selected), (2, 0));
        let (rows, selected) = load(&["HEAD".into(), "file:3".into()], None).unwrap();
        assert_eq!((rows.len(), selected), (3, 2));

        git(&["restore", "file:2"]);
        let (rows, selected) = load(&["^HEAD".into(), "file:2".into()], None).unwrap();
        assert_eq!((rows.len(), selected), (2, 0));
        let Err(error) = load(&["invalid-revision".into(), "file:0".into()], None) else {
            panic!("expected Git to reject the revision");
        };
        assert!(error.contains("bad revision"), "{error}");
        let (rows, selected) = load(&["file:2".into()], None).unwrap();
        assert_eq!((rows.len(), selected), (2, 0));
        let (rows, selected) = load(&["--".into(), "file:2".into()], None).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(selected, 0);
        let (_, selected) = load(&["-L2".into(), "--".into(), "file:2".into()], None).unwrap();
        assert_eq!(selected, 1);
    }

    #[cfg(unix)]
    #[test]
    fn blame_prefers_exact_colon_paths_with_revision_expressions() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file", "first\nsecond\nthird\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add base file"]);
        fs::write("file:2", "literal file\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add literal path"]);
        git(&["commit", "-qm", "advance HEAD", "--allow-empty"]);

        for revision in [
            "HEAD~2..HEAD~1",
            "HEAD~2...HEAD~1",
            "HEAD~1..",
            "HEAD~1^!",
            "HEAD^@",
            "HEAD~1^-",
        ] {
            let (rows, selected) = load(&[revision.into(), "file:2".into()], None).unwrap();
            assert_eq!(
                code(rows[selected].blame().unwrap()),
                "literal file",
                "{revision}"
            );
            assert_eq!(selected, 0, "{revision}");

            let (rows, selected) = load(&[revision.into(), "file:3".into()], None).unwrap();
            assert_eq!(code(rows[selected].blame().unwrap()), "third", "{revision}");
            assert_eq!(selected, 2, "{revision}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn working_tree_blame_prefers_exact_paths_after_normalization() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file", "other first\nother second\n").unwrap();
        fs::write("file:2", "literal file\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);

        let (rows, selected) = load(&["nonexistent/../file:2".into()], None).unwrap();
        assert_eq!(code(rows[selected].blame().unwrap()), "literal file");
        assert_eq!(selected, 0);
    }

    #[cfg(unix)]
    #[test]
    fn working_tree_blame_prefers_exact_paths_in_an_explicit_worktree() {
        // Isolate repository environment variables from concurrent tests.
        const CHILD: &str = "GLOG_TEST_BLAME_EXPLICIT_WORKTREE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let (rows, selected) = load(&["file:2".into()], None).unwrap();
            assert_eq!(code(rows[selected].blame().unwrap()), "literal file");
            let (rows, selected) = load(&["file:3".into()], None).unwrap();
            assert_eq!(code(rows[selected].blame().unwrap()), "third");
            return;
        }

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q", "work"]);
        std::env::set_current_dir("work").unwrap();
        fs::write("file:2", "literal file\n").unwrap();
        fs::write("file", "first\nsecond\nthird\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add files"]);

        fs::create_dir("../caller").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "blame::tests::working_tree_blame_prefers_exact_paths_in_an_explicit_worktree",
            ])
            .current_dir(directory.path().join("caller"))
            .env(CHILD, "1")
            .env("GIT_DIR", "../work/.git")
            .env("GIT_WORK_TREE", "../work")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains("1 passed"), "{stdout}");
    }

    #[cfg(unix)]
    #[test]
    fn blame_uses_line_suffix_when_exact_path_is_a_directory() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file", "first\nsecond\n").unwrap();
        fs::create_dir("file:2").unwrap();
        fs::write("file:2/child", "child\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);

        for args in [vec!["file:2".into()], vec!["HEAD".into(), "file:2".into()]] {
            let (rows, selected) = load(&args, None).unwrap();
            assert_eq!(selected, 1);
            assert_eq!(code(rows[selected].blame().unwrap()), "second");
        }
    }

    #[cfg(unix)]
    #[test]
    fn blame_uses_line_suffix_when_a_directory_replaces_a_tracked_path() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("notes", "first\nsecond\n").unwrap();
        fs::write("notes:2", "literal\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add files"]);
        fs::remove_file("notes:2").unwrap();
        fs::create_dir("notes:2").unwrap();

        let (rows, selected) = load(&["notes:2".into()], None).unwrap();
        assert_eq!(selected, 1);
        assert_eq!(code(rows[selected].blame().unwrap()), "second");
    }

    #[cfg(unix)]
    #[test]
    fn historical_blame_prefers_exact_absolute_paths_with_parent_components() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::create_dir("sub").unwrap();
        fs::write("file:2", "first\nsecond\n").unwrap();
        fs::write("file", "other first\nother second\nother third\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);

        let path = crate::git::repository_root().unwrap().join("sub/../file:2");
        let (rows, selected) = load(&["HEAD".into(), path.to_str().unwrap().into()], None).unwrap();
        assert_eq!((rows.len(), selected), (2, 0));
    }

    #[cfg(unix)]
    #[test]
    fn historical_blame_prefers_exact_colon_paths_in_bare_repositories() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q", "work"]);
        std::env::set_current_dir("work").unwrap();
        fs::write("file:2", "exact\n").unwrap();
        fs::write("file", "first\nsecond\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);
        git(&["clone", "--bare", "-q", ".", "../bare.git"]);
        std::env::set_current_dir("../bare.git").unwrap();

        let (rows, selected) = load(&["HEAD".into(), "file:2".into()], None).unwrap();
        assert_eq!((rows.len(), selected), (1, 0));
        assert_eq!(code(rows[0].blame().unwrap()), "exact");
    }

    #[cfg(unix)]
    #[test]
    fn historical_blame_prefers_exact_colon_paths_through_repository_symlinks() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q", "work"]);
        std::env::set_current_dir("work").unwrap();
        fs::write("file:2", "exact\n").unwrap();
        fs::write("file", "first\nsecond\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);
        fs::remove_file("file:2").unwrap();

        let root = crate::git::repository_root().unwrap();
        let alias = root.parent().unwrap().join("alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        let path = alias.join("file:2");
        let (rows, selected) = load(&["HEAD".into(), path.to_str().unwrap().into()], None).unwrap();
        assert_eq!((rows.len(), selected), (1, 0));
        assert_eq!(code(rows[0].blame().unwrap()), "exact");
    }

    #[test]
    fn file_line_numbers_toggle_without_changing_attribution_or_selection() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file.txt", "first\n    indented();\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);
        let mut app = load_app(&["file.txt".into()], None).unwrap();
        let press = |app: &mut App, code| input::handle(Event::Key(KeyEvent::from(code)), app);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 6)).unwrap();
        let render = |terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
                      app: &mut App| {
            terminal.draw(|frame| crate::ui::draw(frame, app)).unwrap();
            assert_eq!(app.selected, 1);
            let buffer = terminal.backend().buffer();
            (0..buffer.area.width)
                .map(|x| buffer[(x, app.log_row_origin + 1)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        };
        press(&mut app, KeyCode::Down);
        let with_attribution = render(&mut terminal, &mut app);
        let attribution = with_attribution.strip_suffix("2     indented();").unwrap();
        assert!(!attribution.is_empty());
        press(&mut app, KeyCode::Char('L'));
        assert_eq!(
            render(&mut terminal, &mut app),
            format!("{attribution}    indented();")
        );
        press(&mut app, KeyCode::Char('B'));

        for _ in 0..2 {
            assert_eq!(render(&mut terminal, &mut app), "    indented();");
            press(&mut app, KeyCode::Char('L'));
            assert_eq!(render(&mut terminal, &mut app), "2     indented();");
            press(&mut app, KeyCode::Char('L'));
            press(&mut app, KeyCode::Char('S'));
        }
    }

    #[test]
    fn blame_pans_and_walks_wrapped_rows_of_the_same_source_line() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file.txt", format!("{}needle\nend\n", "abcdefgh".repeat(8))).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);
        let mut app = load_app(&["file.txt".into()], None).unwrap();
        let press = |app: &mut App, code| input::handle(Event::Key(KeyEvent::from(code)), app);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 5)).unwrap();
        let render = |terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
                      app: &mut App| {
            terminal.draw(|frame| crate::ui::draw(frame, app)).unwrap();
            (0..terminal.backend().buffer().area.width)
                .map(|x| terminal.backend().buffer()[(x, app.log_row_origin)].symbol())
                .collect::<String>()
        };

        let initial = render(&mut terminal, &mut app);
        press(&mut app, KeyCode::Right);
        let panned = render(&mut terminal, &mut app);
        let prefix = &initial[..initial.find("abcdefgh").unwrap()];
        assert!(prefix.contains(&app.commits[0].short_hash));
        assert!(prefix.contains("Alice"));
        assert!(prefix.ends_with("1 "));
        assert!(panned.strip_prefix(prefix).unwrap().starts_with("efgh"));
        press(&mut app, KeyCode::Left);
        assert_eq!(render(&mut terminal, &mut app), initial);

        app.search = Some("needle".into());
        app.next_match(false);
        let found = render(&mut terminal, &mut app);
        assert!(found.starts_with(prefix) && found.ends_with("needle"));

        for field in crate::log_format::Field::ATTRIBUTION {
            app.log_format.toggle(field);
        }
        assert!(render(&mut terminal, &mut app).starts_with("1 "));
        press(&mut app, KeyCode::Right);
        assert!(render(&mut terminal, &mut app).starts_with("1 "));
        for field in crate::log_format::Field::ATTRIBUTION {
            app.log_format.toggle(field);
        }

        terminal.backend_mut().resize(20, 5);
        press(&mut app, KeyCode::Char('S'));
        render(&mut terminal, &mut app);
        assert_eq!(app.visible_log_rows, [Some(0); 3]);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        render(&mut terminal, &mut app);
        assert_eq!(app.selected, 0);
        assert_eq!(app.blame_wrap.cursor, (0, 3));
        assert_eq!(app.visible_log_rows, [Some(0); 3]);
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 3)].bg, crate::ui::dark_gray_background());
        assert_eq!(buffer[(0, 2)].bg, ratatui::style::Color::Reset);

        app.next_match(false);
        render(&mut terminal, &mut app);
        assert!((1..4).any(|y| {
            let row: String = (0..20)
                .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                .collect();
            row.contains("needle")
        }));
        press(&mut app, KeyCode::End);
        render(&mut terminal, &mut app);
        assert_eq!(app.selected, 1);
        assert_eq!(app.visible_log_rows.last(), Some(&Some(1)));
        let top_gutter = app.visible_log_rows.iter().position(|row| row == &Some(1));
        let y = app.log_row_origin + top_gutter.unwrap() as u16;
        let row: String = (0..20)
            .map(|x| terminal.backend().buffer()[(x, y)].symbol())
            .collect();
        assert!(row.contains(&app.commits[1].short_hash), "{row:?}");
    }

    #[test]
    fn wrapped_blame_reveals_the_match_when_top_attribution_changes() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write(
            "file.txt",
            "first\nleft alpha beta gamma XYQ right delta epsilon\ny\nz\nlast\n",
        )
        .unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);
        let mut app = load_app(&["--date=short".into(), "file.txt".into()], None).unwrap();
        app.toggle_text_wrap();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(10, 7)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();

        app.search = Some("XYQ".into());
        input::handle(Event::Key(KeyEvent::from(KeyCode::Char('n'))), &mut app);
        assert_eq!(app.search_match, Some((crate::app::Mode::Log, 1)));
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();

        let buffer = terminal.backend().buffer();
        let rows = app.log_row_origin..app.log_row_origin + app.visible_log_rows.len() as u16;
        let text: Vec<String> = rows
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect();
        assert!(
            text.iter().any(|row| row.contains("XYQ")),
            "match is outside the viewport: {text:?}"
        );
    }

    #[test]
    fn wrapped_blame_keeps_the_cursor_visible_when_top_attribution_changes() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write(
            "file.txt",
            "first\nhello world\nthird\nfourth\nfifth\nsixth\n",
        )
        .unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);
        let mut app = load_app(&["--date=short".into(), "file.txt".into()], None).unwrap();
        app.toggle_text_wrap();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(10, 5)).unwrap();

        for step in 0..=11 {
            terminal
                .draw(|frame| crate::ui::draw(frame, &mut app))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let rows = app.log_row_origin..app.log_row_origin + app.visible_log_rows.len() as u16;
            assert!(
                rows.into_iter().any(|y| (0..buffer.area.width)
                    .any(|x| buffer[(x, y)].bg == crate::ui::dark_gray_background())),
                "cursor disappeared after {step} Down presses"
            );
            input::handle(Event::Key(KeyEvent::from(KeyCode::Down)), &mut app);
        }
    }

    #[test]
    fn wrapped_parent_blame_starts_at_the_top_of_its_line() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file.txt", format!("{}\n", "old ".repeat(30))).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "old"]);
        fs::write("file.txt", format!("{}\n", "new ".repeat(30))).unwrap();
        git(&["commit", "-qam", "new"]);
        let mut app = load_app(&["file.txt".into()], None).unwrap();
        app.toggle_text_wrap();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(20, 5)).unwrap();
        let press = |app: &mut App, code| input::handle(Event::Key(KeyEvent::from(code)), app);
        let first_row = |terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
                         app: &mut App| {
            terminal.draw(|frame| crate::ui::draw(frame, app)).unwrap();
            (0..terminal.backend().buffer().area.width)
                .map(|x| terminal.backend().buffer()[(x, app.log_row_origin)].symbol())
                .collect::<String>()
        };

        first_row(&mut terminal, &mut app);
        for _ in 0..4 {
            press(&mut app, KeyCode::Down);
            first_row(&mut terminal, &mut app);
        }
        assert!(!first_row(&mut terminal, &mut app).contains(&app.commits[0].short_hash));

        press(&mut app, KeyCode::Char('p'));
        let row = first_row(&mut terminal, &mut app);
        assert!(row.contains(&app.commits[0].short_hash), "{row:?}");
    }

    #[test]
    fn wrapped_blame_click_selects_the_rendered_source_line() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file.txt", "first\nhello world\nthird\nfourth\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);
        let mut app = load_app(&["--date=short".into(), "file.txt".into()], None).unwrap();
        app.selected = 1;
        app.log_offset = 1;
        app.center_selection = false;
        input::handle(Event::Key(KeyEvent::from(KeyCode::Char('S'))), &mut app);

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(10, 9)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let (row, column) = (app.log_row_origin..buffer.area.bottom())
            .find_map(|row| {
                let text: String = (0..buffer.area.width)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect();
                text.find("world").map(|column| (row, column as u16))
            })
            .expect("the second source line is visible");
        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        });
        input::handle(click.clone(), &mut app);
        assert_eq!(app.selected, 1);
        assert_eq!(app.mode, Mode::Log);
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert_eq!(
            terminal.backend().buffer()[(column, row)].bg,
            crate::ui::dark_gray_background()
        );
        input::handle(click, &mut app);
        assert_eq!(app.mode, Mode::Show);
    }

    #[test]
    fn search_finds_and_marks_shortened_authors() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file.txt", "first\nsecond\n").unwrap();
        git(&["add", "."]);
        succeed(
            git_command(&["commit", "-qm", "add"])
                .env("GIT_AUTHOR_NAME", "Margaret Hamilton")
                .env("GIT_AUTHOR_EMAIL", "margaret@example.com")
                .env("GIT_COMMITTER_NAME", "Margaret Hamilton")
                .env("GIT_COMMITTER_EMAIL", "margaret@example.com"),
        );
        let mut app = load_app(&["file.txt".into()], None).unwrap();
        app.selected = 1;
        app.search = Some("hamilton".into());
        app.next_match(false);
        assert_eq!(app.search_match, Some((Mode::Log, 0)));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 4)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let y = app.log_row_origin;
        let row: String = (0..60).map(|x| buffer[(x, y)].symbol()).collect();
        let x = row.find("Margaret H.").expect(&row) as u16;
        // The shortened name is marked whole, as its full text matches.
        assert_eq!(buffer[(x, y)].style(), buffer[(x + 10, y)].style());
        assert_ne!(buffer[(x, y)].bg, buffer[(x + 12, y)].bg);
        // A chunk's later lines stand for the details they leave blank, which
        // the top line shows when the chunk starts above the screen.
        app.next_match(false);
        assert_eq!(app.search_match, Some((Mode::Log, 1)));
    }

    #[test]
    fn search_finds_and_marks_cut_off_author_labels() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file.txt", "first\n").unwrap();
        git(&["add", "."]);
        // Even with initials, the label is too wide for Blame's column.
        let author = "Maximilianusvonhabsburg Ferdinand";
        succeed(
            git_command(&["commit", "-qm", "add"])
                .env("GIT_AUTHOR_NAME", author)
                .env("GIT_AUTHOR_EMAIL", "max@example.com")
                .env("GIT_COMMITTER_NAME", author)
                .env("GIT_COMMITTER_EMAIL", "max@example.com"),
        );
        let mut app = load_app(&["file.txt".into()], None).unwrap();
        app.search = Some("g f.".into());
        app.next_match(false);
        assert_eq!(app.search_match, Some((Mode::Log, 0)));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 4)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let y = app.log_row_origin;
        let row: String = (0..60).map(|x| buffer[(x, y)].symbol()).collect();
        assert!(!row.contains("g F."), "{row}");
        let x = row.find("Maximilianus").expect(&row) as u16;
        assert_eq!(buffer[(x, y)].bg, ratatui::style::Color::Yellow);
    }

    fn press(app: &mut App, key: KeyCode) {
        input::handle(Event::Key(KeyEvent::new(key, KeyModifiers::NONE)), app);
    }

    fn review_line(revision: &str, text: &str) -> App {
        select_line(crate::git::load_show_app(&[revision.into()]).unwrap(), text)
    }

    fn select_line(mut app: App, text: &str) -> App {
        while let Some(cursor) = app.show_rows.iter().position(|row| row.folded) {
            app.show_cursor = cursor;
            app.toggle_show_file();
        }
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| crate::ansi::plain(&row.text) == text)
            .unwrap_or_else(|| panic!("missing {text:?} in {}", app.show_text));
        app.show_offset = app.show_cursor.saturating_sub(2);
        app
    }

    #[test]
    fn review_blame_uses_patch_sides_and_returns_through_parent_history() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let original = (1..=25).map(|n| format!("line {n}\n")).collect::<String>();
        fs::write("old name.txt", &original).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "original"]);
        git(&["mv", "old name.txt", "new name.txt"]);
        let changed = original
            .replace("line 2\n", "inserted\nreplacement\n")
            .replace("line 22\n", "last replacement\n");
        fs::write("new name.txt", &changed).unwrap();
        git(&["commit", "-qam", "rename and change"]);
        fs::write("new name.txt", "a later committed version\n").unwrap();
        git(&["commit", "-qam", "later"]);
        fs::write("new name.txt", "uncommitted contents\n").unwrap();
        fs::create_dir("launch").unwrap();
        std::env::set_current_dir("launch").unwrap();

        for (patch_line, code_line, number, parent) in [
            ("+inserted", "inserted", 2, false),
            ("+replacement", "replacement", 3, false),
            (" line 3", "line 3", 4, false),
            ("-line 2", "line 2", 2, true),
            ("+last replacement", "last replacement", 23, false),
            ("-line 22", "line 22", 22, true),
        ] {
            let mut app = review_line("HEAD^", patch_line);
            app.watch = true;
            let (cursor, offset, text, hash) = (
                app.show_cursor,
                app.show_offset,
                app.show_text.clone(),
                app.commits[app.selected].hash.clone(),
            );
            press(&mut app, KeyCode::Char('F'));
            assert!(app.file_view(), "{patch_line}: {:?}", app.status);
            assert!(!app.log_format.shows(Field::Hash));
            let line = app.commits[app.selected].blame().unwrap();
            assert_eq!((code(line).as_str(), line.number), (code_line, number));
            press(
                &mut app,
                if parent {
                    KeyCode::Backspace
                } else {
                    KeyCode::Esc
                },
            );
            assert_eq!(app.mode, Mode::Show);
            assert_eq!((app.show_cursor, app.show_offset), (cursor, offset));

            press(&mut app, KeyCode::Char('B'));
            assert_eq!(app.status, None, "{patch_line}");
            assert_eq!(app.history, History::Blame);
            assert_eq!(app.mode, Mode::Log);
            assert!(!app.watch);
            assert_eq!(app.commits.len(), if parent { 25 } else { 26 });
            let line = app.commits[app.selected].blame().unwrap();
            assert_eq!(line.number, number);
            assert_eq!(code(line), code_line);
            assert_eq!(
                line.source_path,
                if parent {
                    b"old name.txt".to_vec()
                } else if patch_line.starts_with('+') {
                    b"new name.txt".to_vec()
                } else {
                    b"old name.txt".to_vec()
                }
            );

            if patch_line == "+replacement" {
                for back in [KeyCode::Backspace, KeyCode::Esc] {
                    press(&mut app, KeyCode::Char('p'));
                    assert_eq!(app.status, None);
                    assert_eq!(app.commits.len(), 25);
                    press(&mut app, back);
                    assert_eq!(app.history, History::Blame);
                    assert_eq!(
                        code(app.commits[app.selected].blame().unwrap()),
                        "replacement"
                    );
                }
                // Backspace in a parent blame's Show steps back through it, too.
                press(&mut app, KeyCode::Char('p'));
                press(&mut app, KeyCode::Enter);
                assert_eq!(app.mode, Mode::Show);
                press(&mut app, KeyCode::Backspace);
                assert_eq!(app.history, History::Blame);
                assert_eq!(app.mode, Mode::Log);
                assert_eq!(
                    code(app.commits[app.selected].blame().unwrap()),
                    "replacement"
                );
            }
            press(&mut app, KeyCode::Backspace);
            assert_eq!(app.mode, Mode::Show);
            assert_eq!(app.history, History::Log);
            assert_eq!(app.show_cursor, cursor);
            assert_eq!(app.show_offset, offset);
            assert_eq!(app.show_text, text);
            assert_eq!(app.commits[app.selected].hash, hash);
            assert!(app.watch);
            app.switch_mode();
            app.switch_mode();
            assert_eq!(app.show_cursor, cursor);
            assert_eq!(app.show_offset, offset);
            // Escape also restores the review, including when glog was
            // launched with Escape configured to exit to the calling tool.
            app.exit_on_esc = parent;
            press(&mut app, KeyCode::Char('B'));
            press(&mut app, KeyCode::Esc);
            assert_eq!(app.mode, Mode::Show);
            assert_eq!(app.show_cursor, cursor);
            assert_eq!(app.show_offset, offset);
            assert_eq!(app.show_text, text);
            assert!(!app.quit);
        }

        // An unsuccessful jump keeps the review and its return path intact.
        let mut app = review_line("HEAD^", "+replacement");
        app.show_cursor = 0;
        let text = app.show_text.clone();
        press(&mut app, KeyCode::Char('B'));
        assert_eq!(app.mode, Mode::Show);
        assert_eq!(app.show_text, text);
        assert!(!app.has_reference_back());
        assert_eq!(app.status.as_deref(), Some("No file selected"));
    }

    #[test]
    fn uncommitted_blame_follows_the_head_and_line_of_the_displayed_snapshot() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file.txt", "first\noriginal\nlast\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        let head = trimmed(succeed(&mut git_command(&["rev-parse", "HEAD"])));

        fs::write("file.txt", "inserted\nfirst\nstaged\nlast\n").unwrap();
        git(&["add", "."]);
        let mut staged = select_line(
            crate::git::load_diff_app(&["--cached".into()]).unwrap(),
            "+staged",
        );
        press(&mut staged, KeyCode::Char('B'));

        fs::write("file.txt", "first\nworktree\nlast\nextra\n").unwrap();
        let mut worktree = load_app(&["file.txt".into()], None).unwrap();
        worktree.selected = 1;

        // Moving HEAD and replacing the index and working tree must leave both
        // the parent revision and the displayed line mappings intact.
        fs::write("file.txt", "different\n").unwrap();
        git(&["commit", "-qam", "later"]);
        for (mut app, changed) in [(staged, "staged"), (worktree, "worktree")] {
            let selected = app.selected;
            assert_eq!(code(app.commits[selected].blame().unwrap()), changed);
            press(&mut app, KeyCode::Char('p'));
            assert_eq!(app.status, None);
            let commit = &app.commits[app.selected];
            assert_eq!(commit.hash, head);
            assert_eq!(code(commit.blame().unwrap()), "original");
            press(&mut app, KeyCode::Backspace);
            assert_eq!(app.selected, selected);
            assert_eq!(code(app.commits[selected].blame().unwrap()), changed);
        }

        fs::write("new.txt", "new\n").unwrap();
        git(&["add", "new.txt"]);
        let mut new_file = load_app(&["new.txt".into()], None).unwrap();
        press(&mut new_file, KeyCode::Char('p'));
        assert_eq!(
            new_file.status.as_deref(),
            Some("No earlier version of this file at HEAD")
        );
        assert!(!new_file.has_blame_back());
    }

    #[test]
    fn uncommitted_blame_maps_lines_when_diff_omits_the_patch() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write(".gitattributes", "binary.txt -diff\n").unwrap();
        for path in ["binary.txt", "assumed.txt"] {
            fs::write(path, "first\noriginal\nlast\n").unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        git(&["update-index", "--assume-unchanged", "assumed.txt"]);

        let mut mapped = Vec::new();
        for path in ["binary.txt", "assumed.txt"] {
            fs::write(path, "inserted\nfirst\nchanged\nlast\n").unwrap();
            let mut app = load_app(&[path.into()], None).unwrap();
            app.selected = 2;
            assert_eq!(code(app.commits[app.selected].blame().unwrap()), "changed");
            press(&mut app, KeyCode::Char('p'));
            assert_eq!(app.status, None);
            mapped.push(code(app.commits[app.selected].blame().unwrap()));
        }
        assert_eq!(mapped, ["original", "original"]);
    }

    #[test]
    fn review_blame_opens_both_sides_of_uncommitted_and_stashed_patches() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file.txt", "a\nb\nc\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        fs::write("file.txt", "a\nB\nc\n").unwrap();
        git(&["commit", "-qam", "change"]);
        fs::write("file.txt", "a\nB\nstaged\n").unwrap();
        git(&["add", "."]);
        fs::write("file.txt", "a\nB\nworktree\n").unwrap();

        let check = |app: App, text: &str, label: &str, committed: bool| {
            let mut app = select_line(app, text);
            press(&mut app, KeyCode::Char('B'));
            assert_eq!(app.status, None, "{label} {text}");
            assert_eq!(app.context, format!("blame {label}file.txt"), "{text}");
            let commit = &app.commits[app.selected];
            assert_eq!(code(commit.blame().unwrap()), &text[1..], "{label}");
            assert_eq!(commit.kind == CommitKind::Revision, committed, "{text}");
        };
        let diff = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(|arg| arg.to_string()).collect();
            crate::git::load_diff_app(&args).unwrap()
        };
        let short = |revision: &str| {
            trimmed(succeed(&mut git_command(&[
                "rev-parse",
                "--short=7",
                revision,
            ])))
        };
        let (base, head) = (short("HEAD^"), short("HEAD"));
        check(diff(&["--cached"]), "-c", &format!("{head} -- "), true);
        check(diff(&["--cached"]), "+staged", "index -- ", false);
        check(diff(&[]), "-staged", "index -- ", false);
        check(diff(&[]), "+worktree", "", false);
        check(diff(&["HEAD^"]), "-b", &format!("{base} -- "), true);
        check(diff(&["HEAD^"]), "+worktree", "", false);
        check(diff(&["--cached", "HEAD^"]), "+staged", "index -- ", false);
        check(diff(&["HEAD^", "HEAD"]), "-b", &format!("{base} -- "), true);
        check(diff(&["HEAD^...HEAD"]), "+B", &format!("{head} -- "), true);

        // Blame reads the revisions the patch showed, even after refs move.
        let staged = select_line(diff(&["--cached"]), "-c");
        let comparison = select_line(diff(&["HEAD"]), "-c");
        git(&["commit", "-qm", "move HEAD"]);
        for (mut app, label) in [(staged, "--cached"), (comparison, "HEAD")] {
            press(&mut app, KeyCode::Char('B'));
            assert_eq!(app.status, None, "{label}");
            assert_eq!(app.context, format!("blame {head} -- file.txt"), "{label}");
            assert_eq!(code(app.commits[app.selected].blame().unwrap()), "c");
        }
        git(&["reset", "-q", "--soft", "HEAD^"]);

        // Git cannot blame a path it does not track.
        fs::write("new.txt", "x\nuntracked\n").unwrap();
        let mut app = select_line(diff(&[]), "+untracked");
        press(&mut app, KeyCode::Char('B'));
        assert_eq!(app.status, None);
        assert_eq!(app.context, "blame new.txt");
        assert_eq!(app.selected, 1);
        let commit = &app.commits[app.selected];
        assert_eq!(code(commit.blame().unwrap()), "untracked");
        assert_eq!(commit.kind, CommitKind::WorkingTree);
        fs::remove_file("new.txt").unwrap();

        git(&["stash", "-q"]);
        let stash = short("stash");
        let mut app = crate::stash::load_app(&[]).unwrap();
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.mode, Mode::Show);
        check(app, "-staged", &format!("{stash}^2 -- "), true);
    }

    fn edit(app: &mut App) -> std::process::Command {
        let previous_visual = std::env::var_os("VISUAL");
        std::env::set_var("VISUAL", "code");
        press(app, KeyCode::Char('e'));
        match previous_visual {
            Some(value) => std::env::set_var("VISUAL", value),
            None => std::env::remove_var("VISUAL"),
        }
        app.pending_editor
            .take()
            .unwrap_or_else(|| panic!("{:?}", app.status))
    }

    #[test]
    fn index_blame_editor_keeps_the_displayed_snapshot_after_restaging() {
        for unborn in [false, true] {
            let directory = TestDirectory::new();
            let _cwd = CurrentDirGuard::enter(directory.path());
            git(&["init", "-q"]);
            let path = "file space.txt";
            fs::write(path, "before\nneedle\nafter\n").unwrap();
            git(&["add", "."]);
            if !unborn {
                git(&["commit", "-qm", "initial"]);
            }
            let repository = git::Repository::main().unwrap();
            let mut app = load_version(Version::Index, path.as_bytes(), repository, 2).unwrap();
            fs::write(path, "inserted\nbefore\nneedle\nafter\n").unwrap();
            git(&["add", "."]);
            let command = edit(&mut app);
            let mut expected = git::repository_root().unwrap().join(path).into_os_string();
            expected.push(":3:1");
            assert!(
                command.get_args().any(|arg| arg == expected),
                "unborn={unborn}: {command:?}"
            );
            // Blame loaded after restaging is of the displayed snapshot, too.
            press(&mut app, KeyCode::Char('x'));
            assert!(app.log_format.shows(Field::Hash), "{:?}", app.status);
            assert_eq!(app.commits.len(), 3);
            assert_eq!(code(app.commits[1].blame().unwrap()), "needle");
            assert_eq!(
                edit(&mut app).get_args().collect::<Vec<_>>(),
                command.get_args().collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn blame_and_file_editor_keys_share_snapshot_line_mapping() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::create_dir("nested").unwrap();
        fs::write("old name.txt", "before\nneedle\nafter\ntail\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        git(&["mv", "old name.txt", "nested/new name.txt"]);
        git(&["commit", "-qm", "rename"]);
        let head = trimmed(succeed(&mut git_command(&["rev-parse", "HEAD"])));
        std::env::set_current_dir("nested").unwrap();
        let mut blamed = load_app(&["HEAD".into(), "new name.txt".into()], None).unwrap();
        assert_eq!(
            blamed.commits[1].blame().unwrap().source_path,
            b"old name.txt"
        );
        let mut file = load_file(head, "./new name.txt").unwrap();
        fs::write("new name.txt", "inserted\nbefore\nneedle\nafter\ntail\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "advance ref"]);
        fs::write(
            "new name.txt",
            "local\ninserted\nbefore\nneedle\nafter\ntail\n",
        )
        .unwrap();
        for app in [&mut blamed, &mut file] {
            app.selected = 1;
            let pending = app.pending_blame.is_some();
            let command = edit(app);
            let mut expected = git::repository_root()
                .unwrap()
                .join("nested/new name.txt")
                .into_os_string();
            expected.push(":4:1");
            assert!(command.get_args().any(|arg| arg == expected), "{command:?}");
            assert_eq!(app.mode, Mode::Log);
            assert_eq!(app.pending_blame.is_some(), pending);
        }
        // The same line in working-tree blame needs no historical translation.
        let mut working = load_app(&["new name.txt".into()], None).unwrap();
        working.selected = 3;
        assert_eq!(
            edit(&mut working).get_args().collect::<Vec<_>>(),
            edit(&mut blamed).get_args().collect::<Vec<_>>()
        );
        let absolute = git::repository_root().unwrap().join("nested/new name.txt");
        let mut absolute_view =
            load_app(&["HEAD".into(), absolute.to_str().unwrap().into()], None).unwrap();
        absolute_view.selected = 2;
        assert_eq!(
            edit(&mut absolute_view).get_args().collect::<Vec<_>>(),
            edit(&mut blamed).get_args().collect::<Vec<_>>()
        );
        // Index blame must map staged positions, including uncommitted lines.
        fs::write(
            "new name.txt",
            "staged\ninserted\nbefore\nneedle\nafter\ntail\n",
        )
        .unwrap();
        git(&["add", "."]);
        fs::write(
            "new name.txt",
            "local\nstaged\ninserted\nbefore\nneedle\nafter\ntail\n",
        )
        .unwrap();
        let repository = git::Repository::main().unwrap();
        let mut staged =
            load_version(Version::Index, b"nested/new name.txt", repository, 1).unwrap();
        let mut expected = git::repository_root()
            .unwrap()
            .join("nested/new name.txt")
            .into_os_string();
        expected.push(":2:1");
        assert!(edit(&mut staged).get_args().any(|arg| arg == expected));
    }

    #[test]
    fn file_editor_skips_textconv_positions_and_refuses_bare_files() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("config", "header\nneedle\n").unwrap();
        fs::write(".gitattributes", "config diff=readable\n").unwrap();
        git(&["config", "diff.readable.textconv", "sed '1d'"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        let head = trimmed(succeed(&mut git_command(&["rev-parse", "HEAD"])));
        for mut app in [
            load_app(&["config".into()], None).unwrap(),
            load_file(head.clone(), "config").unwrap(),
        ] {
            let command = edit(&mut app);
            assert_eq!(
                command.get_args().collect::<Vec<_>>(),
                [git::repository_root().unwrap().join("config").as_os_str()]
            );
        }
        git(&["clone", "--bare", "-q", ".", "bare.git"]);
        std::env::set_current_dir("bare.git").unwrap();
        for mut app in [
            load_app(&["HEAD".into(), "config".into()], None).unwrap(),
            load_file(head, "config").unwrap(),
        ] {
            press(&mut app, KeyCode::Char('e'));
            assert!(app.pending_editor.is_none());
            assert!(app.status.is_some());
        }
    }

    #[test]
    fn bare_blame_show_does_not_edit_repository_files() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q", "work"]);
        fs::write("work/config", "line\n").unwrap();
        git(&["-C", "work", "add", "."]);
        git(&["-C", "work", "commit", "-qm", "add config"]);
        git(&["clone", "--bare", "-q", "work", "bare.git"]);
        std::env::set_current_dir("bare.git").unwrap();

        let mut app = load_app(&["HEAD".into(), "config".into()], None).unwrap();
        press(&mut app, KeyCode::Enter);
        let mut app = select_line(app, "+line");
        app.request_editor();
        // The Git directory's own config is no working tree file.
        assert!(app.pending_editor.is_none());
        assert!(app.status.is_some());
    }

    #[test]
    fn review_blame_opens_uncommitted_patches_before_the_first_commit() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file.txt", "a\nstaged\n").unwrap();
        git(&["add", "."]);
        fs::write("file.txt", "a\nworktree\n").unwrap();

        for (args, text, title) in [
            (&["--cached"][..], "+staged", "blame index -- file.txt"),
            (&[], "-staged", "blame index -- file.txt"),
            (&[], "+worktree", "blame file.txt"),
        ] {
            let args: Vec<_> = args.iter().map(|arg| arg.to_string()).collect();
            let mut app = select_line(crate::git::load_diff_app(&args).unwrap(), text);
            press(&mut app, KeyCode::Char('B'));
            assert_eq!(app.status, None, "{title} {text}");
            assert_eq!(app.context, title);
            assert_eq!(app.selected, 1);
            let commit = &app.commits[app.selected];
            assert_eq!(code(commit.blame().unwrap()), &text[1..]);
            assert_eq!(commit.author, UNCOMMITTED_AUTHOR);
        }
    }

    #[test]
    fn review_blame_converts_the_working_tree_before_the_first_commit() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write(".git/info/attributes", "*.txt diff=readable\n").unwrap();
        git(&["config", "diff.readable.textconv", "sed '1d'"]);
        fs::write("file.txt", "header\na\nstaged\n").unwrap();
        git(&["add", "."]);
        fs::write("file.txt", "header\na\nworktree\n").unwrap();

        let mut app = select_line(crate::git::load_diff_app(&[]).unwrap(), "+worktree");
        press(&mut app, KeyCode::Char('B'));
        assert_eq!(app.status, None);
        assert_eq!(app.context, "blame file.txt");
        // The patch numbers lines in the converted text.
        assert_eq!(app.selected, 1);
        assert_eq!(code(app.commits[1].blame().unwrap()), "worktree");
    }

    #[cfg(unix)]
    #[test]
    fn review_blame_reads_an_untracked_symlink_as_its_target_path() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file.txt", "a\nb\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);
        std::os::unix::fs::symlink("file.txt", "link").unwrap();

        let mut app = select_line(crate::git::load_diff_app(&[]).unwrap(), "+file.txt");
        press(&mut app, KeyCode::Char('B'));
        assert_eq!(app.status, None);
        assert_eq!(app.context, "blame link");
        assert_eq!(code(app.commits[app.selected].blame().unwrap()), "file.txt");
    }

    #[test]
    fn review_blame_opens_deleted_file_from_its_hunk_header() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file.txt", "a\nb\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);
        git(&["rm", "-q", "file.txt"]);
        git(&["commit", "-qm", "delete"]);

        let mut app = review_line("HEAD", "@@ -1,2 +0,0 @@");
        press(&mut app, KeyCode::Char('B'));
        assert_eq!(app.status, None);
        assert_eq!(app.history, History::Blame);
        assert_eq!(code(app.commits[app.selected].blame().unwrap()), "a");
    }

    #[test]
    fn collapsed_file_opens_and_blames_at_its_first_change() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let original = (1..=25).map(|n| format!("line {n}\n")).collect::<String>();
        fs::write("file.txt", &original).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "original"]);
        fs::write("file.txt", original.replace("line 10\n", "changed\n")).unwrap();
        git(&["commit", "-qam", "change"]);

        let mut app = crate::git::load_show_app(&["HEAD".into()]).unwrap();
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.file.is_some())
            .unwrap();
        if !app.show_rows[app.show_cursor].folded {
            app.toggle_show_file();
        }
        assert!(app.show_rows[app.show_cursor].folded);
        for key in ['F', 'B'] {
            press(&mut app, KeyCode::Char(key));
            assert_eq!(app.status, None, "{key}");
            let line = app.commits[app.selected].blame().unwrap();
            assert_eq!((code(line).as_str(), line.number), ("changed", 10), "{key}");
            press(&mut app, KeyCode::Esc);
            assert_eq!(app.mode, Mode::Show);
        }
    }

    #[test]
    fn review_blame_uses_recorded_submodule_revisions_and_repository() {
        use crate::git::tests::git as output;
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["init", "-q", "module space"]);
        fs::write("module space/file.txt", "before\n").unwrap();
        git(&["-C", "module space", "add", "."]);
        git(&["-C", "module space", "commit", "-qm", "original module"]);
        let old = output(&["-C", "module space", "rev-parse", "HEAD"]);
        fs::write(
            ".gitmodules",
            "[submodule \"module space\"]\n\tpath = module space\n\turl = ./unused\n",
        )
        .unwrap();
        git(&["add", ".gitmodules", "module space"]);
        git(&["commit", "-qm", "add module"]);
        git(&["submodule", "absorbgitdirs"]);
        // The recorded old revision is not the new revision's parent.
        for (contents, message) in [
            ("intermediate\n", "intermediate module"),
            ("after\n", "updated module"),
        ] {
            fs::write("module space/file.txt", contents).unwrap();
            git(&["-C", "module space", "commit", "-qam", message]);
        }
        let new = output(&["-C", "module space", "rev-parse", "HEAD"]);
        git(&["add", "module space"]);
        git(&["commit", "-qm", "update module"]);
        git(&["-C", "module space", "checkout", "-q", old.trim()]);
        fs::write("module space/file.txt", "uncommitted contents\n").unwrap();
        fs::create_dir("launch").unwrap();
        std::env::set_current_dir("launch").unwrap();

        for (patch_line, expected, hash, subject) in [
            ("+after", "after", new.trim(), "updated module"),
            ("-before", "before", old.trim(), "original module"),
        ] {
            let mut app = crate::git::load_show_app(&["HEAD".into()]).unwrap();
            while let Some(cursor) = app.show_rows.iter().position(|row| row.folded) {
                app.show_cursor = cursor;
                app.toggle_show_file();
            }
            app.show_cursor = app
                .show_rows
                .iter()
                .position(|row| crate::ansi::plain(&row.text).trim_start() == patch_line)
                .unwrap();
            let cursor = app.show_cursor;
            let text = app.show_text.clone();
            press(&mut app, KeyCode::Char('B'));
            assert_eq!(app.status, None, "{patch_line}");
            assert_eq!(app.history, History::Blame);
            let line = app.commits[app.selected].blame().unwrap();
            assert_eq!(code(line), expected);
            assert_eq!(line.number, 1);
            assert_eq!(app.commits[app.selected].hash, hash);
            assert_eq!(line.source_path, b"file.txt");
            // Opening the blamed commit must query the module, too.
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.status, None);
            assert!(app.show_text.contains(subject), "{}", app.show_text);
            while let Some(cursor) = app.show_rows.iter().position(|row| row.folded) {
                app.show_cursor = cursor;
                app.toggle_show_file();
            }
            app.show_cursor = app
                .show_rows
                .iter()
                .position(|row| crate::ansi::plain(&row.text) == format!("+{expected}"))
                .unwrap_or_else(|| panic!("missing {expected} in {:?}", app.show_rows));
            press(&mut app, KeyCode::Char('B'));
            assert_eq!(app.status, None);
            assert_eq!(code(app.commits[app.selected].blame().unwrap()), expected);
            press(&mut app, KeyCode::Backspace);
            press(&mut app, KeyCode::Esc);
            if patch_line == "+after" {
                press(&mut app, KeyCode::Char('p'));
                assert_eq!(app.status, None);
                assert_eq!(
                    code(app.commits[app.selected].blame().unwrap()),
                    "intermediate"
                );
                press(&mut app, KeyCode::Backspace);
                assert_eq!(code(app.commits[app.selected].blame().unwrap()), "after");
            }
            press(&mut app, KeyCode::Backspace);
            assert_eq!(app.mode, Mode::Show);
            assert_eq!(app.show_cursor, cursor);
            assert_eq!(app.show_text, text);
        }
    }

    fn module_review(textconv: bool) -> (App, String, String) {
        use crate::git::tests::git as output;
        git(&["init", "-q"]);
        git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/example/parent.git",
        ]);
        git(&["init", "-q", "module"]);
        git(&[
            "-C",
            "module",
            "remote",
            "add",
            "origin",
            "https://github.com/example/module.git",
        ]);
        if textconv {
            fs::write("module/.gitattributes", "file.txt diff=readable\n").unwrap();
            git(&[
                "-C",
                "module",
                "config",
                "diff.readable.textconv",
                "sed '1d'",
            ]);
        }
        fs::write("module/file.txt", "header\nfirst\nbefore\nlast\n").unwrap();
        git(&["-C", "module", "add", "."]);
        git(&["-C", "module", "commit", "-qm", "original module"]);
        let old = output(&["-C", "module", "rev-parse", "HEAD"])
            .trim()
            .to_owned();
        fs::write(
            ".gitmodules",
            "[submodule \"module\"]\n\tpath = module\n\turl = ./unused\n",
        )
        .unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add module"]);
        git(&["submodule", "absorbgitdirs"]);
        fs::write("module/file.txt", "header\nfirst\nafter\nlast\n").unwrap();
        git(&[
            "-C",
            "module",
            "commit",
            "-qam",
            &format!("updated module\n\nSee {old} and #42"),
        ]);
        let new = output(&["-C", "module", "rev-parse", "HEAD"])
            .trim()
            .to_owned();
        git(&["add", "module"]);
        git(&["commit", "-qm", "update module"]);
        (review_line("HEAD", "  +after"), old, new)
    }

    #[test]
    fn submodule_blame_show_previews_images_in_their_own_repository() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        module_review(false);
        fs::write("module/file.txt", "header\nfirst\nnewer\nlast\n").unwrap();
        let image = image::RgbaImage::from_pixel(1, 1, image::Rgba([255, 0, 0, 255]));
        image.save("module/picture.png").unwrap();
        git(&["-C", "module", "add", "."]);
        git(&["-C", "module", "commit", "-qm", "change text and add image"]);
        image::RgbaImage::from_pixel(1, 1, image::Rgba([0, 0, 255, 255]))
            .save("parent.png")
            .unwrap();
        git(&["add", "module", "parent.png"]);
        git(&["commit", "-qm", "update module and add parent image"]);

        let mut app = review_line("HEAD", "  +newer");
        // Enable previews without depending on the terminal running the test.
        app.images.enabled = true;
        app.images.root = directory.path().to_owned();
        app.toggle_show_stat();
        app.toggle_show_stat();
        press(&mut app, KeyCode::Char('B'));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.status, None);
        while let Some(cursor) = app.show_rows.iter().position(|row| row.folded) {
            app.show_cursor = cursor;
            app.toggle_show_file();
        }
        let preview = app
            .show_rows
            .iter()
            .find_map(|row| row.preview.as_ref())
            .expect("submodule image preview");
        let crate::images::Source::Blob(root, oid) = &preview.source else {
            panic!("historical preview must use a recorded blob");
        };
        assert_eq!(
            root.canonicalize().unwrap(),
            directory.path().join("module").canonicalize().unwrap()
        );
        let output = crate::git::read_command_in(root)
            .args(["cat-file", "blob", oid])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, fs::read("module/picture.png").unwrap());

        // Returning to the superproject must also restore its image lookup.
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.mode, Mode::Show);
        while let Some(cursor) = app.show_rows.iter().position(|row| row.folded) {
            app.show_cursor = cursor;
            app.toggle_show_file();
        }
        let parent = app
            .show_rows
            .iter()
            .filter_map(|row| row.preview.as_ref())
            .find(|preview| {
                matches!(&preview.source, crate::images::Source::Blob(root, _) if root.canonicalize().unwrap() == directory.path().canonicalize().unwrap())
            });
        assert!(parent.is_some(), "parent image preview after returning");
    }

    #[test]
    fn submodule_patch_blame_keeps_raw_lines_with_textconv() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        let (mut app, _, _) = module_review(true);
        for (patch_line, expected) in [
            ("+after", "after"),
            ("-before", "before"),
            (" header", "header"),
        ] {
            app.show_cursor = app
                .show_rows
                .iter()
                .position(|row| crate::ansi::plain(&row.text) == format!("  {patch_line}"))
                .unwrap();
            press(&mut app, KeyCode::Char('B'));
            assert_eq!(app.status, None);
            assert_eq!(app.commits.len(), 4);
            assert_eq!(code(app.commits[app.selected].blame().unwrap()), expected);
            if expected == "after" {
                press(&mut app, KeyCode::Char('p'));
                assert_eq!(app.status, None);
                assert_eq!(app.commits.len(), 4);
                assert_eq!(code(app.commits[app.selected].blame().unwrap()), "before");
                press(&mut app, KeyCode::Backspace);
            }
            press(&mut app, KeyCode::Backspace);
            assert_eq!(app.mode, Mode::Show);
        }
    }

    #[test]
    fn submodule_blame_links_keep_repository_through_history_and_return() {
        use crate::commit_links::Target;
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        let (mut app, old, new) = module_review(false);
        let review = app.show_text.clone();
        press(&mut app, KeyCode::Char('B'));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.status, None);
        let commit = Target::Commit(old.clone());
        assert!(app
            .show_links
            .values()
            .flatten()
            .any(|link| link.target == commit));
        app.follow_link(&commit);
        assert_eq!(app.status, None);
        assert!(app.show_text.contains("original module"));
        // Loading the followed commit's deferred history also stays in the module.
        app.switch_mode();
        assert_eq!(app.status, None);
        assert_eq!(app.commits.len(), 1);
        assert_eq!(app.commits[0].hash, old);
        app.reference_back();
        assert!(app.show_text.contains("updated module"));
        assert!(app
            .show_links
            .values()
            .flatten()
            .any(|link| link.target
                == Target::Url("https://github.com/example/module/issues/42".into())));
        app.follow_link(&Target::Range(format!("{old}..{new}")));
        assert_eq!(app.status, None);
        assert_eq!(app.commits.len(), 1);
        assert_eq!(app.commits[0].hash, new);
        app.switch_mode();
        assert_eq!(app.status, None);
        assert!(app.show_text.contains("updated module"));
        app.reference_back();
        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.mode, Mode::Show);
        assert_eq!(app.show_text, review);
    }

    #[test]
    fn submodule_blame_show_refreshes_in_its_own_repository() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        let (mut app, _, _) = module_review(false);
        press(&mut app, KeyCode::Char('B'));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.status, None);
        // Moved decorations invalidate the cached text, so Show reloads it.
        let mut commits = app.commits.clone();
        commits[app.selected].decorations = "moved".into();
        app.replace_commits(commits);
        assert_eq!(app.status, None);
        assert!(app.show_text.contains("updated module"));
    }

    #[test]
    fn review_blame_opens_added_and_deleted_files_with_quoted_paths() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        // Non-ASCII names exercise Git's quoted paths while remaining valid
        // on Windows, where even fast-import rejects literal double quotes.
        let path = "quoted café.txt";
        git(&["config", "core.quotePath", "true"]);
        fs::write(path, "first\n\nlast").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "create"]);
        for (patch_line, expected, number) in [("+last", "last", 3), ("+", "", 2)] {
            let mut app = review_line("HEAD", patch_line);
            assert!(app.show_text.contains(r#"quoted caf\303\251.txt""#));
            press(&mut app, KeyCode::Char('B'));
            assert_eq!(app.status, None);
            let line = app.commits[app.selected].blame().unwrap();
            assert_eq!(code(line), expected);
            assert_eq!(line.number, number);
            assert_eq!(line.source_path, path.as_bytes());
        }
        git(&["rm", "-q", path]);
        git(&["commit", "-qm", "delete"]);
        for (patch_line, expected, number) in [("-last", "last", 3), ("-", "", 2)] {
            let mut app = review_line("HEAD", patch_line);
            assert!(app.show_text.contains(r#"quoted caf\303\251.txt""#));
            press(&mut app, KeyCode::Char('B'));
            assert_eq!(app.status, None);
            let line = app.commits[app.selected].blame().unwrap();
            assert_eq!(code(line), expected);
            assert_eq!(line.number, number);
            assert_eq!(line.source_path, path.as_bytes());
        }
        let mut app = review_line("HEAD", "\\ No newline at end of file");
        press(&mut app, KeyCode::Char('B'));
        assert_eq!(app.mode, Mode::Show);
        assert_eq!(
            app.status.as_deref(),
            Some("Select a code line or hunk to blame")
        );
    }

    #[test]
    fn review_blame_maps_combined_diff_lines_to_their_parent() {
        use crate::git::tests::git as output;
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let tail = (1..=20).map(|n| format!("tail {n}\n")).collect::<String>();
        fs::write(
            "file.txt",
            format!("start\none\ncommon\nthree\nend\n{tail}"),
        )
        .unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        let base = output(&["rev-parse", "HEAD"]);
        fs::write(
            "file.txt",
            format!("start\nleft\ncommon\nthree\nend\n{tail}"),
        )
        .unwrap();
        git(&["commit", "-qam", "left"]);
        let left = output(&["rev-parse", "HEAD"]);
        git(&["checkout", "-q", "--detach", base.trim()]);
        fs::write(
            "file.txt",
            format!("start\none\ncommon\nright\nend\n{tail}"),
        )
        .unwrap();
        git(&["commit", "-qam", "right"]);
        let right = output(&["rev-parse", "HEAD"]);
        fs::rename("file.txt", "moved.txt").unwrap();
        fs::write(
            "moved.txt",
            format!("start\nmerged\ncommon\nmerged tail\nend\n{tail}"),
        )
        .unwrap();
        git(&["add", "-A"]);
        let tree = output(&["write-tree"]);
        let merge = output(&[
            "commit-tree",
            tree.trim(),
            "-p",
            left.trim(),
            "-p",
            right.trim(),
            "-m",
            "merge",
        ]);
        for (patch_line, expected, number) in [
            ("- left", "left", 2),
            (" -right", "right", 4),
            ("++merged", "merged", 2),
            ("++merged tail", "merged tail", 4),
        ] {
            let mut app = review_line(merge.trim(), patch_line);
            press(&mut app, KeyCode::Char('B'));
            assert_eq!(app.status, None, "{patch_line}");
            assert_eq!(app.history, History::Blame);
            let line = app.commits[app.selected].blame().unwrap();
            assert_eq!(code(line), expected);
            assert_eq!(line.number, number);
            assert_eq!(
                line.source_path,
                if patch_line.starts_with("++") {
                    b"moved.txt".to_vec()
                } else {
                    b"file.txt".to_vec()
                }
            );
        }
    }

    #[test]
    fn file_view_uses_textconv_before_and_after_loading_blame() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::create_dir("nested").unwrap();
        fs::write(".gitattributes", "nested/* diff=readable\n").unwrap();
        git(&["config", "diff.readable.textconv", "sed '1d'"]);
        fs::write("nested/text.txt", "header\nfirst\nsecond\n").unwrap();
        fs::write("nested/binary.dat", b"header\0\nfirst\nsecond\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "files with readable text conversion"]);
        std::env::set_current_dir("nested").unwrap();

        for path in ["text.txt", "binary.dat"] {
            let mut app = git::load_show_app(&[format!("HEAD:./{path}")]).unwrap();
            let contents = |app: &App| {
                app.commits
                    .iter()
                    .map(|commit| code(commit.blame().unwrap()))
                    .collect::<Vec<_>>()
            };
            assert!(app.pending_blame.is_some());
            assert_eq!(contents(&app), ["first", "second"]);
            app.selected = 1;
            input::handle(
                Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
                &mut app,
            );
            assert!(app.status.is_none(), "{:?}", app.status);
            assert!(app.pending_blame.is_none());
            assert!(app.log_format.shows(Field::Hash));
            assert_eq!(contents(&app), ["first", "second"]);
            assert_eq!(app.selected, 1);
        }
    }

    #[test]
    fn file_view_defers_blame_and_retries_the_pinned_snapshot() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file.txt", "a\nb\nc\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        let hash = || trimmed(succeed(&mut git_command(&["rev-parse", "HEAD"])));
        let base = hash();
        fs::write("file.txt", "A\nb\nc\n").unwrap();
        git(&["commit", "-qam", "edit"]);
        let snapshot = hash();
        let tree = trimmed(succeed(&mut git_command(&[
            "rev-parse",
            &format!("{base}^{{tree}}"),
        ])));
        let object = format!(".git/objects/{}/{}", &tree[..2], &tree[2..]);
        let saved = ".git/saved-parent-tree";
        // Reading a blob must work without walking history at all.
        fs::rename(&object, saved).unwrap();
        let mut app = git::load_show_app(&["HEAD:file.txt".into()]).unwrap();
        assert!(app.pending_blame.is_some());
        assert_eq!(app.log_format.text(&app.commits[0]), "1 A");
        assert_eq!(app.commits.len(), 3);
        let render = |app: &mut App| {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 20)).unwrap();
            terminal.draw(|frame| crate::ui::draw(frame, app)).unwrap();
            let buffer = terminal.backend().buffer();
            buffer.content[..usize::from(buffer.area.width)]
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };
        let header = render(&mut app);
        assert!(header.contains("File"));
        // The file view has no detail tab.
        assert!(!header.contains("Show"));
        assert!(app.pending_blame.is_some());
        app.selected = 1;
        app.log_offset = 1;
        let key = |code, app: &mut App| {
            input::handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), app)
        };
        key(KeyCode::Char('x'), &mut app);
        assert!(app.status.is_some());
        assert!(!app.log_format.shows(Field::Hash));
        assert!(app.pending_blame.is_some());
        assert_eq!(app.selected, 1);
        fs::rename(saved, &object).unwrap();
        fs::write("file.txt", "new tip\n").unwrap();
        git(&["commit", "-qam", "later"]);
        key(KeyCode::Char('x'), &mut app);
        assert!(app.status.is_none());
        assert!(app.pending_blame.is_none());
        assert!(app.log_format.shows(Field::Hash));
        assert!(!app.log_format.shows(Field::Author));
        assert!(!app.log_format.shows(Field::Date));
        assert_eq!(app.selected, 1);
        assert_eq!(app.log_offset, 1);
        assert_eq!(app.commits.len(), 3);
        assert_eq!(app.commits[0].hash, snapshot);
        assert_eq!(app.commits[1].hash, base);
        // Once loaded, additional columns must reuse attribution.
        fs::rename(&object, saved).unwrap();
        key(KeyCode::Char('a'), &mut app);
        assert!(app.log_format.shows(Field::Author));
        assert!(app.status.is_none());
        fs::rename(saved, &object).unwrap();
        assert!(render(&mut app).contains("Blame"));
        // Hiding attribution returns to the file view, with blame kept.
        key(KeyCode::Char('x'), &mut app);
        key(KeyCode::Char('a'), &mut app);
        let header = render(&mut app);
        assert!(header.contains("File"));
        assert!(!header.contains("Show"));
        key(KeyCode::Enter, &mut app);
        assert_eq!(app.mode, Mode::Log);
        assert!(app.status.is_some());

        // Line history needs a visible column; the file view does not load it.
        let spec = format!("{snapshot}:file.txt");
        let mut file = git::load_show_app(&[spec]).unwrap();
        for (code, modifiers) in [
            (KeyCode::Enter, KeyModifiers::NONE),
            (KeyCode::Tab, KeyModifiers::NONE),
            (KeyCode::Char('p'), KeyModifiers::NONE),
            (KeyCode::Right, KeyModifiers::SHIFT),
        ] {
            input::handle(Event::Key(KeyEvent::new(code, modifiers)), &mut file);
            assert_eq!(file.mode, Mode::Log);
            assert_eq!(file.selected, 0);
            assert!(file.pending_blame.is_some());
        }
        key(KeyCode::Char('x'), &mut file);
        key(KeyCode::Char('p'), &mut file);
        assert!(file.status.is_none(), "{:?}", file.status);
        assert_eq!(code(file.commits[0].blame().unwrap()), "a");
        key(KeyCode::Backspace, &mut file);
        assert_eq!(code(file.commits[0].blame().unwrap()), "A");
        key(KeyCode::Enter, &mut file);
        assert_eq!(file.mode, Mode::Show);
        assert_eq!(file.commits[file.selected].hash, snapshot);
    }

    #[test]
    fn file_view_accepts_literal_braces_in_revisions() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file.txt", "contents\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "fix: handle { inputs"]);
        git(&["branch", "brace{branch"]);

        // Git uses extended regular expressions here. A bare opening brace
        // is invalid on some platforms; [{] matches it portably.
        for spec in ["HEAD^{/handle [{]}:file.txt", "brace{branch:file.txt"] {
            let mut app = git::load_show_app(&[spec.into()])
                .unwrap_or_else(|error| panic!("{spec}: {error}"));
            assert!(app.pending_blame.is_some());
            assert_eq!(app.log_format.text(&app.commits[0]), "1 contents");
            assert!(app.ensure_blame(), "{spec}: {:?}", app.status);
            assert_eq!(app.log_format.text(&app.commits[0]), "1 contents");
        }
    }

    #[test]
    fn file_view_is_not_shadowed_by_a_commit_suffix_in_another_filename() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file", "expected\n").unwrap();
        fs::write("file^{commit}", "other\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "files with revision syntax in their names"]);

        let mut app = git::load_show_app(&["HEAD:file".into()]).unwrap();
        assert!(app.pending_blame.is_some());
        assert_eq!(app.commits.len(), 1);
        assert_eq!(app.log_format.text(&app.commits[0]), "1 expected");
        assert!(app.ensure_blame(), "{:?}", app.status);
        assert_eq!(app.log_format.text(&app.commits[0]), "1 expected");
    }

    #[test]
    fn file_view_resolves_paths_and_rejects_non_text_objects() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::create_dir("nested").unwrap();
        fs::write("root.txt", "root\n").unwrap();
        fs::write("nested/file.txt", "line\n\nlast").unwrap();
        fs::write("empty.txt", "").unwrap();
        fs::write("binary", b"a\0b").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "files: original"]);
        std::env::set_current_dir("nested").unwrap();
        for spec in ["HEAD:nested/file.txt", "HEAD:./file.txt"] {
            let mut app = git::load_show_app(&[spec.into()]).unwrap();
            assert_eq!(app.commits.len(), 3);
            assert_eq!(app.log_format.text(&app.commits[1]), "2 ");
            assert_eq!(app.log_format.text(&app.commits[2]), "3 last");
            assert!(app.ensure_blame(), "{:?}", app.status);
            assert_eq!(app.commits.len(), 3);
        }
        for spec in ["HEAD:root.txt", "HEAD:../root.txt"] {
            assert_eq!(git::load_show_app(&[spec.into()]).unwrap().commits.len(), 1);
        }
        assert_eq!(
            git::load_show_app(&["HEAD^{/files: original}".into()])
                .unwrap()
                .mode,
            Mode::Show
        );
        assert_eq!(
            git::load_show_app(&["HEAD^{/files: original}:root.txt".into()])
                .unwrap()
                .commits
                .len(),
            1
        );
        // :/files resolves, but the whole search pattern does not.
        let error = git::load_show_app(&[":/files: missing".into()])
            .err()
            .unwrap();
        assert!(error.contains("Not a valid object name"), "{error}");
        assert!(git::load_show_app(&["HEAD:empty.txt".into()])
            .unwrap()
            .commits
            .is_empty());
        for args in [
            vec!["HEAD:binary"],
            vec!["HEAD:nested"],
            vec!["HEAD:missing"],
            vec!["HEAD:../../root.txt"],
            vec!["HEAD:"],
            vec![":root.txt"],
            vec!["--stat", "HEAD:root.txt"],
            vec!["HEAD:root.txt", "--", "root.txt"],
        ] {
            assert!(
                git::load_show_app(&args.iter().map(|arg| (*arg).into()).collect::<Vec<_>>())
                    .is_err(),
                "{args:?}"
            );
        }
    }

    #[test]
    fn blame_parent_honors_relative_repository_environment() {
        with_relative_repository_environment(
            "blame_parent_honors_relative_repository_environment",
            false,
        );
    }

    #[test]
    fn historical_blame_honors_relative_repository_environment() {
        with_relative_repository_environment(
            "historical_blame_honors_relative_repository_environment",
            true,
        );
    }

    fn with_relative_repository_environment(test: &str, historical_only: bool) {
        // Isolate repository environment variables from concurrent tests.
        const CHILD: &str = "GLOG_TEST_BLAME_REPOSITORY_ENV_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let (rows, _) = load(&["../file.txt".into()], None).unwrap();
            assert_eq!(code(rows[2].blame().unwrap()), "B");
            if historical_only {
                // Exercise the second command independently of the parent diff.
                let line = rows[2].blame().unwrap();
                let (parent, path) = line.previous.as_ref().unwrap();
                let rows = blame(
                    Some(parent),
                    path,
                    Some(&line.file.repository),
                    &line.file.date,
                )
                .unwrap();
                assert_eq!(code(rows[1].blame().unwrap()), "b");
            } else {
                let mut app = App::new(rows);
                app.selected = 2;
                app.blame_parent();
                assert_eq!(app.status, None);
                assert_eq!(app.selected, 1);
                assert_eq!(code(app.commits[1].blame().unwrap()), "b");
                app.blame_back();
                assert_eq!(app.status, None);
                assert_eq!(app.selected, 2);
                assert_eq!(code(app.commits[2].blame().unwrap()), "B");
            }
            return;
        }
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file.txt", "a\nb\nc\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        fs::write("file.txt", "prefix\na\nB\nc\n").unwrap();
        git(&["commit", "-qam", "edit"]);
        fs::create_dir("sub").unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("blame::tests::{test}")])
            .current_dir(directory.path().join("sub"))
            .env(CHILD, "1")
            .env("GIT_DIR", "../.git")
            .env("GIT_WORK_TREE", "..")
            .output()
            .unwrap();
        drop(_cwd);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains("1 passed"), "{stdout}");
    }

    #[test]
    fn bare_blame_parent_preserves_object_environment() {
        with_bare_object_environment("bare_blame_parent_preserves_object_environment", false);
    }

    #[test]
    fn bare_historical_blame_preserves_object_environment() {
        with_bare_object_environment("bare_historical_blame_preserves_object_environment", true);
    }

    fn with_bare_object_environment(test: &str, historical_only: bool) {
        // Each child has its own environment and cached repository identity.
        const CHILD: &str = "GLOG_TEST_BARE_BLAME_OBJECT_ENV_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let (rows, _) = load(&["HEAD".into(), "file.txt".into()], None).unwrap();
            assert_eq!(code(rows[2].blame().unwrap()), "B");
            if historical_only {
                let line = rows[2].blame().unwrap();
                let (parent, path) = line.previous.as_ref().unwrap();
                let rows = blame(
                    Some(parent),
                    path,
                    Some(&line.file.repository),
                    &line.file.date,
                )
                .unwrap();
                assert_eq!(code(rows[1].blame().unwrap()), "b");
            } else {
                let mut app = App::new(rows);
                app.selected = 2;
                app.blame_parent();
                assert_eq!(app.status, None);
                assert_eq!(app.selected, 1);
                assert_eq!(code(app.commits[1].blame().unwrap()), "b");
                app.blame_back();
                assert_eq!(app.status, None);
                assert_eq!(app.selected, 2);
                assert_eq!(code(app.commits[2].blame().unwrap()), "B");
            }
            return;
        }
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q", "work"]);
        std::env::set_current_dir("work").unwrap();
        fs::write("file.txt", "a\nb\nc\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        fs::write("file.txt", "prefix\na\nB\nc\n").unwrap();
        git(&["commit", "-qam", "edit"]);
        git(&["clone", "--bare", "-q", ".", "../bare.git"]);
        std::env::set_current_dir(directory.path()).unwrap();
        fs::rename("bare.git/objects", "objects").unwrap();
        fs::create_dir("bare.git/objects").unwrap();
        fs::create_dir("launch").unwrap();

        // Start outside the repository to exercise both retaining these
        // variables and anchoring their paths before changing directories.
        for variable in ["GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_OBJECT_DIRECTORY"] {
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &format!("blame::tests::{test}")])
                .current_dir(directory.path().join("launch"))
                .env(CHILD, "1")
                .env("GIT_DIR", "../bare.git")
                .env(variable, "../objects")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{variable}: {stdout}\n{stderr}");
            assert!(stdout.contains("1 passed"), "{stdout}");
        }
    }

    #[test]
    fn blame_bare_repository_follows_parent_and_returns() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q", "work"]);
        std::env::set_current_dir("work").unwrap();
        fs::write("file.txt", "a\nb\nc\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        fs::write("file.txt", "a\nB\nc\n").unwrap();
        git(&["commit", "-qam", "edit"]);
        git(&["clone", "--bare", "-q", ".", "../bare.git"]);
        std::env::set_current_dir("../bare.git").unwrap();

        let (rows, _) = load(&["HEAD".into(), "file.txt".into()], None).unwrap();
        let mut app = App::new(rows);
        app.selected = 1;
        assert_eq!(code(app.commits[1].blame().unwrap()), "B");
        app.blame_parent();
        assert_eq!(app.status, None);
        assert_eq!(app.selected, 1);
        assert_eq!(code(app.commits[1].blame().unwrap()), "b");
        app.blame_back();
        assert_eq!(app.status, None);
        assert_eq!(app.selected, 1);
        assert_eq!(code(app.commits[1].blame().unwrap()), "B");
        app.switch_mode();
        assert_eq!(app.status, None);
        assert_eq!(app.mode, Mode::Show);
        assert!(crate::ansi::plain(&app.show_text).contains("+B"));
    }

    #[cfg(unix)]
    #[test]
    fn blame_parent_preserves_non_utf8_paths_across_renames() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        // Import historical names without creating them on disk: macOS
        // filesystems reject these bytes, but Git trees can still contain them.
        let history = concat!(
            "commit refs/heads/review\n",
            "committer Alice <alice@example.com> 1000000000 +0000\n",
            "data 4\nbase\n",
            "M 100644 inline \"old-\\377.txt\"\ndata 10\na\nb\nc\nd\ne\n\n",
            "commit refs/heads/review\n",
            "committer Alice <alice@example.com> 1000000001 +0000\n",
            "data 4\nedit\n",
            "M 100644 inline \"old-\\377.txt\"\ndata 10\na\nB\nc\nd\ne\n\n",
            "commit refs/heads/review\n",
            "committer Alice <alice@example.com> 1000000002 +0000\n",
            "data 6\nrename\nR \"old-\\377.txt\" new.txt\n\ndone\n",
        );
        assert!(crate::git::pipe_through_bytes(
            &mut git_command(&["fast-import", "--quiet"]),
            history.as_bytes(),
        )
        .is_some());
        let (rows, _) = load(&["review".into(), "new.txt".into()], None).unwrap();
        let mut app = App::new(rows);
        app.selected = 1;
        app.blame_parent();
        assert_eq!(app.status, None);
        assert_eq!(app.selected, 1);
        assert_eq!(code(app.commits[1].blame().unwrap()), "b");
        app.blame_back();
        app.switch_mode();
        let file = app.show_rows[app.show_cursor].file.unwrap();
        assert_eq!(
            crate::diff::file_sections(&app.show_text)[file].path_bytes,
            b"old-\xff.txt"
        );
    }

    #[test]
    fn blame_sha256_includes_uncommitted_lines() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q", "--object-format=sha256"]);
        fs::write("file.txt", "a\nb\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        fs::write("file.txt", "a\nB\n").unwrap();

        let (rows, _) = load(&["--date=short".into(), "file.txt".into()], None).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, CommitKind::Revision);
        assert_eq!(rows[0].hash.len(), 64);
        assert_eq!(rows[1].kind, CommitKind::WorkingTree);
        assert_eq!(code(rows[1].blame().unwrap()), "B");
        assert!(LogFormat::default()
            .text(&rows[1])
            .contains("Not committed yet"));
    }

    #[test]
    fn blame_parent_follows_a_moved_block_and_restores_the_cursor() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let moved = "begin_moved_block();\nselected_moved_line();\nend_moved_block();\n";
        let stationary: String = (0..20)
            .map(|n| format!("stationary_line_{n}();\n"))
            .collect();
        fs::write("file.txt", format!("{moved}{stationary}")).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        fs::write("file.txt", format!("{stationary}{moved}")).unwrap();
        git(&["commit", "-qam", "move block"]);

        let (rows, _) = load(&["file.txt".into()], None).unwrap();
        let mut app = App::new(rows);
        app.selected = 21;
        assert_eq!(
            code(app.commits[21].blame().unwrap()),
            "selected_moved_line();"
        );
        app.blame_parent();
        assert_eq!(app.status, None);
        assert_eq!(app.selected, 1);
        assert_eq!(
            code(app.commits[1].blame().unwrap()),
            "selected_moved_line();"
        );
        app.blame_back();
        assert_eq!(app.selected, 21);
    }

    #[test]
    fn blame_parent_follows_code_moved_into_existing_and_new_files() {
        for new_file in [false, true] {
            let directory = TestDirectory::new();
            let _cwd = CurrentDirGuard::enter(directory.path());
            git(&["init", "-q"]);
            // Non-ASCII paths exercise Git quoting on every supported platform.
            let source = "source café.txt";
            let moved = "begin_moved_block();\nselected_moved_line();\nend_moved_block();\n";
            fs::write(source, format!("source_header\n{moved}source_footer\n")).unwrap();
            if !new_file {
                fs::write("target.txt", "target_header\ntarget_footer\n").unwrap();
            }
            git(&["add", "."]);
            git(&["commit", "-qm", "base"]);
            fs::write(source, "source_header\nsource_footer\n").unwrap();
            fs::write(
                "target.txt",
                format!("target_header\n{moved}target_footer\n"),
            )
            .unwrap();
            git(&["add", "."]);
            git(&["commit", "-qm", "move across files"]);
            fs::create_dir("sub").unwrap();
            std::env::set_current_dir("sub").unwrap();

            let (rows, _) = load(&["../target.txt".into()], None).unwrap();
            let mut app = App::new(rows);
            app.selected = 2;
            app.blame_parent();
            assert_eq!(app.status, None, "new file: {new_file}");
            assert_eq!(app.selected, 2);
            let line = app.commits[app.selected].blame().unwrap();
            assert_eq!(line.source_path, source.as_bytes());
            assert!(
                app.context.ends_with(&format!(" -- {source}")),
                "{}",
                app.context
            );
            assert_eq!(code(line), "selected_moved_line();");
            app.blame_back();
            assert_eq!(app.selected, 2);
            assert_eq!(app.commits[2].blame().unwrap().source_path, b"target.txt");
        }
    }

    #[test]
    fn blame_parent_maps_lines_through_the_blamed_text_conversion() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write(".gitattributes", "file.txt diff=readable\n").unwrap();
        git(&["config", "diff.readable.textconv", "sed '/^#/d'"]);
        fs::write("file.txt", "#\n#\na\nb\nc\nd\ne\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        // Removing the hidden lines shifts raw line numbers, but not the
        // converted ones that blame shows.
        fs::write("file.txt", "a\nb\nC\nd\ne\n").unwrap();
        git(&["commit", "-qam", "edit"]);

        let (rows, _) = load(&["file.txt".into()], None).unwrap();
        let commit = &rows[2];
        assert_eq!(code(commit.blame().unwrap()), "C");
        let ParentBlame {
            commits: parent,
            selected,
            ..
        } = load_parent(commit, commit.blame().unwrap()).unwrap();
        assert_eq!(code(parent[selected].blame().unwrap()), "c");
    }

    #[test]
    fn blame_parent_maps_lines_when_another_file_cannot_be_diffed() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write(
            ".gitattributes",
            "file.txt diff=readable\nother.dat diff=broken\n",
        )
        .unwrap();
        git(&["config", "diff.readable.textconv", "cat"]);
        git(&["config", "diff.broken.textconv", "false"]);
        fs::write("file.txt", "a\nb\nc\n").unwrap();
        fs::write("other.dat", "old\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        // Move detection diffs the whole commit, so the broken driver fails it.
        fs::write("file.txt", "a\nB\nc\n").unwrap();
        fs::write("other.dat", "new\n").unwrap();
        git(&["commit", "-qam", "edit"]);

        let (rows, _) = load(&["file.txt".into()], None).unwrap();
        let commit = &rows[1];
        assert_eq!(code(commit.blame().unwrap()), "B");
        let ParentBlame {
            commits: parent,
            selected,
            ..
        } = load_parent(commit, commit.blame().unwrap()).unwrap();
        assert_eq!(code(parent[selected].blame().unwrap()), "b");
    }

    #[test]
    fn blame_parent_reports_new_file_when_another_file_cannot_be_diffed() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write(
            ".gitattributes",
            "new.txt diff=readable\nother.dat diff=broken\n",
        )
        .unwrap();
        git(&["config", "diff.readable.textconv", "cat"]);
        git(&["config", "diff.broken.textconv", "false"]);
        fs::write("other.dat", "old\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        fs::write("new.txt", "a\n").unwrap();
        fs::write("other.dat", "new\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);

        let (rows, _) = load(&["new.txt".into()], None).unwrap();
        let commit = &rows[0];
        let Err(error) = load_parent(commit, commit.blame().unwrap()) else {
            panic!("a new file has nothing earlier to blame");
        };
        assert!(
            error.ends_with("added this file; nothing earlier to blame"),
            "{error}"
        );
    }

    #[test]
    fn blame_parent_ignores_configured_inter_hunk_context() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file.txt", "a\nb\nc\nd\ne\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        fs::write("file.txt", "a\nB\nc\nD\ne\n").unwrap();
        git(&["commit", "-qam", "edit"]);
        git(&["config", "diff.interHunkContext", "10"]);

        let (rows, _) = load(&["file.txt".into()], None).unwrap();
        let commit = &rows[3];
        let ParentBlame {
            commits: parent,
            selected,
            ..
        } = load_parent(commit, commit.blame().unwrap()).unwrap();
        assert_eq!(selected, 3);
        assert_eq!(code(parent[selected].blame().unwrap()), "d");
    }

    #[test]
    fn tabs_expand_across_highlighted_spans() {
        let style = Style::default().fg(Color::Red);
        let spans =
            crate::ansi::display_spans(vec![Span::raw("\tab"), Span::styled("\tc\x07\r", style)]);
        assert_eq!(spans[0].content, "        ab");
        assert_eq!(spans[1].content, "      c\u{fffd}");
        assert_eq!(spans[1].style, style);
    }

    #[test]
    fn tabs_after_wide_characters_use_display_columns() {
        for prefix in ["界", "👩‍💻"] {
            for spans in [
                vec![Span::raw(format!("{prefix}\tX"))],
                vec![
                    Span::raw(prefix),
                    Span::styled("\tX", Style::default().fg(Color::Red)),
                ],
            ] {
                let output = crate::ansi::display_spans(spans);
                let text: String = output.iter().map(|span| span.content.as_ref()).collect();
                assert_eq!(text, format!("{prefix}      X"));
            }
        }
    }

    #[test]
    fn tabs_after_combining_marks_use_display_columns() {
        for spans in [
            vec![Span::raw("e\u{301}\tX")],
            vec![
                Span::raw("e"),
                Span::styled("\u{301}\tX", Style::default().fg(Color::Red)),
            ],
        ] {
            let output = crate::ansi::display_spans(spans);
            let text: String = output.iter().map(|span| span.content.as_ref()).collect();
            assert_eq!(text, "e\u{301}       X");
        }
    }

    #[test]
    fn parent_lines_follow_hunks_and_land_on_what_a_change_replaced() {
        // Old: a b c d e. New: a B c x d (b changed, x added, e deleted).
        let diff = "@@ -2 +2 @@\n-b\n+B\n@@ -3,0 +4 @@\n+x\n@@ -5 +5,0 @@\n-e\n";
        for (line, expected) in [(1, 1), (2, 2), (3, 3), (4, 3), (5, 4), (6, 6)] {
            assert_eq!(parent_line(diff, line), expected, "line {line}");
        }
        assert_eq!(parent_line("@@ -1,2 +0,0 @@\n-a\n-b\n", 1), 3);
        assert_eq!(parent_line("@@ -0,0 +1 @@\n+a\n", 1), 1);
        assert_eq!(parent_line("Binary files differ\n", 7), 7);
    }

    #[test]
    fn patch_positions_count_empty_context_lines() {
        // diff.suppressBlankEmpty prints blank context lines without a space.
        let patch = "@@ -1,3 +1,3 @@\n a\n\n-b\n+c\n";
        assert_eq!(patch_position(patch, 2), Some((None, 2)));
        assert_eq!(patch_position(patch, 3), Some((Some(0), 3)));
        assert_eq!(patch_position(patch, 4), Some((None, 3)));
    }

    #[test]
    fn deleted_file_headers_blame_a_parent_that_had_it() {
        let patch = "@@@ -0,0 -1,3 +0,0 @@@\n -a\n -b\n -c\n";
        assert_eq!(patch_position(patch, 0), Some((Some(1), 1)));
    }

    #[test]
    fn blame_follows_renames_to_parents_and_back() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        let git = |args: &[&str], date: &str| {
            succeed(
                git_command(args)
                    .env("GIT_AUTHOR_NAME", "Alice")
                    .env("GIT_AUTHOR_EMAIL", "alice@example.com")
                    .env("GIT_COMMITTER_NAME", "Committer")
                    .env("GIT_COMMITTER_EMAIL", "committer@example.com")
                    .env("GIT_AUTHOR_DATE", date)
                    .env("GIT_COMMITTER_DATE", date),
            );
        };

        let first = "2020-01-01T12:00:00+00:00";
        let second = "2020-02-01T12:00:00+00:00";
        git(&["init", "-q"], first);
        fs::write("old.txt", "a\nb\nc\nd\ne\n").unwrap();
        git(&["add", "."], first);
        git(
            &[
                "commit",
                "-qm",
                "feat: add",
                "-m",
                "Co-authored-by: Claude <noreply@anthropic.com>",
            ],
            first,
        );
        git(&["mv", "old.txt", "new.txt"], second);
        fs::write("new.txt", "a\nB\nc\nx\nd\n").unwrap();
        git(&["commit", "-qam", "fix: change"], second);
        fs::write("new.txt", "a\nB\nc\nx\nd!\n").unwrap();
        fs::create_dir("sub").unwrap();
        // The guard restores the original directory.
        std::env::set_current_dir("sub").unwrap();

        let (rows, selected) = load(&["-L".into(), "4".into(), "../new.txt".into()], None).unwrap();
        assert_eq!(selected, 3);
        let lines: Vec<_> = rows.iter().map(|row| row.blame().unwrap()).collect();
        assert_eq!(
            lines.iter().map(|line| code(line)).collect::<Vec<_>>(),
            ["a", "B", "c", "x", "d!"]
        );
        assert_eq!(
            lines
                .iter()
                .map(|line| line.starts_chunk)
                .collect::<Vec<_>>(),
            [true, true, true, true, true]
        );
        assert_eq!(rows[0].hash, rows[2].hash);
        assert_eq!(lines[0].source_path, b"old.txt");
        assert_eq!(lines[1].source_path, b"new.txt");
        assert_eq!(rows[0].author_date, "2020-01-01");
        assert!(rows[0].collaborators.claude);
        assert_eq!(rows[4].kind, CommitKind::WorkingTree);
        let text: String = row(&rows[0], lines[0], true, &LogFormat::default())
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(
            text,
            format!("{} 2020-01-01 Alice+❋           1 a", rows[0].short_hash)
        );

        let mut app = App::new(rows);
        app.selected = selected;
        assert_eq!(app.history, History::Blame);
        let key = |code, app: &mut App| {
            input::handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), app)
        };
        input::handle(
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT)),
            &mut app,
        );
        assert_eq!(app.selected, 2);
        input::handle(
            Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT)),
            &mut app,
        );
        assert_eq!(app.selected, 3);
        for code in ['t', 'M', 'z', 'Z', 'r', 's'] {
            key(KeyCode::Char(code), &mut app);
        }
        assert!(app.status.is_none());
        let text = |app: &App, index: usize| app.log_format.text(&app.commits[index]);
        assert!(app.log_format.shows(crate::log_format::Field::Subject));
        for code in ['x', 'd', 'a'] {
            key(KeyCode::Char(code), &mut app);
        }
        assert_eq!(text(&app, 3), "4 x");
        key(KeyCode::Char('d'), &mut app);
        assert_eq!(text(&app, 3), "2020-02-01 4 x");

        // x was added in the rename, so the parent's old.txt opens at the
        // line before it.
        key(KeyCode::Char('p'), &mut app);
        assert_eq!(app.status, None);
        assert!(app.context.ends_with(" -- old.txt"), "{}", app.context);
        assert_eq!(app.commits.len(), 5);
        assert_eq!(app.selected, 2);
        assert_eq!(code(app.commits[2].blame().unwrap()), "c");
        key(KeyCode::Char('p'), &mut app);
        assert!(app.status.as_ref().unwrap().contains("added this file"));
        key(KeyCode::Backspace, &mut app);
        assert_eq!(app.commits.len(), 5);
        assert_eq!(app.selected, 3);
        assert_eq!(code(app.commits[4].blame().unwrap()), "d!");
        key(KeyCode::Backspace, &mut app);
        assert!(app.status.as_ref().unwrap().contains("No earlier blame"));

        app.selected = 1;
        key(KeyCode::Enter, &mut app);
        assert_eq!(app.mode, Mode::Show);
        let row = &app.show_rows[app.show_cursor];
        assert!(row.text.contains("new.txt"), "{}", row.text);
        key(KeyCode::Esc, &mut app);
        assert_eq!(app.mode, Mode::Log);
        app.selected = 4;
        key(KeyCode::Char('p'), &mut app);
        assert_eq!(app.status, None);
        assert!(app.context.ends_with(" -- new.txt"));
        assert_eq!(code(app.commits[app.selected].blame().unwrap()), "d");
    }

    #[test]
    fn blame_rejects_missing_and_extra_arguments() {
        for args in [
            vec![],
            vec!["a", "b", "c"],
            vec!["--", "a", "b"],
            vec!["-L", "x", "a"],
            vec!["-L", "0", "a"],
            vec!["--watch", "a"],
        ] {
            let args: Vec<_> = args.into_iter().map(str::to_owned).collect();
            assert!(load(&args, None).is_err(), "{args:?}");
        }
    }
}
