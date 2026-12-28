use crate::{
    git::raw_path,
    keys::{Action, Keymap},
};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph},
    Frame,
};
use std::{
    collections::{hash_map::DefaultHasher, HashMap, HashSet},
    hash::{Hash, Hasher},
    io::{self, Read},
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::AtomicBool,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Group {
    Conflicts,
    Staged,
    Unstaged,
    Untracked,
}
impl Group {
    fn title(self) -> &'static str {
        match self {
            Self::Conflicts => "Conflicts",
            Self::Staged => "Staged",
            Self::Unstaged => "Unstaged",
            Self::Untracked => "Untracked",
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    group: Group,
    path: PathBuf,
}
#[derive(Clone, Debug, PartialEq)]
struct Entry {
    record: String,
    key: Key,
    label: String,
    // Display text; `raw_original` keeps the exact bytes.
    original: Option<String>,
    // Preserve exact bytes for Git and filesystem operations.
    raw_path: PathBuf,
    raw_original: Option<PathBuf>,
    // Relevant HEAD/index blobs, captured while parsing porcelain fields.
    stats_blobs: Vec<String>,
}
impl Entry {
    fn submodule_state(&self) -> Option<&str> {
        self.record
            .split(' ')
            .nth(2)
            .filter(|state| state.starts_with('S'))
    }

    fn dirty_submodule(&self) -> bool {
        self.key.group == Group::Unstaged
            && self
                .submodule_state()
                .is_some_and(|state| state.ends_with('U') || state.as_bytes().get(2) == Some(&b'M'))
    }
}
#[derive(Default, PartialEq)]
struct Snapshot {
    branch: String,
    upstream: String,
    ahead_behind: String,
    initial: bool,
    oid: String,
    stashes: usize,
    state: crate::operation::State,
    checkout: crate::operation::Checkout,
    entries: Vec<Entry>,
}

// Status and diff have independent rename settings. Use the same detection
// threshold so each status entry corresponds to its patch and numstat record.
const RENAME_DETECTION: &str = "--find-renames=50%";
// --find-renames cannot lower status.renames=copies, whereas it limits diff
// to renames, so turn off copy detection for status explicitly.
const STATUS_RENAMES_ONLY: &str = "status.renames=true";

fn parse(bytes: &[u8]) -> Result<Snapshot, String> {
    let mut snapshot = Snapshot::default();
    let mut records = bytes
        .split(|&byte| byte == 0)
        .filter(|record| !record.is_empty());
    while let Some(raw) = records.next() {
        let record = &*String::from_utf8_lossy(raw);
        if let Some(branch) = record.strip_prefix("# branch.head ") {
            snapshot.branch = branch.to_owned();
            continue;
        }
        if let Some(upstream) = record.strip_prefix("# branch.upstream ") {
            snapshot.upstream = upstream.to_owned();
            continue;
        }
        if let Some(ab) = record.strip_prefix("# branch.ab ") {
            snapshot.ahead_behind = ab
                .split_once(' ')
                .map(|(ahead, behind)| {
                    format!(
                        "ahead {}, behind {}",
                        ahead.trim_start_matches('+'),
                        behind.trim_start_matches('-')
                    )
                })
                .unwrap_or_else(|| ab.to_owned());
            continue;
        }
        if record == "# branch.oid (initial)" {
            snapshot.initial = true;
            continue;
        }
        if let Some(oid) = record.strip_prefix("# branch.oid ") {
            snapshot.oid = oid.to_owned();
            continue;
        }
        // Git counts them when status.showStash is set.
        if let Some(stashes) = record.strip_prefix("# stash ") {
            snapshot.stashes = stashes.parse().unwrap_or_default();
            continue;
        }
        if record.starts_with('#') {
            continue;
        }
        if record.starts_with("? ") {
            snapshot.entries.push(Entry {
                record: record.to_owned(),
                key: Key {
                    group: Group::Untracked,
                    path: raw_path(&raw[2..]),
                },
                label: "new".into(),
                original: None,
                raw_path: raw_path(&raw[2..]),
                raw_original: None,
                stats_blobs: Vec::new(),
            });
            continue;
        }
        let expected = match record.as_bytes()[0] {
            b'1' => 9,
            b'2' => 10,
            b'u' => 11,
            _ => return Err("Unrecognized Git status record".into()),
        };
        let fields: Vec<_> = record.splitn(expected, ' ').collect();
        if fields.len() != expected || fields[1].len() != 2 {
            return Err("Malformed Git status record".into());
        }
        let path_bytes = raw.splitn(expected, |&byte| byte == b' ').last().unwrap();
        let raw_path = raw_path(path_bytes);
        let raw_original = if record.starts_with("2 ") {
            Some(records.next().ok_or("Missing rename source")?)
        } else {
            None
        };
        let original = raw_original.map(crate::diff::display_path);
        let raw_original = raw_original.map(self::raw_path);
        if record.starts_with("u ") {
            snapshot.entries.push(Entry {
                record: record.to_owned(),
                key: Key {
                    group: Group::Conflicts,
                    path: raw_path.clone(),
                },
                label: match fields[1] {
                    "DD" => "both deleted",
                    "AU" => "added by us",
                    "UD" => "deleted by them",
                    "UA" => "added by them",
                    "DU" => "deleted by us",
                    "AA" => "both added",
                    "UU" => "both modified",
                    _ => "unmerged",
                }
                .to_owned(),
                original,
                raw_path,
                raw_original,
                stats_blobs: Vec::new(),
            });
            continue;
        }
        for (index, group) in [Group::Staged, Group::Unstaged].into_iter().enumerate() {
            let code = fields[1].as_bytes()[index];
            if code != b'.' {
                let label = match code {
                    b'M' => "modified",
                    b'A' => "added",
                    b'D' => "deleted",
                    b'R' => "renamed",
                    b'C' => "copied",
                    b'T' => "type changed",
                    _ => "changed",
                };
                // A rename source belongs only to the XY side that renamed
                // the file, not to modifications on the other side.
                let renamed = matches!(code, b'R' | b'C');
                snapshot.entries.push(Entry {
                    record: record.to_owned(),
                    key: Key {
                        group,
                        path: raw_path.clone(),
                    },
                    label: label.into(),
                    original: original.clone().filter(|_| renamed),
                    raw_path: raw_path.clone(),
                    raw_original: raw_original.clone().filter(|_| renamed),
                    stats_blobs: fields[if group == Group::Staged { 6 } else { 7 }..8]
                        .iter()
                        .filter(|id| !id.bytes().all(|byte| byte == b'0'))
                        .map(|id| (*id).to_owned())
                        .collect(),
                });
            }
        }
    }
    Ok(snapshot)
}

fn load_snapshot(root: &std::path::Path) -> Result<Snapshot, String> {
    let output = crate::git::read_command_in(root)
        .args([
            "-c",
            STATUS_RENAMES_ONLY,
            "status",
            "--porcelain=v2",
            "--branch",
            "--untracked-files=all",
            RENAME_DETECTION,
            "-z",
        ])
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    parse(&output.stdout)
}

pub fn working_tree_summary(worktree: &crate::git::Worktree) -> Result<WorkingTreeSummary, String> {
    let mut snapshot = load_snapshot(worktree.root())?;
    snapshot.state = (worktree.operations).state(snapshot.detached(), snapshot.changes());
    Ok(snapshot.summary())
}

/// Open details for changed files or operations in progress, otherwise
/// history.
pub fn load_app(args: &[String]) -> Result<crate::app::App, String> {
    if !args.is_empty() {
        return Err("usage: glog status".to_owned());
    }
    let view = StatusView::load()?;
    let summary = view.summary();
    let idle = summary.is_idle();
    let mut loaded = if idle {
        crate::git::load_log_at(&[], None)?
    } else {
        crate::git::LoadedLog::from(Vec::new())
    };
    loaded
        .commits
        .insert(0, crate::git::working_tree_commit(&summary));
    let mut app = crate::app::App::new(loaded);
    app.status_view = Some(view);
    if !idle {
        app.mode = crate::app::Mode::Status;
        app.pending_history = Some(Vec::new());
    }
    Ok(app)
}

impl Snapshot {
    fn detached(&self) -> Option<&str> {
        (self.branch == "(detached)").then_some(self.oid.as_str())
    }

    fn changes(&self) -> crate::operation::Changes {
        let any = |group| self.entries.iter().any(|entry| entry.key.group == group);
        crate::operation::Changes {
            conflicts: any(Group::Conflicts),
            unstaged: any(Group::Unstaged),
        }
    }

    fn summary(&self) -> WorkingTreeSummary {
        let changed = self
            .entries
            .iter()
            .filter(|entry| entry.key.group != Group::Untracked)
            .map(|entry| &entry.key.path)
            .collect::<HashSet<_>>()
            .len();
        let untracked = self
            .entries
            .iter()
            .filter(|entry| entry.key.group == Group::Untracked)
            .count();
        WorkingTreeSummary {
            operations: self
                .state
                .operations
                .iter()
                .map(ToString::to_string)
                .collect(),
            changed,
            untracked,
        }
    }
}

#[derive(Default)]
pub struct WorkingTreeSummary {
    operations: Vec<String>,
    changed: usize,
    untracked: usize,
}

impl WorkingTreeSummary {
    /// Whether nothing is changed or in progress.
    pub fn is_idle(&self) -> bool {
        self.operations.is_empty() && self.changed == 0 && self.untracked == 0
    }
}

impl std::fmt::Display for WorkingTreeSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut parts = self.operations.clone();
        for (count, kind) in [(self.changed, "changed"), (self.untracked, "untracked")] {
            if count > 0 {
                let suffix = if count == 1 { "" } else { "s" };
                parts.push(format!("{count} {kind} file{suffix}"));
            }
        }
        if self.is_idle() {
            parts.push("Clean".to_owned());
        }
        f.write_str(&parts.join(" · "))
    }
}

// Count without building or formatting a patch. Keep memory bounded even for
// large generated text files, and use the patch renderer's binary sniff limit.
#[derive(Clone, Debug, PartialEq)]
enum Stat {
    Text(crate::code_stats::Counts),
    Detail(String),
}

impl std::fmt::Display for Stat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Text(counts) => write!(f, "+{} −{}", counts.additions, counts.deletions),
            Self::Detail(detail) => f.write_str(detail),
        }
    }
}

fn untracked_stats(path: &std::path::Path) -> io::Result<Stat> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        let target = std::fs::read_link(path)?;
        return untracked_stream_stats(target.as_os_str().as_encoded_bytes());
    }
    if !metadata.is_file() {
        return Ok(Stat::Detail("contents not loaded".into()));
    }
    untracked_stream_stats(std::fs::File::open(path)?)
}

fn untracked_stream_stats(mut reader: impl Read) -> io::Result<Stat> {
    let mut prefix = Vec::with_capacity(8_000);
    reader.by_ref().take(8_000).read_to_end(&mut prefix)?;
    if prefix.contains(&0) {
        return Ok(Stat::Detail("binary".into()));
    }
    let mut lines = prefix.iter().filter(|&&byte| byte == b'\n').count();
    let mut last = prefix.last().copied();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = match reader.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            break;
        }
        lines += buffer[..count]
            .iter()
            .filter(|&&byte| byte == b'\n')
            .count();
        last = Some(buffer[count - 1]);
    }
    lines += usize::from(last.is_some_and(|byte| byte != b'\n'));
    Ok(Stat::Text(crate::code_stats::Counts {
        additions: lines,
        deletions: 0,
    }))
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum RowKey {
    /// The section holding the commits an operation in progress is applying.
    Commits,
    /// A commit an operation in progress is applying, opened with Enter.
    Commit(crate::operation::Commit),
    /// The section holding the nearest commands of a rebase in progress.
    Steps,
    /// A command of a rebase, whose commit Enter opens.
    Step(crate::operation::Step),
    Group(Group),
    File(Key),
    Patch(Key, usize),
    Nested(Key, Box<RowKey>),
    Recorded(Key, usize),
}
impl RowKey {
    fn outer_file(&self) -> Option<&Key> {
        match self {
            Self::File(key)
            | Self::Patch(key, _)
            | Self::Nested(key, _)
            | Self::Recorded(key, _) => Some(key),
            Self::Commits | Self::Commit(_) | Self::Steps | Self::Step(_) | Self::Group(_) => None,
        }
    }

    fn same_patch(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Patch(left, _), Self::Patch(right, _))
            | (Self::Recorded(left, _), Self::Recorded(right, _)) => left == right,
            (Self::Nested(left, a), Self::Nested(right, b)) => left == right && a.same_patch(b),
            _ => false,
        }
    }

    /// Whether `other` is the same row, possibly redrawn: a commit's label
    /// can change between refreshes, such as when its abbreviation grows.
    fn same_row(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Commit(left), Self::Commit(right)) => left.hash == right.hash,
            (Self::Step(left), Self::Step(right)) => left.position == right.position,
            _ => self == other,
        }
    }

    fn is_file(&self) -> bool {
        match self {
            Self::File(_) => true,
            Self::Nested(_, row) => row.is_file(),
            _ => false,
        }
    }

    /// The hash of the commit the row is of, in this repository or a
    /// submodule.
    fn hash(&self) -> Option<&str> {
        match self {
            Self::Commit(commit) => Some(&commit.hash),
            Self::Step(step) => step.hash.as_deref(),
            Self::Nested(_, row) => row.hash(),
            _ => None,
        }
    }

    /// The text of a row describing an operation in progress.
    fn label(&self) -> Option<&crate::operation::Text> {
        match self {
            Self::Commit(commit) => Some(&commit.label),
            Self::Step(step) => Some(&step.label),
            Self::Nested(_, row) => row.label(),
            _ => None,
        }
    }
}
#[derive(Clone)]
struct Row {
    preview: Option<crate::images::Row>,
    key: RowKey,
    /// Only the indentation of rows that show their key's label.
    text: String,
    color: Option<Color>,
}

impl Row {
    fn line(&self) -> Line<'static> {
        let mut line = if let Some(label) = self.key.label() {
            Line::from([vec![Span::raw(self.text.clone())], label.spans()].concat())
        } else if let Some(color) = self.color {
            if self.key.is_file() || matches!(self.key, RowKey::Recorded(..)) {
                crate::ui::summary_line(&self.text)
            } else {
                Line::raw(self.text.clone())
            }
            .style(Style::default().fg(color))
        } else {
            crate::ansi::normalized_line(&self.text)
        };
        line.spans = crate::ansi::display_spans(line.spans);
        line
    }
}

/// Rows along with the widest one's display width. Rows can only be added
/// through `push`, which keeps the width current, so drawing never has to
/// render every row to find it.
#[derive(Default)]
struct Rows {
    rows: Vec<Row>,
    width: usize,
}

impl Rows {
    fn push(&mut self, row: Row) {
        self.width = self.width.max(row.line().width());
        self.rows.push(row);
    }
    fn clear(&mut self) {
        self.rows.clear();
        self.width = 0;
    }
    fn width(&self) -> usize {
        self.width
    }
}

impl std::ops::Deref for Rows {
    type Target = [Row];
    fn deref(&self) -> &[Row] {
        &self.rows
    }
}

impl<'a> IntoIterator for &'a Rows {
    type Item = &'a Row;
    type IntoIter = std::slice::Iter<'a, Row>;
    fn into_iter(self) -> Self::IntoIter {
        self.rows.iter()
    }
}

#[cfg(test)]
impl From<Vec<Row>> for Rows {
    fn from(rows: Vec<Row>) -> Self {
        let mut result = Self::default();
        for row in rows {
            result.push(row);
        }
        result
    }
}

struct RecordedSubmodule {
    commits: (String, String),
    view: Result<Box<crate::app::App>, String>,
}

#[derive(Default)]
pub struct StatusView {
    recorded_submodules: HashMap<Key, RecordedSubmodule>,
    submodules: HashMap<Key, StatusView>,
    images_enabled: bool,
    root: PathBuf,
    snapshot: Snapshot,
    collapsed: HashSet<Group>,
    commits_collapsed: bool,
    steps_collapsed: bool,
    patches: HashMap<Key, String>,
    fingerprints: HashMap<Key, u64>,
    #[cfg(test)]
    patch_reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    stat_reads: std::cell::Cell<usize>,
    rows: Rows,
    pub show_stat: bool,
    code_stats: bool,
    /// Ordinary statistics, which code counts replace once read.
    stats: HashMap<Key, Stat>,
    code_counts: crate::code_stats::BackgroundCounts<Key>,
    stat_unit: crate::diff_stats::Unit,
    text_counts: crate::code_stats::BackgroundCounts<Key, crate::diff_stats::TextCounts>,
    expanded_folds: HashSet<Key>,
    collapsed_files: HashSet<Key>,
    stat_bookmark: Option<Row>,
    pub cursor: usize,
    offset: usize,
    pub horizontal: u16,
    horizontal_max: u16,
    pub height: usize,
    pub origin: u16,
    pub bisect_button: Option<Rect>,
    pub error: Option<String>,
    // Whether `error` came from a refresh, which a later successful refresh
    // resolves. Errors from actions stay until the next action.
    refresh_failed: bool,
    unloaded: bool,
    /// A submodule's view, nested in its parent's. Its commits would open
    /// in the parent's Show, so it leaves out operations in progress.
    nested: bool,
    /// The operations in progress in `root`, once it is found.
    operations: Option<crate::operation::Reader>,
}
impl StatusView {
    pub(crate) fn selected_row_key(&self) -> Option<&RowKey> {
        self.rows.get(self.cursor).map(|row| &row.key)
    }

    pub fn editor_target(&self) -> Result<crate::editor::Target, String> {
        self.editor_target_for(self.selected_row_key().ok_or("No file selected")?)
    }

    fn editor_target_for(&self, row: &RowKey) -> Result<crate::editor::Target, String> {
        if let RowKey::Nested(key, row) = row {
            return self.submodules[key].editor_target_for(row);
        }
        if let RowKey::Recorded(key, row) = row {
            return self.recorded_submodules[key]
                .view
                .as_ref()
                .map_err(Clone::clone)?
                .show_editor_target(*row);
        }
        let (key, source) = match row {
            RowKey::File(key) => (key, 0),
            RowKey::Patch(key, source) => (key, *source),
            _ => return Err("No file selected".to_owned()),
        };
        Ok(crate::editor::Target::from_patch(
            self.root.clone(),
            key.path.clone(),
            self.patches.get(key).map(String::as_str).unwrap_or(""),
            source,
            matches!(
                key.group,
                Group::Unstaged | Group::Untracked | Group::Conflicts
            ),
            crate::editor::Textconv::Disabled,
        ))
    }

    /// Blame the selected file or patch line in the `date` style.
    pub fn blame(&self, date: Option<&str>) -> Result<crate::app::App, String> {
        let row = self.rows.get(self.cursor).ok_or("No file selected")?;
        self.blame_row(&row.key, date)
    }

    fn blame_row(&self, row: &RowKey, date: Option<&str>) -> Result<crate::app::App, String> {
        use crate::{
            blame,
            git::{self, Repository, Version},
        };

        let (key, source) = match row {
            RowKey::Nested(key, row) => return self.submodules[key].blame_row(row, date),
            RowKey::Recorded(key, row) => {
                return self.recorded_submodules[key]
                    .view
                    .as_ref()
                    .map_err(Clone::clone)?
                    .show_blame(*row, date);
            }
            RowKey::File(key) => (key, None),
            RowKey::Patch(key, source) => (key, Some(*source)),
            _ => return Err("No file selected".into()),
        };
        let entry = self
            .snapshot
            .entries
            .iter()
            .find(|entry| entry.key == *key)
            .ok_or("No file selected")?;
        if entry.submodule_state().is_some() {
            return Err("Select a file inside the submodule to blame".into());
        }
        let repository = Repository::checked_out(self.root.clone());
        let (old, new) = match key.group {
            Group::Staged => (
                (!self.snapshot.initial).then(|| Version::Revision(self.snapshot.oid.clone())),
                Version::Index,
            ),
            Group::Unstaged => (Some(Version::Index), Version::Worktree),
            Group::Untracked => (None, Version::Untracked),
            Group::Conflicts => (None, Version::Worktree),
        };
        let path = git::path_bytes(&entry.raw_path);
        if let Some(source) = source {
            let patch = self.patches.get(key).ok_or("No patch selected")?;
            return blame::load_patch(
                if key.group == Group::Conflicts {
                    blame::PatchSides::Conflict
                } else {
                    blame::PatchSides::Pair { old, new }
                },
                false,
                patch,
                source,
                &path,
                repository,
                date,
            );
        }
        if key.group == Group::Conflicts {
            // An unmerged porcelain record lists the base, ours, theirs,
            // and working-tree modes. A zero mode means that side is absent.
            let mut modes = entry.record.split(' ').skip(4);
            let version = match std::array::from_fn(|_| modes.next()) {
                [Some("000000"), Some("000000"), Some("000000")] => {
                    return Err("No version of this file to blame".into());
                }
                [Some("000000"), Some(_), Some("000000")] => Version::ConflictStage(3),
                [Some(_), _, Some("000000")] => Version::ConflictStage(2),
                _ => Version::Worktree,
            };
            return blame::load_version_at_line(version, false, 1, &path, repository, date);
        }
        let deleted = entry
            .record
            .split(' ')
            .nth(1)
            .is_some_and(|xy| match key.group {
                Group::Staged => xy.starts_with('D'),
                Group::Unstaged => xy.ends_with('D'),
                _ => false,
            });
        let version = if deleted {
            old.ok_or("No earlier version of the file")?
        } else {
            new
        };
        blame::load_version_at_line(version, false, 1, &path, repository, date)
    }

    /// The selected row, for its menu.
    pub(crate) fn item(&self) -> Option<crate::item_actions::Item> {
        let mut item = self.row_item(self.selected_row_key()?)?;
        // Commits of submodules only have their hash to copy.
        if self.selected_commit().is_some() {
            item.texts.clear();
            item.commit = true;
            item.opens = true;
        }
        Some(item)
    }

    fn row_item(&self, row: &RowKey) -> Option<crate::item_actions::Item> {
        use crate::{
            git::path_bytes,
            item_actions::{Item, Kind},
        };
        const FOLD: Option<&str> = Some("Fold / expand");
        let (key, source) = match row {
            RowKey::Nested(key, row) => {
                let item = self.submodules.get(key)?.row_item(row)?;
                return Some(item.inside(&path_bytes(&key.path)));
            }
            RowKey::Recorded(key, row) => {
                let view = self.recorded_submodules.get(key)?.view.as_ref().ok()?;
                let mut item = view.show_path_item(*row, &crate::path_groups::Cursor::default())?;
                item.group = Some(key.group);
                return Some(item.inside(&path_bytes(&key.path)));
            }
            RowKey::Commits => {
                let mut item = Item::new("Commits".into(), Kind::Other);
                item.fold = FOLD;
                return Some(item);
            }
            RowKey::Steps => {
                let mut item = Item::new("Rebase steps".into(), Kind::Other);
                item.fold = FOLD;
                return Some(item);
            }
            RowKey::Step(step) => {
                let mut item = Item::new(step.label.to_string(), Kind::Other);
                item.texts
                    .extend(step.hash.iter().map(|hash| ("hash".into(), hash.clone())));
                return Some(item);
            }
            RowKey::Commit(commit) => {
                let mut item = Item::new(commit.label.to_string(), Kind::Other);
                item.texts.push(("hash".into(), commit.hash.clone()));
                return Some(item);
            }
            RowKey::Group(group) => {
                let mut item = Item::new(group.title().into(), Kind::Other);
                let mut entries = self.snapshot.entries.iter();
                item.fold = FOLD.filter(|_| entries.any(|entry| entry.key.group == *group));
                return Some(item);
            }
            RowKey::File(key) => (key, None),
            RowKey::Patch(key, source) => (key, Some(*source)),
        };
        let mut entries = self.snapshot.entries.iter();
        let entry = entries.find(|entry| entry.key == *key)?;
        let submodule = entry.submodule_state().is_some();
        let kind = if submodule { Kind::Other } else { Kind::File };
        let mut item = Item::of_path(path_bytes(&entry.raw_path).into_owned(), kind);
        item.fold = FOLD;
        item.blamable = !submodule;
        item.history = self.row_history(row).ok();
        item.group = Some(key.group);
        if !submodule {
            item.within_file = source.is_some();
            // Deleted lines have no number in the version shown.
            if let (Some(source), Some(patch)) = (source, self.patches.get(key)) {
                let position = crate::blame::patch_position(patch, source);
                item.line = position.and_then(|(parent, line)| parent.is_none().then_some(line));
                let text = patch.lines().nth(source).unwrap_or_default().to_owned();
                item.patch_line = Some((position, text));
            }
        }
        Some(item)
    }

    /// The history of the selected file.
    pub(crate) fn path_history(&self) -> Result<crate::blame::PathHistory, String> {
        self.row_history(self.selected_row_key().ok_or("Select a file")?)
    }

    fn row_history(&self, row: &RowKey) -> Result<crate::blame::PathHistory, String> {
        let key = match row {
            RowKey::Nested(key, row) => return self.submodules[key].row_history(row),
            RowKey::Recorded(key, row) => {
                return self.recorded_submodules[key]
                    .view
                    .as_ref()
                    .map_err(Clone::clone)?
                    .show_path_history(*row, &crate::path_groups::Cursor::default());
            }
            RowKey::File(key) | RowKey::Patch(key, _) => key,
            _ => return Err("Select a file".into()),
        };
        let entry = self
            .snapshot
            .entries
            .iter()
            .find(|entry| entry.key == *key)
            .ok_or("Select a file")?;
        // Changes on top of a staged rename are of a file with no commits yet.
        let original = entry.raw_original.as_ref().or_else(|| {
            (self.snapshot.entries.iter())
                .find(|other| other.key.group == Group::Staged && other.raw_path == entry.raw_path)?
                .raw_original
                .as_ref()
        });
        let versions: Vec<_> = std::iter::once(&entry.raw_path)
            .chain(original)
            .map(|path| {
                let path = crate::git::path_bytes(path).into_owned();
                (crate::git::Version::Worktree, path)
            })
            .collect();
        Ok(crate::blame::PathHistory {
            versions,
            repository: Some(crate::git::Repository::checked_out(self.root.clone())),
        })
    }

    fn load_submodule(&self, key: &Key) -> Result<Self, String> {
        let root = self.root.join(&key.path);
        if !root.join(".git").exists() {
            return Err(format!(
                "Submodule {} is not initialized locally",
                key.path.display()
            ));
        }
        let mut child = Self {
            root,
            // Like Show, nested views open as summaries; files expand individually.
            show_stat: true,
            code_stats: self.code_stats,
            stat_unit: self.stat_unit,
            images_enabled: self.images_enabled,
            nested: true,
            ..Self::default()
        };
        child.refresh()?;
        Ok(child)
    }
    pub fn summary(&self) -> WorkingTreeSummary {
        self.snapshot.summary()
    }

    /// The staged then unstaged statistics shown for a path.
    #[cfg(test)]
    pub(crate) fn code_stats_for(&self, path: &str) -> Vec<String> {
        [Group::Staged, Group::Unstaged]
            .into_iter()
            .filter_map(|group| {
                self.stat(&Key {
                    group,
                    path: path.into(),
                })
            })
            .collect()
    }

    pub fn load() -> Result<Self, String> {
        let mut view = Self::default();
        view.refresh()?;
        Ok(view)
    }
    /// A view whose first load failed; refreshing retries it.
    pub fn unavailable(error: String) -> Self {
        Self {
            error: Some(error),
            refresh_failed: true,
            unloaded: true,
            ..Self::default()
        }
    }
    fn patch(&self, entry: &Entry) -> Result<String, String> {
        #[cfg(test)]
        self.patch_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if entry.key.group == Group::Untracked {
            return crate::git::show_untracked_in(&self.root, &entry.raw_path);
        }
        let mut command = self.diff_command(entry);
        command.args(["--color=always", "--full-index", "--submodule=short"]);
        self.diff_paths(&mut command, entry);
        let output = command.output().map_err(|error| error.to_string())?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
        }
        crate::git::format_output(output.stdout)
    }
    fn diff_command(&self, entry: &Entry) -> Command {
        diff_command_in(&self.root, entry)
    }
    fn diff_paths(&self, command: &mut Command, entry: &Entry) {
        command.arg("--").arg(&entry.raw_path);
        if let Some(original) = &entry.raw_original {
            command.arg(original);
        }
    }
    fn load_stats(
        &self,
        snapshot: &Snapshot,
        failed: &mut HashSet<Key>,
    ) -> Result<HashMap<Key, Stat>, String> {
        let mut stats = HashMap::new();
        for entry in snapshot
            .entries
            .iter()
            .filter(|entry| entry.key.group == Group::Untracked)
        {
            let detail = match untracked_stats(&self.root.join(&entry.raw_path)) {
                Ok(detail) => detail,
                Err(error) => {
                    failed.insert(entry.key.clone());
                    Stat::Detail(format!("statistics unavailable: {error}"))
                }
            };
            stats.insert(entry.key.clone(), detail);
        }
        for group in [Group::Staged, Group::Unstaged, Group::Conflicts] {
            let entries: Vec<_> = snapshot
                .entries
                .iter()
                .filter(|entry| entry.key.group == group)
                .collect();
            let Some(first) = entries.first() else {
                continue;
            };
            #[cfg(test)]
            self.stat_reads.set(self.stat_reads.get() + 1);
            let mut command = self.diff_command(first);
            // One repository-wide numstat per group avoids spawning Git for
            // every file. Read rename destinations from the NUL-delimited data.
            command.args(["--numstat", "-z", "--"]);
            let output = command.output().map_err(|error| error.to_string())?;
            if !output.status.success() {
                return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
            }
            let mut totals = HashMap::<PathBuf, (usize, usize, bool)>::new();
            let mut records = output.stdout.split(|&byte| byte == 0);
            while let Some(record) = records.next() {
                let mut fields = record.splitn(3, |&byte| byte == b'\t');
                let (Some(a), Some(d), Some(mut path)) =
                    (fields.next(), fields.next(), fields.next())
                else {
                    continue;
                };
                if path.is_empty() {
                    records.next();
                    path = records.next().ok_or("Missing numstat rename destination")?;
                }
                let total = totals.entry(raw_path(path)).or_default();
                if a == b"-" || d == b"-" {
                    total.2 = true;
                } else {
                    total.0 += String::from_utf8_lossy(a)
                        .parse::<usize>()
                        .map_err(|error| error.to_string())?;
                    total.1 += String::from_utf8_lossy(d)
                        .parse::<usize>()
                        .map_err(|error| error.to_string())?;
                }
            }
            for entry in entries {
                let (added, deleted, binary) =
                    totals.get(&entry.key.path).copied().unwrap_or_default();
                stats.insert(
                    entry.key.clone(),
                    if binary {
                        Stat::Detail("binary".into())
                    } else {
                        Stat::Text(crate::code_stats::Counts {
                            additions: added,
                            deletions: deleted,
                        })
                    },
                );
            }
        }
        Ok(stats)
    }

    /// The statistics shown for a file: its code counts once read, if enabled.
    fn stat(&self, key: &Key) -> Option<String> {
        let stats = self.stats.get(key)?;
        let Stat::Text(lines) = stats else {
            return Some(stats.to_string());
        };
        if self.stat_unit == crate::diff_stats::Unit::Lines {
            let counts = self
                .code_counts
                .get(key)
                .filter(|_| self.code_stats)
                .unwrap_or(*lines);
            return Some(Stat::Text(counts).to_string());
        }
        Some(if *lines == crate::code_stats::Counts::default() {
            stats.to_string()
        } else if let Some(counts) = self
            .text_counts
            .get(key)
            .and_then(|counts| counts.get(self.stat_unit))
        {
            counts.to_string()
        } else if key.group != Group::Conflicts && self.text_counts.missing(key) {
            "counting…".into()
        } else {
            "statistics unavailable".into()
        })
    }

    fn request_text_counts(&mut self) {
        if self.stat_unit == crate::diff_stats::Unit::Lines || self.text_counts.counting() {
            return;
        }
        let entries: Vec<_> = self.snapshot.entries.iter().filter(|entry| {
            let key = &entry.key;
            key.group != Group::Conflicts
                && matches!(self.stats.get(key), Some(Stat::Text(counts)) if *counts != Default::default())
                && self.text_counts.missing(key)
        }).cloned().collect();
        let keys = entries.iter().map(|entry| entry.key.clone()).collect();
        let root = self.root.clone();
        #[cfg(test)]
        let patch_reads = self.patch_reads.clone();
        self.text_counts.spawn(keys, move |cancel| {
            let repository = crate::git::Repository::checked_out(root.clone());
            let is_submodule = |entry: &Entry| {
                entry.key.group != Group::Untracked && entry.submodule_state().is_some()
            };
            let mut eligible = patch_stats_eligible(&root, &entries, &repository, true);
            eligible.retain(|entry| !is_submodule(entry));
            let patches = read_stat_patches(
                &root,
                &eligible,
                cancel,
                #[cfg(test)]
                &patch_reads,
            );
            let counts: HashMap<_, _> = patches
                .into_iter()
                .map(|(key, patch)| {
                    let counts = crate::diff_stats::count(&patch);
                    (key, counts)
                })
                .collect();
            entries
                .iter()
                .map(|entry| {
                    if is_submodule(entry) {
                        Some(crate::diff_stats::TextCounts::default())
                    } else {
                        counts.get(&entry.key).copied().flatten()
                    }
                })
                .collect()
        });
    }

    /// Count code in files that changed since their last count, off the UI thread.
    fn request_code_counts(&mut self) {
        if !self.code_stats || self.code_counts.counting() {
            return;
        }
        let entries: Vec<_> = self
            .snapshot
            .entries
            .iter()
            .filter(|entry| {
                // Combined conflict patches cannot be classified.
                entry.key.group != Group::Conflicts
                    && self.stats.contains_key(&entry.key)
                    && self.code_counts.missing(&entry.key)
            })
            .cloned()
            .collect();
        let keys = entries.iter().map(|entry| entry.key.clone()).collect();
        let root = self.root.clone();
        #[cfg(test)]
        let patch_reads = self.patch_reads.clone();
        self.code_counts.spawn(keys, move |cancel| {
            code_counts(
                &root,
                &entries,
                cancel,
                #[cfg(test)]
                &patch_reads,
            )
        });
    }

    /// Show code counts as they complete, in submodules too.
    pub fn poll_code_counts(&mut self) -> bool {
        let mut changed = false;
        for child in self.submodules.values_mut() {
            changed |= child.poll_code_counts();
        }
        for child in self.recorded_submodules.values_mut() {
            if let Ok(view) = &mut child.view {
                changed |= view.poll_code_counts();
            }
        }
        changed |= self.code_counts.poll();
        changed |= self.text_counts.poll();
        if changed {
            self.rebuild();
            // Count files that changed during this count.
            self.request_code_counts();
            self.request_text_counts();
        }
        changed
    }

    pub fn counting_code(&self) -> bool {
        self.code_stats
            && (self.code_counts.counting()
                || self.submodules.values().any(StatusView::counting_code))
    }

    /// Wait for code counts, as if `poll_code_counts` ran once they completed.
    #[cfg(test)]
    pub fn settle_code_counts(&mut self) {
        let mut changed = false;
        for child in self.submodules.values_mut() {
            changed |= child.counting_code();
            child.settle_code_counts();
        }
        loop {
            changed |= self.code_counts.settle();
            if !changed {
                break;
            }
            self.rebuild();
            self.request_code_counts();
            changed = false;
        }
    }

    pub fn set_code_stats(&mut self, enabled: bool) {
        if self.code_stats == enabled {
            return;
        }
        self.code_stats = enabled;
        self.code_counts = Default::default();
        for child in self.submodules.values_mut() {
            child.set_code_stats(enabled);
        }
        self.request_code_counts();
        self.rebuild();
    }
    pub fn set_stat_unit(&mut self, unit: crate::diff_stats::Unit) {
        if self.stat_unit == unit {
            return;
        }
        self.stat_unit = unit;
        for child in self.submodules.values_mut() {
            child.set_stat_unit(unit);
        }
        for child in self.recorded_submodules.values_mut() {
            if let Ok(view) = &mut child.view {
                view.set_stat_unit(unit);
            }
        }
        self.request_text_counts();
        self.rebuild();
    }
    pub fn toggle_stat(&mut self) {
        if self.unloaded {
            // Keep the load error visible; the next refresh applies the mode.
            self.show_stat = !self.show_stat;
            return;
        }
        let current = self.rows.get(self.cursor).cloned();
        if !self.show_stat {
            self.stat_bookmark = current.clone();
            self.expanded_folds.clear();
            self.collapsed_files.clear();
        }
        let next_stat = !self.show_stat;
        let mut patches = self.patches.clone();
        if !next_stat {
            for entry in &self.snapshot.entries {
                if !Self::fold_by_default(entry) && !patches.contains_key(&entry.key) {
                    match self.patch(entry) {
                        Ok(patch) => {
                            patches.insert(entry.key.clone(), patch);
                        }
                        Err(error) => {
                            self.error = Some(error);
                            self.refresh_failed = false;
                            return;
                        }
                    }
                }
            }
            if let Some(Row {
                key: RowKey::File(key) | RowKey::Patch(key, _),
                ..
            }) = &current
            {
                if patches.contains_key(key) {
                    self.expanded_folds.insert(key.clone());
                }
            }
        }
        self.patches = patches;
        self.show_stat = next_stat;
        self.error = None;
        self.rebuild();
        if self.show_stat {
            // Nested rows disappear with their outer submodule. Keep the
            // cursor on that summary so toggling back can restore its bookmark.
            if let Some(key) = current.as_ref().and_then(|row| row.key.outer_file()) {
                if let Some(index) = self
                    .rows
                    .iter()
                    .position(|row| row.key == RowKey::File(key.clone()))
                {
                    self.cursor = index;
                }
            }
        } else if let Some(Row {
            key: RowKey::File(key),
            ..
        }) = current
        {
            if let Some(bookmark) = &self.stat_bookmark {
                if bookmark.key.outer_file() == Some(&key) {
                    self.cursor = self
                        .rows
                        .iter()
                        .position(|row| {
                            row.key.same_patch(&bookmark.key)
                                && row.text == bookmark.text
                                && row.preview == bookmark.preview
                        })
                        .or_else(|| self.rows.iter().position(|row| row.key == bookmark.key))
                        .unwrap_or(self.cursor);
                }
            }
        }
    }
    fn fold_by_default(entry: &Entry) -> bool {
        // Status has no file filters, so fold lockfiles instead of hiding them.
        entry.submodule_state().is_some()
            || entry.key.group == Group::Untracked
            || crate::diff::is_lockfile(&entry.key.path.to_string_lossy())
    }
    // Ask Git for effective attributes in one batch, covering worktree/index
    // fallback, nested .gitattributes, info/attributes and global attributes.
    fn attributes(&self, snapshot: &Snapshot) -> Result<HashMap<PathBuf, u64>, String> {
        let mut paths: Vec<_> = snapshot
            .entries
            .iter()
            .filter(|entry| entry.key.group != Group::Untracked)
            .flat_map(|entry| std::iter::once(&entry.raw_path).chain(entry.raw_original.iter()))
            .collect();
        paths.sort_unstable();
        paths.dedup();
        if paths.is_empty() {
            return Ok(HashMap::new());
        }
        let mut input = Vec::new();
        for path in paths {
            input.extend_from_slice(path.as_os_str().as_encoded_bytes());
            input.push(0);
        }
        let output = crate::git::pipe_through_bytes(
            crate::git::read_command_in(&self.root).args(["check-attr", "--all", "-z", "--stdin"]),
            &input,
        )
        .ok_or("could not read Git attributes")?;
        let mut hashes = HashMap::<PathBuf, DefaultHasher>::new();
        let mut fields = output.split(|&byte| byte == 0);
        while let Some(path) = fields.next() {
            if path.is_empty() {
                break;
            }
            let name = fields.next().ok_or("Missing Git attribute name")?;
            let value = fields.next().ok_or("Missing Git attribute value")?;
            let hash = hashes.entry(raw_path(path)).or_default();
            name.hash(hash);
            value.hash(hash);
        }
        Ok(hashes
            .into_iter()
            .map(|(path, hash)| (path, hash.finish()))
            .collect())
    }

    // Porcelain includes the HEAD/index object IDs; metadata catches worktree
    // edits even when the XY status stays unchanged. Directories (submodules
    // and nested repositories) need fresh diffs because child edits need not
    // change the directory's metadata. Patches also depend on their context
    // lines, which + and - adjust.
    fn fingerprint(
        &self,
        entry: &Entry,
        attributes: &HashMap<PathBuf, u64>,
        context: u32,
    ) -> Option<u64> {
        let mut hash = DefaultHasher::new();
        context.hash(&mut hash);
        entry.record.hash(&mut hash);
        entry.raw_original.hash(&mut hash);
        let paths = std::iter::once(&entry.raw_path).chain(entry.raw_original.iter());
        for path in paths {
            attributes.get(path).hash(&mut hash);
            match std::fs::symlink_metadata(self.root.join(path)) {
                Ok(metadata) => {
                    if metadata.is_dir() {
                        return None;
                    }
                    metadata.len().hash(&mut hash);
                    metadata.modified().ok()?.hash(&mut hash);
                    metadata.permissions().readonly().hash(&mut hash);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        metadata.ctime().hash(&mut hash);
                        metadata.ctime_nsec().hash(&mut hash);
                        metadata.ino().hash(&mut hash);
                        metadata.mode().hash(&mut hash);
                    }
                    if metadata.file_type().is_symlink() {
                        std::fs::read_link(self.root.join(path))
                            .ok()?
                            .hash(&mut hash);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    "missing".hash(&mut hash);
                }
                Err(_) => return None,
            }
        }
        Some(hash.finish())
    }

    /// Reload from Git, returning whether anything shown may have changed.
    pub fn refresh(&mut self) -> Result<bool, String> {
        match self.reload() {
            Ok(_) if self.refresh_failed => {
                self.error = None;
                self.refresh_failed = false;
                Ok(true)
            }
            Ok(changed) => Ok(changed),
            Err(error) => {
                self.error = Some(error.clone());
                self.refresh_failed = true;
                Err(error)
            }
        }
    }
    fn reload(&mut self) -> Result<bool, String> {
        if self.root.as_os_str().is_empty() {
            self.root = crate::git::repository_root()?;
        }
        let mut snapshot = load_snapshot(&self.root)?;
        if !self.nested {
            let root = &self.root;
            let reader = self
                .operations
                .get_or_insert_with(|| crate::operation::Reader::new(root.clone()));
            snapshot.state = reader.state(snapshot.detached(), snapshot.changes());
            snapshot.checkout = reader.checkout(snapshot.detached());
        }
        let attributes = self.attributes(&snapshot)?;
        let context = crate::patch_options::effective_context(Some(&self.root));
        let mut fingerprints = HashMap::new();
        let mut patches = HashMap::new();
        let mut stats = HashMap::new();
        let mut changed = Snapshot::default();
        let mut failed = HashSet::new();
        for entry in &snapshot.entries {
            let fingerprint = self.fingerprint(entry, &attributes, context);
            let unchanged =
                fingerprint.is_some() && self.fingerprints.get(&entry.key).copied() == fingerprint;
            if let Some(fingerprint) = fingerprint {
                fingerprints.insert(entry.key.clone(), fingerprint);
            }
            if self.patches.contains_key(&entry.key)
                || (!self.show_stat && !Self::fold_by_default(entry))
            {
                let patch = if let Some(cached) = self.patches.get(&entry.key).filter(|_| unchanged)
                {
                    cached.clone()
                } else {
                    match self.patch(entry) {
                        Ok(patch) => patch,
                        Err(error) if entry.key.group == Group::Untracked => {
                            failed.insert(entry.key.clone());
                            format!("Patch unavailable: {error}\n")
                        }
                        Err(error) => return Err(error),
                    }
                };
                patches.insert(entry.key.clone(), patch);
            }
            if let Some(cached) = self.stats.get(&entry.key).filter(|_| unchanged) {
                stats.insert(entry.key.clone(), cached.clone());
            } else {
                changed.entries.push(entry.clone());
            }
        }
        stats.extend(self.load_stats(&changed, &mut failed)?);
        self.code_counts
            .invalidate(changed.entries.iter().map(|entry| &entry.key));
        self.text_counts.invalidate(
            changed
                .entries
                .iter()
                .map(|entry| &entry.key)
                .chain(self.stats.keys().filter(|key| !stats.contains_key(*key))),
        );
        // Retry failed reads even if file metadata has not changed.
        for key in failed {
            fingerprints.remove(&key);
        }
        let dirty = |key: &Key| {
            snapshot
                .entries
                .iter()
                .any(|entry| &entry.key == key && entry.dirty_submodule())
        };
        let mut changed_submodule = false;
        for (key, child) in &mut self.submodules {
            if dirty(key) {
                changed_submodule |= child.refresh()?;
            }
        }
        let mut loaded = Vec::new();
        for entry in &snapshot.entries {
            if entry.dirty_submodule()
                && patches.contains_key(&entry.key)
                && !self.submodules.contains_key(&entry.key)
            {
                loaded.push((entry.key.clone(), self.load_submodule(&entry.key)?));
            }
        }
        // Existing rows may refer to any current submodule until the rebuild
        // below, so only drop submodules once nothing can fail.
        self.submodules.retain(|key, _| dirty(key));
        let changed = self.unloaded
            || changed_submodule
            || !loaded.is_empty()
            || snapshot != self.snapshot
            || fingerprints != self.fingerprints
            || patches != self.patches
            || stats != self.stats;
        self.submodules.extend(loaded);
        self.stats = stats;
        self.fingerprints = fingerprints;
        self.expanded_folds.retain(|key| patches.contains_key(key));
        self.collapsed_files.retain(|key| patches.contains_key(key));
        self.snapshot = snapshot;
        self.patches = patches;
        self.unloaded = false;
        self.sync_recorded_submodules();
        self.request_code_counts();
        self.request_text_counts();
        self.rebuild();
        Ok(changed)
    }
    fn sync_recorded_submodules(&mut self) {
        let parent = crate::git::Repository::checked_out(self.root.clone());
        let mut previous = std::mem::take(&mut self.recorded_submodules);
        for entry in &self.snapshot.entries {
            if entry.submodule_state().is_none() {
                continue;
            }
            let Some(commits) = self.patches.get(&entry.key).and_then(|patch| {
                crate::diff::file_sections(patch)
                    .into_iter()
                    .find_map(|file| file.submodule)
            }) else {
                continue;
            };
            // Errors stay cached too, so refreshes don't rerun a failing Git
            // command; activating the error row retries.
            let cached = previous
                .remove(&entry.key)
                .filter(|child| child.commits == commits);
            let child = cached.unwrap_or_else(|| {
                let (old, new) = &commits;
                let view = crate::git::show_submodule(Some(&parent), &entry.raw_path, old, new)
                    .map(|(repository, text)| {
                        let mut view = Box::new(crate::app::App::submodule_diff(
                            repository,
                            old,
                            new,
                            text,
                            self.images_enabled,
                        ));
                        view.set_stat_unit(self.stat_unit);
                        view
                    });
                RecordedSubmodule { commits, view }
            });
            self.recorded_submodules.insert(entry.key.clone(), child);
        }
    }

    fn rebuild(&mut self) {
        let old = self.rows.get(self.cursor).cloned();
        let screen = self.cursor.saturating_sub(self.offset);
        self.rows.clear();
        let commits = &self.snapshot.state.commits;
        if !commits.is_empty() {
            self.rows.push(Row {
                key: RowKey::Commits,
                preview: None,
                text: format!(
                    "{} Commits ({})",
                    if self.commits_collapsed { "▶" } else { "▼" },
                    commits.len()
                ),
                color: Some(Color::Reset),
            });
        }
        for commit in commits.iter().filter(|_| !self.commits_collapsed) {
            self.rows.push(Row {
                key: RowKey::Commit(commit.clone()),
                preview: None,
                text: "  ".into(),
                color: None,
            });
        }
        if let Some(steps) = &self.snapshot.state.steps {
            self.rows.push(Row {
                key: RowKey::Steps,
                preview: None,
                text: format!(
                    "{} Rebase steps ({} done, {} remaining)",
                    if self.steps_collapsed { "▶" } else { "▼" },
                    steps.done,
                    steps.remaining
                ),
                color: Some(Color::Reset),
            });
            for step in steps.nearest.iter().filter(|_| !self.steps_collapsed) {
                self.rows.push(Row {
                    key: RowKey::Step(step.clone()),
                    preview: None,
                    text: "  ".into(),
                    color: None,
                });
            }
        }
        for group in [
            Group::Conflicts,
            Group::Staged,
            Group::Unstaged,
            Group::Untracked,
        ] {
            let entries: Vec<_> = self
                .snapshot
                .entries
                .iter()
                .filter(|entry| entry.key.group == group)
                .collect();
            if group == Group::Conflicts && entries.is_empty() {
                continue;
            }
            self.rows.push(Row {
                key: RowKey::Group(group),
                preview: None,
                text: format!(
                    "{} {} ({})",
                    if entries.is_empty() {
                        " "
                    } else if self.collapsed.contains(&group) {
                        "▶"
                    } else {
                        "▼"
                    },
                    group.title(),
                    entries.len()
                ),
                color: Some(if entries.is_empty() {
                    Color::Gray
                } else {
                    Color::Reset
                }),
            });
            if self.collapsed.contains(&group) {
                continue;
            }
            for entry in entries {
                let expanded = self.patches.contains_key(&entry.key)
                    && ((!self.show_stat
                        && !Self::fold_by_default(entry)
                        && !self.collapsed_files.contains(&entry.key))
                        || self.expanded_folds.contains(&entry.key));
                let path = crate::diff::display_path(&crate::git::path_bytes(&entry.key.path));
                let name = match &entry.original {
                    Some(original) => format!("{original} → {path}"),
                    None => path,
                };
                let detail = self
                    .stat(&entry.key)
                    .map(|stats| format!(" | {stats}"))
                    .unwrap_or_default();
                self.rows.push(Row {
                    key: RowKey::File(entry.key.clone()),
                    text: format!(
                        "  {} {}  {}{}",
                        if expanded { "▼" } else { "▶" },
                        if entry.dirty_submodule() {
                            "dirty submodule"
                        } else {
                            &entry.label
                        },
                        name,
                        detail
                    ),
                    color: Some(Color::Reset),
                    preview: None,
                });
                if let Some(patch) = self.patches.get(&entry.key).filter(|_| expanded) {
                    for (index, line) in patch.lines().enumerate() {
                        self.rows.push(Row {
                            key: RowKey::Patch(entry.key.clone(), index),
                            text: line.to_owned(),
                            color: None,
                            preview: None,
                        });
                        if self.images_enabled
                            && crate::images::is_binary(&crate::ansi::plain(line))
                        {
                            for (label, source) in crate::images::sources(
                                patch,
                                &entry.key.path,
                                &self.root,
                                matches!(entry.key.group, Group::Unstaged | Group::Untracked),
                            ) {
                                self.rows.push(Row {
                                    key: RowKey::Patch(entry.key.clone(), index),
                                    text: format!("{label} image"),
                                    color: None,
                                    preview: None,
                                });
                                for y in 0..crate::images::HEIGHT {
                                    self.rows.push(Row {
                                        key: RowKey::Patch(entry.key.clone(), index),
                                        text: String::new(),
                                        color: None,
                                        preview: Some(crate::images::Row {
                                            source: source.clone(),
                                            row: y,
                                        }),
                                    });
                                }
                            }
                        }
                    }
                    if let Some(child) = self.recorded_submodules.get(&entry.key) {
                        match &child.view {
                            Ok(view) => {
                                for (index, row) in view.show_rows.iter().enumerate() {
                                    self.rows.push(Row {
                                        key: RowKey::Recorded(entry.key.clone(), index),
                                        text: format!("    {}", row.text),
                                        color: row.summary.then_some(Color::Reset),
                                        preview: row.preview.clone(),
                                    });
                                }
                            }
                            Err(error) => self.rows.push(Row {
                                key: RowKey::Recorded(entry.key.clone(), 0),
                                text: format!("    {error}"),
                                color: None,
                                preview: None,
                            }),
                        }
                    }
                    if let Some(child) = self.submodules.get(&entry.key) {
                        for row in &child.rows {
                            self.rows.push(Row {
                                key: RowKey::Nested(entry.key.clone(), Box::new(row.key.clone())),
                                text: format!("    {}", row.text),
                                color: row.color,
                                preview: row.preview.clone(),
                            });
                        }
                    }
                }
            }
        }
        let position = old.as_ref().and_then(|old| {
            if let Some(index) = self
                .rows
                .iter()
                .enumerate()
                .filter(|(_, row)| {
                    row.key.same_patch(&old.key)
                        && row.text == old.text
                        && row.preview == old.preview
                })
                .min_by_key(|(index, _)| index.abs_diff(self.cursor))
                .map(|(index, _)| index)
            {
                return Some(index);
            }
            if let RowKey::Patch(key, _) | RowKey::Recorded(key, _) = &old.key {
                self.rows
                    .iter()
                    .position(|row| row.key == old.key)
                    .or_else(|| {
                        self.rows
                            .iter()
                            .position(|row| row.key == RowKey::File(key.clone()))
                    })
            } else {
                self.rows.iter().position(|row| row.key.same_row(&old.key))
            }
        });
        self.cursor = position.unwrap_or(self.cursor.min(self.rows.len().saturating_sub(1)));
        self.offset = self.cursor.saturating_sub(screen);
    }
    pub fn move_by(&mut self, delta: isize) {
        self.cursor = self
            .cursor
            .saturating_add_signed(delta)
            .min(self.rows.len().saturating_sub(1));
    }
    pub fn bottom(&mut self) {
        self.cursor = self.rows.len().saturating_sub(1);
    }
    pub fn toggle(&mut self) {
        let Some(row) = self.rows.get(self.cursor) else {
            return;
        };
        match row.key.clone() {
            // Enter opens the commit in Show instead.
            RowKey::Commit(_) | RowKey::Step(_) => {}
            RowKey::Steps => self.steps_collapsed = !self.steps_collapsed,
            RowKey::Commits => self.commits_collapsed = !self.commits_collapsed,
            RowKey::Nested(key, nested) => {
                let child = self.submodules.get_mut(&key).unwrap();
                if let Some(index) = child.rows.iter().position(|row| row.key == *nested) {
                    child.cursor = index;
                    child.toggle();
                    let target = child
                        .rows
                        .get(child.cursor)
                        .map(|row| RowKey::Nested(key, Box::new(row.key.clone())));
                    self.error = child.error.clone();
                    self.refresh_failed = false;
                    self.rebuild();
                    if let Some(index) =
                        target.and_then(|target| self.rows.iter().position(|row| row.key == target))
                    {
                        self.cursor = index;
                    }
                }
                return;
            }
            RowKey::Recorded(key, index) => {
                let Ok(view) = &mut self.recorded_submodules.get_mut(&key).unwrap().view else {
                    self.recorded_submodules.remove(&key);
                    self.sync_recorded_submodules();
                    self.rebuild();
                    return;
                };
                view.show_cursor = index;
                view.status = None;
                view.toggle_show_file();
                self.error = view.status.clone();
                self.refresh_failed = false;
                let target = RowKey::Recorded(key, view.show_cursor);
                self.rebuild();
                if let Some(index) = self.rows.iter().position(|row| row.key == target) {
                    self.cursor = index;
                }
                return;
            }
            RowKey::Group(group) => {
                if !self
                    .snapshot
                    .entries
                    .iter()
                    .any(|entry| entry.key.group == group)
                {
                    return;
                }
                if !self.collapsed.remove(&group) {
                    self.collapsed.insert(group);
                }
            }
            RowKey::File(key) | RowKey::Patch(key, _) => {
                let Some(entry) = self.snapshot.entries.iter().find(|entry| entry.key == key)
                else {
                    return;
                };
                let expand = if !self.show_stat && !Self::fold_by_default(entry) {
                    self.expanded_folds.remove(&key);
                    if self.collapsed_files.remove(&key) {
                        !self.patches.contains_key(&key)
                    } else {
                        self.collapsed_files.insert(key.clone());
                        false
                    }
                } else if self.expanded_folds.remove(&key) {
                    false
                } else {
                    self.expanded_folds.insert(key.clone());
                    !self.patches.contains_key(&key)
                };
                if expand {
                    if let Some(entry) = self.snapshot.entries.iter().find(|entry| entry.key == key)
                    {
                        if entry.dirty_submodule() && !self.submodules.contains_key(&key) {
                            match self.load_submodule(&key) {
                                Ok(child) => {
                                    self.submodules.insert(key.clone(), child);
                                }
                                Err(error) => {
                                    self.expanded_folds.remove(&key);
                                    self.error = Some(error);
                                    self.refresh_failed = false;
                                    return;
                                }
                            }
                        }
                        match self.patch(entry) {
                            Ok(patch) => {
                                self.patches.insert(key.clone(), patch);
                                self.sync_recorded_submodules();
                            }
                            Err(error) => {
                                self.expanded_folds.remove(&key);
                                self.error = Some(error);
                                self.refresh_failed = false;
                                return;
                            }
                        }
                    }
                }
                self.cursor = self
                    .rows
                    .iter()
                    .position(|row| row.key == RowKey::File(key.clone()))
                    .unwrap_or(self.cursor);
            }
        }
        self.error = None;
        self.rebuild();
    }
    /// The commit on the selected row, which Enter opens in Show.
    pub fn selected_commit(&self) -> Option<&str> {
        match &self.rows.get(self.cursor)?.key {
            key @ (RowKey::Commit(_) | RowKey::Step(_)) => key.hash(),
            _ => None,
        }
    }
    /// The hash of the commit on the selected row, also inside a submodule.
    pub(crate) fn selected_hash(&self) -> Option<&str> {
        self.rows.get(self.cursor)?.key.hash()
    }
    /// Select the clicked row, expanding it if folded. Commits open only
    /// with Enter, so a click never leaves Status.
    pub fn click(&mut self, y: u16) {
        if self.select_at(y) && self.folded(&self.rows[self.cursor].key) {
            self.toggle();
        }
    }
    /// Select the row at a screen position, without acting on it.
    pub(crate) fn select_at(&mut self, y: u16) -> bool {
        let Some(relative) = y.checked_sub(self.origin).map(usize::from) else {
            return false;
        };
        let index = self.offset + relative;
        let shown = index < self.rows.len() && relative < self.height;
        if shown {
            self.cursor = index;
        }
        shown
    }
    /// Whether a row is a collapsed section or file that a click expands.
    fn folded(&self, key: &RowKey) -> bool {
        match key {
            RowKey::Group(group) => self.collapsed.contains(group),
            RowKey::Commits => self.commits_collapsed,
            RowKey::Steps => self.steps_collapsed,
            RowKey::File(file) => !self.rows.iter().any(
                |row| matches!(&row.key, RowKey::Patch(k, _) | RowKey::Nested(k, _) if k == file),
            ),
            RowKey::Commit(_) | RowKey::Step(_) | RowKey::Patch(_, _) => false,
            RowKey::Recorded(file, index) => self.recorded_submodules[file]
                .view
                .as_ref()
                .is_ok_and(|view| view.show_rows[*index].folded),
            RowKey::Nested(file, nested) => self
                .submodules
                .get(file)
                .is_some_and(|child| child.folded(nested)),
        }
    }
    pub fn enable_images(&mut self, enabled: bool) {
        if self.images_enabled != enabled {
            self.images_enabled = enabled;
            for child in self.submodules.values_mut() {
                child.enable_images(enabled);
            }
            for child in self.recorded_submodules.values_mut() {
                if let Ok(view) = &mut child.view {
                    view.set_images_enabled(enabled);
                }
            }
            self.rebuild();
        }
    }

    pub fn pan(&mut self, right: bool) {
        self.horizontal = if right {
            self.horizontal.saturating_add(4).min(self.horizontal_max)
        } else {
            self.horizontal.saturating_sub(4)
        };
    }

    pub fn can_pan(&self) -> bool {
        self.horizontal_max > 0
    }

    #[cfg(test)]
    pub fn draw(&mut self, frame: &mut Frame, area: Rect) {
        self.draw_with_images(
            frame,
            area,
            &mut crate::images::Images::default(),
            &Keymap::default(),
        );
    }

    /// Whether the status snapshot offers a bisect graph.
    pub fn has_bisect(&self) -> bool {
        self.snapshot
            .state
            .operations
            .iter()
            .any(|operation| operation.action == Some(crate::operation::Action::Bisect))
    }

    /// The branch, upstream, and operations, with an optional action's span range.
    fn heading(&self, keys: &Keymap) -> (Vec<Span<'static>>, Option<std::ops::Range<usize>>) {
        if self.unloaded {
            return (vec![Span::raw("Working tree status unavailable")], None);
        }
        let snapshot = &self.snapshot;
        let mut heading = if snapshot.branch != "(detached)" {
            vec![Span::raw(snapshot.branch.clone())]
        } else if let Some(commit) = &snapshot.state.detached_at {
            let hash = |hash: &str| {
                crate::log_format::field_span(crate::log_format::Field::Hash, hash.to_owned())
            };
            let mut heading = vec![Span::raw("Detached HEAD at "), hash(commit)];
            if let Some(origin) = &snapshot.checkout.origin {
                if origin.moved {
                    heading.push(Span::raw(", from "));
                    heading.push(match origin.named {
                        true => Span::raw(origin.name.clone()),
                        false => hash(&origin.name),
                    });
                } else if origin.named {
                    heading.push(Span::raw(format!(" ({})", origin.name)));
                }
            }
            heading
        } else {
            vec![Span::raw("Detached HEAD")]
        };
        if snapshot.initial {
            heading.push(Span::raw(" · No commits yet"));
        }
        if !snapshot.upstream.is_empty() {
            // Git omits the counts when the upstream branch no longer exists.
            let ahead_behind = match snapshot.ahead_behind.as_str() {
                "" => "gone",
                ahead_behind => ahead_behind,
            };
            heading.push(Span::raw(format!(
                " → {} {ahead_behind}",
                snapshot.upstream
            )));
        }
        let mut bisect = None;
        if self.counting_code() {
            let key = keys.tag(Action::CodeStats);
            heading.push(Span::raw(format!(" · Code stats…{key}")));
        } else if self.code_stats {
            let key = keys.tag(Action::CodeStats);
            heading.push(Span::raw(format!(" · Code stats{key}")));
        }
        if self.stat_unit != crate::diff_stats::Unit::Lines {
            let unit = self.stat_unit.label();
            let progress = if self.text_counts.counting() {
                "…"
            } else {
                ""
            };
            let key = keys.tag(Action::StatUnit);
            heading.push(Span::raw(format!(" · {unit}{progress}{key}")));
        }
        for operation in &snapshot.state.operations {
            heading.push(Span::raw(" · "));
            let start = heading.len();
            heading.extend(operation.spans());
            if operation.action == Some(crate::operation::Action::Bisect) {
                heading.push(Span::raw(keys.tag(Action::Bisect)));
                for span in &mut heading[start..] {
                    span.style = span.style.add_modifier(Modifier::UNDERLINED);
                }
                bisect = Some(start..heading.len());
            }
        }
        if snapshot.entries.is_empty() {
            heading.push(Span::raw(" · Working tree clean"));
        }
        if let Some(sparse) = snapshot.checkout.sparse {
            heading.push(Span::raw(match sparse.percentage {
                Some(percentage) => format!(" · Sparse checkout, {percentage}% of files"),
                None => " · Sparse checkout".into(),
            }));
        }
        if snapshot.stashes > 0 {
            let plural = if snapshot.stashes == 1 { "" } else { "es" };
            heading.push(Span::raw(format!(" · {} stash{plural}", snapshot.stashes)));
        }
        (heading, bisect)
    }

    pub fn draw_with_images(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        images: &mut crate::images::Images,
        keys: &Keymap,
    ) {
        let (heading, bisect) = self.heading(keys);
        let heading = crate::ansi::display_spans(heading);
        self.bisect_button = bisect.and_then(|range| {
            let start: usize = heading[..range.start].iter().map(Span::width).sum();
            let width: usize = heading[range].iter().map(Span::width).sum();
            let available = usize::from(area.width).saturating_sub(start);
            (available > 0 && width > 0 && area.height > 0).then(|| {
                Rect::new(
                    area.x + start as u16,
                    area.y,
                    width.min(available) as u16,
                    1,
                )
            })
        });
        frame.render_widget(
            Paragraph::new(Line::from(heading))
                .style(Style::default().add_modifier(Modifier::BOLD)),
            Rect::new(area.x, area.y, area.width, area.height.min(1)),
        );
        self.origin = area.y.saturating_add(1);
        self.height = usize::from(area.height.saturating_sub(1));
        if self.cursor < self.offset {
            self.offset = self.cursor;
        }
        if self.cursor >= self.offset + self.height.max(1) {
            self.offset = self.cursor + 1 - self.height.max(1);
        }
        self.offset = self.offset.min(self.rows.len().saturating_sub(self.height));
        self.horizontal_max = self
            .rows
            .width()
            .saturating_sub(usize::from(area.width))
            .min(usize::from(u16::MAX)) as u16;
        self.horizontal = self.horizontal.min(self.horizontal_max);
        for (screen, row) in self
            .rows
            .iter()
            .skip(self.offset)
            .take(self.height)
            .enumerate()
        {
            let mut line = row.line();
            if self.offset + screen == self.cursor {
                line.style = line.style.bg(crate::ui::dark_gray_background());
            }
            let row_area = Rect::new(area.x, self.origin + screen as u16, area.width, 1);
            if self.offset + screen == self.cursor {
                frame.render_widget(
                    Block::default().style(Style::default().bg(crate::ui::dark_gray_background())),
                    row_area,
                );
            }
            frame.render_widget(
                Paragraph::new(line).scroll((0, self.horizontal)),
                Rect::new(area.x, self.origin + screen as u16, area.width, 1),
            );
            if let Some(preview) = &row.preview {
                images.render(frame, preview, row_area, self.horizontal);
            }
        }
    }
}

fn diff_command_in(root: &Path, entry: &Entry) -> Command {
    let mut command = crate::git::patch_command_in(root);
    command
        .arg("--literal-pathspecs")
        .args(["diff", "--no-ext-diff", "--no-textconv", RENAME_DETECTION])
        .args(crate::git::DIFF_PREFIX_ARGS);
    if entry.key.group == Group::Staged {
        command.arg("--cached");
    }
    command
}

/// Code-only counts for the entries that can be classified, reading
/// tracked patches with one Git process per group rather than per file.
fn code_counts(
    root: &Path,
    all: &[Entry],
    cancel: &AtomicBool,
    #[cfg(test)] patch_reads: &std::sync::atomic::AtomicUsize,
) -> Vec<Option<crate::code_stats::Counts>> {
    let repository = crate::git::Repository::checked_out(root.to_owned());
    let entries = patch_stats_eligible(root, all, &repository, false);
    let patches = read_stat_patches(
        root,
        &entries,
        cancel,
        #[cfg(test)]
        patch_reads,
    );
    let sections: Vec<_> = patches
        .iter()
        .map(|(_, patch)| crate::diff::file_sections(patch))
        .collect();
    let (keys, requests): (Vec<_>, Vec<_>) = patches
        .iter()
        .zip(&sections)
        .filter_map(|((key, patch), files)| match &files[..] {
            [file] => Some((key.clone(), (patch.as_str(), file))),
            _ => None,
        })
        .unzip();
    let counts: HashMap<_, _> = keys
        .into_iter()
        .zip(crate::code_stats::count_all(&requests, &repository, cancel))
        .collect();
    all.iter()
        .map(|entry| counts.get(&entry.key).copied().flatten())
        .collect()
}

fn read_stat_patches(
    root: &Path,
    entries: &[&Entry],
    cancel: &AtomicBool,
    #[cfg(test)] patch_reads: &std::sync::atomic::AtomicUsize,
) -> Vec<(Key, String)> {
    let mut patches = Vec::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.key.group == Group::Untracked)
    {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return patches;
        }
        #[cfg(test)]
        patch_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Ok(patch) = crate::git::show_untracked_in(root, &entry.raw_path) {
            patches.push((entry.key.clone(), patch));
        }
    }
    for group in [Group::Staged, Group::Unstaged] {
        let members: Vec<_> = entries
            .iter()
            .filter(|entry| entry.key.group == group)
            .collect();
        let Some(first) = members.first() else {
            continue;
        };
        #[cfg(test)]
        patch_reads.fetch_add(members.len(), std::sync::atomic::Ordering::Relaxed);
        // Bound each command line, which Windows limits to 32K characters.
        let mut chunks = vec![Vec::new()];
        let mut length = 0;
        for entry in &members {
            let paths = [Some(&entry.raw_path), entry.raw_original.as_ref()];
            let size: usize = paths
                .iter()
                .flatten()
                .map(|path| path.as_os_str().len() + 1)
                .sum();
            if length + size > 16 * 1024 && !chunks.last().unwrap().is_empty() {
                chunks.push(Vec::new());
                length = 0;
            }
            length += size;
            chunks.last_mut().unwrap().push(*entry);
        }
        for chunk in chunks {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return patches;
            }
            let mut command = diff_command_in(root, first);
            command.args(["--no-color", "--full-index", "--submodule=short", "--"]);
            for entry in &chunk {
                command.arg(&entry.raw_path);
                if let Some(original) = &entry.raw_original {
                    command.arg(original);
                }
            }
            let Some(output) = command
                .output()
                .ok()
                .filter(|output| output.status.success())
            else {
                continue;
            };
            let text = String::from_utf8_lossy(&output.stdout);
            let lines: Vec<_> = text.lines().collect();
            let files = crate::diff::file_sections(&text);
            for entry in chunk {
                // Each entry's patch is the one file section at its path.
                let mut matching = files
                    .iter()
                    .filter(|file| raw_path(&file.path_bytes) == entry.raw_path);
                if let (Some(file), None) = (matching.next(), matching.next()) {
                    patches.push((entry.key.clone(), lines[file.start..file.end].join("\n")));
                }
            }
        }
    }
    patches
}

fn patch_stats_eligible<'a>(
    root: &Path,
    entries: &'a [Entry],
    repository: &crate::git::Repository,
    include_symlinks: bool,
) -> Vec<&'a Entry> {
    // Combined conflict patches cannot be classified. Check source sizes
    // before rendering any patch, including collapsed untracked files.
    let entries: Vec<_> = entries
        .iter()
        .filter(|entry| entry.key.group != Group::Conflicts)
        .filter(|entry| {
            !matches!(entry.key.group, Group::Unstaged | Group::Untracked)
                || match std::fs::symlink_metadata(root.join(&entry.raw_path)) {
                    Ok(metadata) => {
                        (metadata.is_file()
                            || (include_symlinks && metadata.file_type().is_symlink()))
                            && metadata.len() <= crate::code_stats::MAX_BYTES
                    }
                    Err(error) => error.kind() == io::ErrorKind::NotFound,
                }
        })
        .collect();
    let ids: Vec<_> = entries
        .iter()
        .flat_map(|entry| &entry.stats_blobs)
        .map(String::as_str)
        .collect();
    let small: HashSet<_> = ids
        .iter()
        .zip(crate::code_stats::blob_sizes(&ids, repository))
        .filter(|(_, size)| {
            size.as_ref()
                .is_some_and(|(_, size)| *size <= crate::code_stats::MAX_BYTES)
        })
        .map(|(id, _)| *id)
        .collect();
    entries
        .into_iter()
        .filter(|entry| {
            entry
                .stats_blobs
                .iter()
                .all(|id| small.contains(id.as_str()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::{fail, git, git_command, succeed, CurrentDirGuard, TestDirectory};
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn horizontal_pan_stops_at_content_edges_and_resets_when_lines_fit() {
        let mut view = StatusView::default();
        view.rows.push(Row {
            key: RowKey::Group(Group::Untracked),
            text: "\x1b[32m界\tabcdefghij\x1b[m".into(),
            color: None,
            preview: None,
        });
        let mut terminal = Terminal::new(TestBackend::new(16, 5)).unwrap();
        terminal
            .draw(|frame| view.draw(frame, frame.area()))
            .unwrap();
        for _ in 0..10 {
            view.pan(true);
        }
        assert_eq!(
            view.horizontal, 2,
            "wide glyphs and tabs use display columns"
        );
        view.pan(false);
        assert_eq!(view.horizontal, 0);
        view.pan(true);
        terminal.backend_mut().resize(20, 5);
        terminal.autoresize().unwrap();
        terminal
            .draw(|frame| view.draw(frame, frame.area()))
            .unwrap();
        view.pan(true);
        assert_eq!(
            view.horizontal, 0,
            "resizing must remove obsolete scrolling"
        );
        terminal.backend_mut().resize(16, 5);
        terminal.autoresize().unwrap();
        terminal
            .draw(|frame| view.draw(frame, frame.area()))
            .unwrap();
        view.pan(true);
        view.rows = vec![Row {
            key: RowKey::Group(Group::Untracked),
            text: "short".into(),
            color: None,
            preview: None,
        }]
        .into();
        terminal
            .draw(|frame| view.draw(frame, frame.area()))
            .unwrap();
        view.pan(true);
        assert_eq!(view.horizontal, 0, "shorter content must reset scrolling");
    }

    #[test]
    fn status_footer_only_offers_panning_for_overflowing_content() {
        let mut app = crate::app::App::new(Vec::new());
        app.mode = crate::app::Mode::Status;
        app.status_view = Some(StatusView::default());
        let mut terminal = Terminal::new(TestBackend::new(240, 6)).unwrap();
        for (text, offers_pan) in [("short".into(), false), ("界".repeat(121), true)] {
            app.status_view.as_mut().unwrap().rows = vec![Row {
                key: RowKey::Group(Group::Untracked),
                text,
                color: None,
                preview: None,
            }]
            .into();
            terminal
                .draw(|frame| crate::ui::draw(frame, &mut app))
                .unwrap();
            let footer: String = (0..240)
                .map(|x| terminal.backend().buffer()[(x, 5)].symbol())
                .collect();
            assert_eq!(footer.contains("←/→ pan"), offers_pan, "{footer}");
        }
    }

    #[test]
    fn text_stats_follow_staged_unstaged_and_untracked_edits() {
        use crate::diff_stats::Unit;
        use std::fs;
        let dir = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(dir.path());
        git(&["init", "-q"]);
        fs::write("rules.txt", "the rule\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        fs::write("rules.txt", "the rule!\n").unwrap();
        git(&["add", "."]);
        fs::write("rules.txt", "the new rule!\n").unwrap();
        fs::write("notes.txt", "e\u{301}\n").unwrap();
        fs::write("binary", b"\0").unwrap();
        let mut view = StatusView::load().unwrap();
        let stats = |view: &StatusView, group, path: &str| {
            view.stat(&Key {
                group,
                path: path.into(),
            })
            .unwrap()
        };
        view.set_stat_unit(Unit::Words);
        assert!(view.text_counts.settle());
        assert_eq!(view.code_stats_for("rules.txt"), ["+0 −0", "+1 −0"]);
        assert_eq!(stats(&view, Group::Untracked, "notes.txt"), "+1 −0");
        assert_eq!(stats(&view, Group::Untracked, "binary"), "binary");
        view.set_stat_unit(Unit::Characters);
        assert!(!view.text_counts.counting());
        assert_eq!(view.code_stats_for("rules.txt"), ["+1 −0", "+4 −0"]);
        assert_eq!(stats(&view, Group::Untracked, "notes.txt"), "+1 −0");
        fs::write("notes.txt", "new notes\n").unwrap();
        view.refresh().unwrap();
        assert!(view.text_counts.settle());
        assert_eq!(stats(&view, Group::Untracked, "notes.txt"), "+9 −0");
        view.set_stat_unit(Unit::Lines);
        assert_eq!(view.code_stats_for("rules.txt"), ["+1 −1", "+1 −1"]);
    }

    #[test]
    fn code_stats_skip_oversized_snapshots_before_loading_patches() {
        use std::fs;
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let large = format!("{}\n", "x".repeat(1023)).repeat(8193);
        fs::write("staged deletion.py", large.replace('x', "y")).unwrap();
        fs::write("unstaged old.py", &large).unwrap();
        fs::write("unstaged new.py", "value = 1\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        fs::remove_file("staged deletion.py").unwrap();
        fs::write("staged addition.py", &large).unwrap();
        git(&["add", "."]);
        fs::write("unstaged old.py", "value = 1\n").unwrap();
        fs::write("unstaged new.py", &large).unwrap();
        fs::write("untracked large.py", &large).unwrap();
        fs::write("small.py", "# only a comment\n").unwrap();
        let mut view = StatusView {
            show_stat: true,
            ..StatusView::default()
        };
        view.refresh().unwrap();
        let ordinary = view.stats.clone();
        assert_eq!(
            view.patch_reads.load(std::sync::atomic::Ordering::Relaxed),
            0
        );

        view.set_code_stats(true);
        view.settle_code_counts();

        for (key, counts) in ordinary {
            if key.path == std::path::Path::new("small.py") {
                assert_eq!(view.stat(&key).unwrap(), "+0 −0");
            } else {
                assert_eq!(
                    view.stat(&key).unwrap(),
                    counts.to_string(),
                    "{}",
                    key.path.display()
                );
            }
        }
        assert_eq!(
            view.patch_reads.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "only the small file should load a patch; oversized old and new snapshots retain ordinary counts"
        );
    }

    #[test]
    fn code_stats_cover_staged_unstaged_untracked_and_refresh() {
        use std::fs;
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file.py", "# old docs\nvalue = 1\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        fs::write("file.py", "# new docs\nvalue = 2\n").unwrap();
        fs::write("new.sh", "# docs\necho hi\n").unwrap();
        fs::write("other.unknown-glog", "one\ntwo\n").unwrap();
        let mut view = StatusView::load().unwrap();
        view.set_code_stats(true);
        view.settle_code_counts();
        let file = |group| Key {
            group,
            path: PathBuf::from("file.py"),
        };
        assert_eq!(view.stat(&file(Group::Unstaged)).unwrap(), "+1 −1");
        let new = Key {
            group: Group::Untracked,
            path: PathBuf::from("new.sh"),
        };
        assert_eq!(view.stat(&new).unwrap(), "+1 −0");
        assert_eq!(
            view.stat(&Key {
                group: Group::Untracked,
                path: PathBuf::from("other.unknown-glog")
            })
            .unwrap(),
            "+2 −0"
        );
        git(&["add", "file.py"]);
        view.refresh().unwrap();
        view.settle_code_counts();
        assert_eq!(view.stat(&file(Group::Staged)).unwrap(), "+1 −1");
        fs::write("file.py", "# more docs\nvalue = 2\n").unwrap();
        view.refresh().unwrap();
        view.settle_code_counts();
        assert_eq!(view.stat(&file(Group::Unstaged)).unwrap(), "+0 −0");
        assert_eq!(view.stat(&file(Group::Staged)).unwrap(), "+1 −1");
        view.set_code_stats(false);
        assert_eq!(view.stat(&file(Group::Staged)).unwrap(), "+2 −2");
        assert_eq!(view.stat(&new).unwrap(), "+2 −0");
    }

    #[test]
    fn background_code_counts_refresh_expanded_submodule_rows() {
        for depth in [1, 2] {
            let mut view = StatusView {
                snapshot: parse(b"? file.rs\0").unwrap(),
                code_stats: true,
                show_stat: true,
                ..StatusView::default()
            };
            let key = view.snapshot.entries[0].key.clone();
            view.stats.insert(
                key.clone(),
                Stat::Text(crate::code_stats::Counts {
                    additions: 2,
                    deletions: 0,
                }),
            );
            view.rebuild();
            // The active outer view must apply this result to its copied rows.
            view.code_counts.spawn(vec![key], |_| {
                vec![Some(crate::code_stats::Counts {
                    additions: 1,
                    deletions: 0,
                })]
            });
            for _ in 0..depth {
                let mut parent = StatusView {
                    snapshot: parse(b"1 .M S.M. 160000 160000 160000 11111111 11111111 module\0")
                        .unwrap(),
                    code_stats: true,
                    show_stat: true,
                    ..StatusView::default()
                };
                let key = parent.snapshot.entries[0].key.clone();
                parent.patches.insert(key.clone(), String::new());
                parent.expanded_folds.insert(key.clone());
                parent.submodules.insert(key, view);
                parent.rebuild();
                view = parent;
            }
            assert!(view
                .rows
                .iter()
                .any(|row| row.text.contains("file.rs | +2 −0")));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while view.counting_code() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "code counts did not complete"
                );
                view.poll_code_counts();
                std::thread::yield_now();
            }
            assert!(
                view.rows
                    .iter()
                    .any(|row| row.text.contains("file.rs | +1 −0")),
                "depth={depth}: completed child counts must reach the displayed parent"
            );
        }
    }

    #[test]
    fn code_stats_count_in_the_background() {
        use std::fs;
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file.py", "# old docs\nvalue = 1\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        fs::write("file.py", "# new docs\nvalue = 2\n").unwrap();
        let key = Key {
            group: Group::Unstaged,
            path: PathBuf::from("file.py"),
        };
        let mut view = StatusView::load().unwrap();
        view.set_code_stats(true);
        // Ordinary stats remain until the count completes.
        assert!(view.counting_code());
        assert_eq!(view.stat(&key).unwrap(), "+2 −2");

        view.settle_code_counts();
        assert!(!view.counting_code());
        assert_eq!(view.stat(&key).unwrap(), "+1 −1");
    }

    #[test]
    fn status_blame_uses_the_selected_patch_side_and_restores_the_cursor() {
        use crate::app::{History, Mode};
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file name.txt", "first\noriginal\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        let head = git(&["rev-parse", "HEAD"]);
        std::fs::write("file name.txt", "first\nstaged\n").unwrap();
        git(&["add", "."]);
        std::fs::write("file name.txt", "first\nworktree\n").unwrap();
        std::fs::write("untracked.txt", "new\n").unwrap();

        let mut app = load_app(&[]).unwrap();
        let press = |app: &mut _, code| {
            crate::input::handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), app);
        };
        for (group, patch_line, code, context, number, back) in [
            (
                Group::Staged,
                Some("-original"),
                "original",
                None,
                2,
                KeyCode::Esc,
            ),
            (
                Group::Staged,
                Some("+staged"),
                "staged",
                Some("blame index -- file name.txt"),
                2,
                KeyCode::Backspace,
            ),
            (
                Group::Unstaged,
                Some("-staged"),
                "staged",
                Some("blame index -- file name.txt"),
                2,
                KeyCode::Esc,
            ),
            (
                Group::Unstaged,
                Some("+worktree"),
                "worktree",
                Some("blame file name.txt"),
                2,
                KeyCode::Esc,
            ),
            (
                Group::Untracked,
                None,
                "new",
                Some("blame untracked.txt"),
                1,
                KeyCode::Esc,
            ),
        ] {
            let view = app.status_view.as_mut().unwrap();
            let cursor = view
                .rows
                .iter()
                .position(|row| match &row.key {
                    RowKey::File(key) => key.group == group && patch_line.is_none(),
                    RowKey::Patch(key, _) => {
                        key.group == group
                            && patch_line.is_some_and(|line| crate::ansi::plain(&row.text) == line)
                    }
                    _ => false,
                })
                .unwrap();
            view.cursor = cursor;
            press(&mut app, KeyCode::Char('A'));
            assert_eq!(app.status, None);
            assert_eq!(app.history, History::Blame);
            let commit = &app.commits[app.selected];
            let line = commit.blame().unwrap();
            assert_eq!(line.number, number);
            assert_eq!(
                line.code
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>(),
                code
            );
            if let Some(context) = context {
                assert_eq!(app.context, context);
            } else {
                assert_eq!(commit.hash, head);
            }
            press(&mut app, back);
            assert_eq!(app.mode, Mode::Status);
            assert_eq!(app.status_view.as_ref().unwrap().cursor, cursor);
        }
    }

    #[test]
    fn status_blames_both_deleted_sides_of_a_conflict_patch() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        std::fs::write("file.txt", "before\nbase\nafter\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        git(&["checkout", "-qb", "side"]);
        std::fs::write("file.txt", "before\ntheirs\nafter\n").unwrap();
        git(&["commit", "-qam", "theirs"]);
        let theirs = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-q", "main"]);
        std::fs::write("file.txt", "before\nours\nafter\n").unwrap();
        git(&["commit", "-qam", "ours"]);
        let ours = git(&["rev-parse", "HEAD"]);
        fail(&mut git_command(&["merge", "side"]));
        std::fs::write("file.txt", "before\nresolved\nafter\n").unwrap();

        let mut app = load_app(&[]).unwrap();
        let view = app.status_view.as_mut().unwrap();
        for (marker, expected) in [("- ours", ours), (" -theirs", theirs)] {
            view.cursor = view
                .rows
                .iter()
                .position(|row| crate::ansi::plain(&row.text) == marker)
                .unwrap();
            let blame = view
                .blame(None)
                .unwrap_or_else(|error| panic!("{marker}: {error}"));
            let commit = &blame.commits[blame.selected];
            assert_eq!(commit.hash, expected);
            assert_eq!(commit.blame().unwrap().number, 2);
        }
    }

    #[test]
    fn status_blames_the_surviving_side_of_deleted_conflict_files() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        std::fs::write("ours.txt", "base\n").unwrap();
        std::fs::write("theirs.txt", "base\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);

        git(&["checkout", "-qb", "side"]);
        git(&["rm", "ours.txt"]);
        std::fs::write("theirs.txt", "theirs\n").unwrap();
        git(&["commit", "-qam", "side"]);
        let theirs = git(&["rev-parse", "HEAD"]);

        git(&["checkout", "-q", "main"]);
        git(&["rm", "theirs.txt"]);
        std::fs::write("ours.txt", "ours\n").unwrap();
        git(&["commit", "-qam", "main"]);
        let ours = git(&["rev-parse", "HEAD"]);

        fail(&mut git_command(&["merge", "side"]));
        std::fs::remove_file("ours.txt").unwrap();
        std::fs::remove_file("theirs.txt").unwrap();

        let mut app = load_app(&[]).unwrap();
        let view = app.status_view.as_mut().unwrap();
        for (path, expected) in [("ours.txt", ours), ("theirs.txt", theirs)] {
            view.cursor = view
                .rows
                .iter()
                .position(|row| {
                    matches!(&row.key, RowKey::File(key)
                        if key.group == Group::Conflicts && key.path == Path::new(path))
                })
                .unwrap();
            let blame = view
                .blame(None)
                .unwrap_or_else(|error| panic!("{path}: {error}"));
            assert_eq!(blame.commits[blame.selected].hash, expected);
        }
    }

    #[test]
    fn status_starts_in_log_when_clean_and_keeps_details_when_cleaned() {
        use crate::app::Mode;

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let unborn = load_app(&[]).unwrap();
        assert_eq!(unborn.mode, Mode::Log);
        assert_eq!(unborn.commits.len(), 1);
        assert_eq!(
            unborn.commits[unborn.selected].subject,
            "Working tree · Clean"
        );

        std::fs::write("file.txt", "original\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "first"]);
        let mut clean = load_app(&[]).unwrap();
        assert_eq!(clean.mode, Mode::Log);
        assert_eq!(clean.selected, 0);
        assert_eq!(clean.commits[0].subject, "Working tree · Clean");
        assert!(clean.pending_history.is_none());
        clean.move_adjacent(1);
        assert_eq!(clean.commits[clean.selected].subject, "first");

        std::fs::write("file.txt", "changed\n").unwrap();
        let mut dirty = load_app(&[]).unwrap();
        assert_eq!(dirty.mode, Mode::Status);
        assert!(dirty.pending_history.is_some());
        git(&["restore", "file.txt"]);
        dirty.status_view.as_mut().unwrap().refresh().unwrap();
        dirty.replace_commits(crate::git::load_watch_log().unwrap());
        assert_eq!(dirty.mode, Mode::Status);
        assert_eq!(
            dirty.commits[dirty.selected].subject,
            "Working tree · Clean"
        );

        // An operation in progress with no changed files still has details.
        git(&["bisect", "start"]);
        let bisecting = load_app(&[]).unwrap();
        assert_eq!(bisecting.mode, Mode::Status);
        assert!(bisecting.commits[0]
            .subject
            .starts_with("Working tree · Bisecting from "));
    }

    #[cfg(unix)]
    #[test]
    fn untracked_patches_label_files_relative_to_the_repository() {
        let directory = TestDirectory::new();
        let root = directory.path().to_path_buf();
        succeed(git_command(&["init", "-q"]).current_dir(&root));
        std::fs::write(root.join("new.txt"), "contents\n").unwrap();
        std::fs::write(root.join("blob.bin"), b"header\0payload").unwrap();
        std::os::unix::fs::symlink("new.txt", root.join("link")).unwrap();
        let mut view = StatusView {
            root: root.clone(),
            ..StatusView::default()
        };
        view.refresh().unwrap();
        for (name, expected) in [
            ("new.txt", "+++ b/new.txt"),
            ("blob.bin", "Binary files /dev/null and b/blob.bin differ"),
            ("link", "+++ b/link"),
        ] {
            let key = Key {
                group: Group::Untracked,
                path: name.into(),
            };
            view.cursor = view
                .rows
                .iter()
                .position(|row| row.key == RowKey::File(key.clone()))
                .unwrap();
            view.toggle();
            let patch = crate::ansi::plain(&view.patches[&key]);
            assert!(
                patch.contains(&format!("diff --git a/{name} b/{name}")),
                "{patch}"
            );
            assert!(patch.contains(expected), "{patch}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_untracked_files_do_not_block_status_or_refresh() {
        use std::os::unix::fs::PermissionsExt;
        let directory = TestDirectory::new();
        let root = directory.path().to_path_buf();
        succeed(git_command(&["init", "-q"]).current_dir(&root));
        let path = root.join("unreadable.txt");
        std::fs::write(&path, "contents\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Privileged test runners may bypass permission bits.
        if std::fs::File::open(&path).is_ok() {
            return;
        }
        let mut view = StatusView {
            root: root.clone(),
            ..StatusView::default()
        };
        view.refresh()
            .expect("an unreadable file must not prevent Status loading");
        assert_eq!(view.summary().to_string(), "1 untracked file");
        let key = Key {
            group: Group::Untracked,
            path: "unreadable.txt".into(),
        };
        assert!(view.stats[&key].to_string().contains("unavailable"));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        view.refresh().unwrap();
        assert_eq!(view.stats[&key].to_string(), "+1 −0");
        view.cursor = view
            .rows
            .iter()
            .position(|row| row.key == RowKey::File(key.clone()))
            .unwrap();
        view.toggle();
        assert!(crate::ansi::plain(&view.patches[&key]).contains("+contents"));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::write(root.join("other.txt"), "another change\n").unwrap();
        view.refresh()
            .expect("an expanded unreadable file must not block other changes");
        assert_eq!(view.summary().to_string(), "2 untracked files");
        assert!(
            !crate::ansi::plain(&view.patches[&key]).contains("+contents"),
            "do not display a stale patch"
        );
        assert!(view.patches[&key].contains("unavailable"));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        view.refresh().unwrap();
        assert!(crate::ansi::plain(&view.patches[&key]).contains("+contents"));
    }
    #[cfg(unix)]
    #[test]
    fn refresh_keeps_errors_from_failed_actions() {
        use std::os::unix::fs::PermissionsExt;
        let directory = TestDirectory::new();
        let root = directory.path().to_path_buf();
        succeed(git_command(&["init", "-q"]).current_dir(&root));
        let path = root.join("unreadable.txt");
        std::fs::write(&path, "contents\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Privileged test runners may bypass permission bits.
        if std::fs::File::open(&path).is_ok() {
            return;
        }
        let mut view = StatusView {
            root: root.clone(),
            ..StatusView::default()
        };
        view.refresh().unwrap();
        let key = Key {
            group: Group::Untracked,
            path: "unreadable.txt".into(),
        };
        view.cursor = view
            .rows
            .iter()
            .position(|row| row.key == RowKey::File(key.clone()))
            .unwrap();
        view.toggle();
        let error = view
            .error
            .clone()
            .expect("expanding must report the failure");
        // Refreshing skips the collapsed file rather than retrying it, so
        // nothing has resolved the failure the message explains.
        view.refresh().unwrap();
        assert_eq!(view.error.as_ref(), Some(&error));
    }

    #[test]
    fn failed_submodule_refresh_keeps_nested_rows_usable() {
        let directory = TestDirectory::new();
        let root = directory.path().to_path_buf();
        let git = |at: &std::path::Path, args: &[&str]| {
            succeed(git_command(args).current_dir(at));
        };
        git(&root, &["init", "-q"]);
        let module = root.join("module");
        git(&root, &["init", "-q", "module"]);
        std::fs::write(module.join("file.txt"), "base\n").unwrap();
        git(&module, &["add", "."]);
        git(&module, &["commit", "-qm", "base"]);
        std::fs::write(
            root.join(".gitmodules"),
            "[submodule \"module\"]\npath = module\nurl = ./unused\n",
        )
        .unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "base"]);
        git(&root, &["submodule", "absorbgitdirs"]);
        std::fs::write(module.join("file.txt"), "worktree\n").unwrap();

        let mut view = StatusView {
            root: root.clone(),
            ..StatusView::default()
        };
        view.refresh().unwrap();
        let module_key = Key {
            group: Group::Unstaged,
            path: "module".into(),
        };
        view.cursor = view
            .rows
            .iter()
            .position(|row| row.key == RowKey::File(module_key.clone()))
            .unwrap();
        view.toggle();
        assert!(view.submodules.contains_key(&module_key));

        // A second expanded submodule that is no longer dirty.
        let gone = Key {
            group: Group::Unstaged,
            path: "gone".into(),
        };
        view.submodules.insert(gone.clone(), StatusView::default());
        view.rows.push(Row {
            preview: None,
            key: RowKey::Nested(gone, Box::new(RowKey::Group(Group::Unstaged))),
            text: String::new(),
            color: None,
        });
        // The remaining submodule then fails to refresh.
        view.submodules.get_mut(&module_key).unwrap().root = root.join("missing");
        assert!(view.refresh().is_err());

        view.cursor = view.rows.len() - 1;
        view.toggle();
    }
    #[test]
    fn dirty_submodules_expand_live_status_and_keep_nested_folds() {
        let directory = TestDirectory::new();
        let root = directory.path().to_path_buf();
        let git = |at: &std::path::Path, args: &[&str]| {
            succeed(git_command(args).current_dir(at));
        };
        git(&root, &["init", "-q"]);
        let module = root.join("module space");
        git(&root, &["init", "-q", "module space"]);
        std::fs::write(module.join("file.txt"), "base\n").unwrap();
        git(&module, &["add", "."]);
        git(&module, &["commit", "-qm", "base"]);
        std::fs::write(
            root.join(".gitmodules"),
            "[submodule \"module space\"]\npath = module space\nurl = ./unused\n",
        )
        .unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "base"]);
        git(&root, &["submodule", "absorbgitdirs"]);
        std::fs::write(module.join("file.txt"), "staged\n").unwrap();
        git(&module, &["add", "."]);
        std::fs::write(module.join("file.txt"), "worktree\n").unwrap();
        std::fs::write(module.join("new.txt"), "untracked contents\n").unwrap();

        let mut view = StatusView {
            root: root.clone(),
            ..StatusView::default()
        };
        view.refresh().unwrap();
        assert!(
            view.submodules.is_empty(),
            "nested contents must load on demand"
        );
        let key = Key {
            group: Group::Unstaged,
            path: "module space".into(),
        };
        view.cursor = view
            .rows
            .iter()
            .position(|row| row.key == RowKey::File(key.clone()))
            .unwrap();
        assert!(crate::ansi::plain(&view.rows[view.cursor].text).contains("dirty submodule"));
        view.toggle();
        assert!(view.error.is_none(), "{:?}", view.error);
        // Like Show, nested views open as summaries regardless of the outer mode.
        assert!(!view
            .rows
            .iter()
            .any(|row| crate::ansi::plain(&row.text).contains("+staged")));
        for group in ["Staged", "Unstaged"] {
            let start = view
                .rows
                .iter()
                .position(|row| {
                    matches!(row.key, RowKey::Nested(..))
                        && crate::ansi::plain(&row.text).contains(&format!("{group} ("))
                })
                .unwrap();
            view.cursor = start
                + view.rows[start..]
                    .iter()
                    .position(|row| {
                        row.key.is_file() && crate::ansi::plain(&row.text).contains("file.txt")
                    })
                    .unwrap();
            view.toggle();
        }
        assert!(view
            .rows
            .iter()
            .any(|row| crate::ansi::plain(&row.text).contains("+staged")));
        assert!(view
            .rows
            .iter()
            .any(|row| crate::ansi::plain(&row.text).contains("+worktree")));
        assert!(view
            .rows
            .iter()
            .any(|row| crate::ansi::plain(&row.text).contains("Untracked (1)")));
        view.cursor = view
            .rows
            .iter()
            .position(|row| row.key.is_file() && crate::ansi::plain(&row.text).contains("new.txt"))
            .unwrap();
        view.toggle();
        assert!(view
            .rows
            .iter()
            .any(|row| crate::ansi::plain(&row.text).contains("+untracked contents")));

        view.cursor = view
            .rows
            .iter()
            .position(|row| crate::ansi::plain(&row.text).contains("+worktree"))
            .unwrap();
        let reading_line = view.rows[view.cursor].text.clone();
        view.toggle_stat();
        view.refresh().unwrap();
        view.toggle_stat();
        assert_eq!(view.rows[view.cursor].text, reading_line);
        std::fs::write(module.join("file.txt"), "inserted\nworktree\n").unwrap();
        view.refresh().unwrap();
        assert!(crate::ansi::plain(&view.rows[view.cursor].text).contains("+worktree"));
        assert!(view
            .rows
            .iter()
            .any(|row| crate::ansi::plain(&row.text).contains("+inserted")));
        view.toggle();
        assert!(view.rows[view.cursor].key.is_file());
        assert!(crate::ansi::plain(&view.rows[view.cursor].text).contains("file.txt"));
        view.refresh().unwrap();
        assert!(!view
            .rows
            .iter()
            .any(|row| crate::ansi::plain(&row.text).contains("+worktree")));
        assert!(view
            .rows
            .iter()
            .any(|row| crate::ansi::plain(&row.text).contains("+untracked contents")));

        // Untracked-only dirtiness still has a nested view, even without a tracked patch.
        git(&module, &["reset", "--hard", "-q", "HEAD"]);
        view.refresh().unwrap();
        assert!(view
            .rows
            .iter()
            .any(|row| crate::ansi::plain(&row.text).contains("dirty submodule")));
        assert!(view
            .rows
            .iter()
            .any(|row| crate::ansi::plain(&row.text).contains("+untracked contents")));
        std::fs::remove_file(module.join("new.txt")).unwrap();
        view.refresh().unwrap();
        assert!(view.submodules.is_empty());
        assert_eq!(view.summary().to_string(), "Clean");

        // A new dirty state is expandable again after the old entry disappears.
        std::fs::write(module.join("new.txt"), "new contents\n").unwrap();
        view.refresh().unwrap();
        view.cursor = view
            .rows
            .iter()
            .position(|row| row.key == RowKey::File(key.clone()))
            .unwrap();
        view.toggle();
        assert!(view
            .rows
            .iter()
            .any(|row| row.key.is_file() && crate::ansi::plain(&row.text).contains("new.txt")));

        // Keep a pointer change present while the submodule becomes clean and dirty.
        std::fs::write(module.join("file.txt"), "committed\n").unwrap();
        git(&module, &["commit", "-qam", "next"]);
        std::fs::remove_file(module.join("new.txt")).unwrap();
        view.refresh().unwrap();
        assert!(view.submodules.is_empty());
        assert_ne!(view.summary().to_string(), "Clean");
        view.cursor = view
            .rows
            .iter()
            .position(|row| {
                matches!(&row.key, RowKey::Recorded(file, _) if file == &key)
                    && row.text.contains("file.txt")
            })
            .unwrap();
        view.toggle();
        assert!(view.rows.iter().any(|row| {
            matches!(&row.key, RowKey::Recorded(file, _) if file == &key)
                && crate::ansi::plain(&row.text).contains("+committed")
        }));
        std::fs::write(module.join("new.txt"), "dirty again\n").unwrap();
        view.refresh().unwrap();
        assert!(view.submodules.contains_key(&key));

        // Staging the pointer must not mix the submodule's live changes into Staged.
        git(&root, &["add", "module space"]);
        let mut summary = StatusView {
            root,
            show_stat: true,
            ..StatusView::default()
        };
        summary.refresh().unwrap();
        let staged = Key {
            group: Group::Staged,
            path: key.path.clone(),
        };
        summary.cursor = summary
            .rows
            .iter()
            .position(|row| row.key == RowKey::File(staged.clone()))
            .unwrap();
        summary.toggle();
        assert!(!summary.submodules.contains_key(&staged));
        summary.cursor = summary
            .rows
            .iter()
            .position(|row| {
                matches!(&row.key, RowKey::Recorded(file, _) if file == &staged)
                    && row.text.contains("file.txt")
            })
            .unwrap();
        summary.toggle();
        summary.refresh().unwrap();
        assert!(summary.rows.iter().any(|row| {
            matches!(&row.key, RowKey::Recorded(file, _) if file == &staged)
                && crate::ansi::plain(&row.text).contains("+committed")
        }));
        summary.cursor = summary
            .rows
            .iter()
            .position(|row| row.key == RowKey::File(key.clone()))
            .unwrap();
        summary.toggle();
        summary.cursor = summary
            .rows
            .iter()
            .position(|row| row.key.is_file() && row.text.contains("new.txt"))
            .unwrap();
        summary.toggle();
        assert!(summary
            .rows
            .iter()
            .any(|row| crate::ansi::plain(&row.text).contains("+dirty again")));
    }

    #[test]
    fn untracked_statistics_stream_text_and_stop_at_binary_prefix() {
        for (contents, expected) in [
            ("", "+0 −0"),
            ("++counter;\nnormal\n", "+2 −0"),
            ("one\ntwo", "+2 −0"),
            ("\n", "+1 −0"),
        ] {
            assert_eq!(
                untracked_stream_stats(contents.as_bytes())
                    .unwrap()
                    .to_string(),
                expected
            );
        }
        let text = "line\n".repeat(40_000) + "tail";
        assert_eq!(
            untracked_stream_stats(text.as_bytes()).unwrap().to_string(),
            "+40001 −0"
        );
        struct BinaryPrefix;
        impl Read for BinaryPrefix {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                assert_eq!(buffer.len(), 8_000, "must not read past the binary prefix");
                buffer.fill(0);
                Ok(buffer.len())
            }
        }
        assert_eq!(
            untracked_stream_stats(BinaryPrefix).unwrap().to_string(),
            "binary"
        );
    }

    #[test]
    fn refresh_invalidates_patches_and_stats_when_attributes_change() {
        let directory = TestDirectory::new();
        let root = directory.path().to_path_buf();
        let git = |args: &[&str]| {
            succeed(git_command(args).current_dir(&root));
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::create_dir(root.join("nested")).unwrap();
        std::fs::write(root.join("nested/file.txt"), "before\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        std::fs::write(root.join("nested/file.txt"), "staged\n").unwrap();
        git(&["add", "."]);
        std::fs::write(root.join("nested/file.txt"), "worktree\n").unwrap();
        let mut view = StatusView {
            root: root.clone(),
            ..StatusView::default()
        };
        view.refresh().unwrap();
        // Effective attributes may come from the root, a parent directory, or
        // Git's private attributes file. The changed file itself never changes.
        for attributes in [
            ".gitattributes",
            "nested/.gitattributes",
            ".git/info/attributes",
        ] {
            std::fs::write(root.join(attributes), "*.txt binary\n").unwrap();
            view.refresh().unwrap();
            for group in [Group::Staged, Group::Unstaged] {
                let key = Key {
                    group,
                    path: "nested/file.txt".into(),
                };
                assert!(
                    view.patches[&key].contains("Binary files"),
                    "{attributes}: stale patch"
                );
                assert_eq!(
                    view.stats[&key].to_string(),
                    "binary",
                    "{attributes}: stale statistics"
                );
            }
            std::fs::remove_file(root.join(attributes)).unwrap();
            view.refresh().unwrap();
            for group in [Group::Staged, Group::Unstaged] {
                let key = Key {
                    group,
                    path: "nested/file.txt".into(),
                };
                assert!(!view.patches[&key].contains("Binary files"));
                assert_eq!(view.stats[&key].to_string(), "+1 −1");
            }
        }
    }

    #[test]
    fn refresh_reloads_unchanged_files_with_adjusted_context() {
        let directory = TestDirectory::new();
        let root = directory.path().to_path_buf();
        let git = |args: &[&str]| {
            succeed(git_command(args).current_dir(&root));
        };
        let lines = |changed| {
            (0..20)
                .map(|line| match line {
                    10 => format!("{changed}\n"),
                    _ => format!("line {line}\n"),
                })
                .collect::<String>()
        };
        git(&["init", "-q"]);
        git(&["config", "diff.context", "1"]);
        std::fs::write(root.join("file.txt"), lines("before")).unwrap();
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-qm",
            "base",
        ]);
        std::fs::write(root.join("file.txt"), lines("after")).unwrap();
        let mut view = StatusView {
            root: root.clone(),
            ..StatusView::default()
        };
        view.refresh().unwrap();
        let key = Key {
            group: Group::Unstaged,
            path: "file.txt".into(),
        };
        let shows_line_7 = |view: &StatusView| {
            crate::ansi::plain(&view.patches[&key])
                .lines()
                .any(|line| line == " line 7")
        };
        assert!(!shows_line_7(&view));
        // Git's default count, so concurrent tests see no change.
        crate::patch_options::adjust_context(0, Some(3), None);
        let refreshed = view.refresh();
        crate::patch_options::reset_context();
        refreshed.unwrap();
        assert!(shows_line_7(&view));
    }

    #[test]
    fn refresh_reuses_unchanged_files_and_batches_statistics() {
        let directory = TestDirectory::new();
        let root = directory.path().to_path_buf();
        let git = |args: &[&str]| {
            succeed(git_command(args).current_dir(&root));
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "commit.gpgsign", "false"]);
        for name in ["a", "b", "c"] {
            std::fs::write(root.join(name), "before\n").unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        for name in ["a", "b", "c"] {
            std::fs::write(root.join(name), "after1\n").unwrap();
        }
        std::fs::write(root.join("new"), "untracked\n").unwrap();
        let mut view = StatusView {
            root: root.clone(),
            ..StatusView::default()
        };
        view.refresh().unwrap();
        assert_eq!(
            view.patch_reads.load(std::sync::atomic::Ordering::Relaxed),
            3
        );
        assert!(view.patches.keys().all(|key| key.group != Group::Untracked));
        assert_eq!(
            view.stat_reads.get(),
            1,
            "numstat must be batched across files"
        );
        view.refresh().unwrap();
        assert_eq!(
            view.patch_reads.load(std::sync::atomic::Ordering::Relaxed),
            3,
            "unchanged refresh must reuse patches and untracked stats"
        );
        assert_eq!(
            view.stat_reads.get(),
            1,
            "unchanged refresh must reuse numstat"
        );
        // Same-length edits leave porcelain's XY and object IDs unchanged.
        std::fs::write(root.join("a"), "after2\n").unwrap();
        view.refresh().unwrap();
        assert_eq!(
            view.patch_reads.load(std::sync::atomic::Ordering::Relaxed),
            4,
            "only the edited file needs a new patch"
        );
        assert_eq!(view.stat_reads.get(), 2);
        let key = Key {
            group: Group::Unstaged,
            path: "a".into(),
        };
        assert!(view.patches[&key].contains("after2"));
        git(&["add", "a"]);
        view.refresh().unwrap();
        let staged = Key {
            group: Group::Staged,
            path: "a".into(),
        };
        assert!(view.patches[&staged].contains("after2"));
        assert!(!view.patches.contains_key(&key));
        std::fs::write(root.join("a"), "after3\n").unwrap();
        git(&["add", "a"]);
        view.refresh().unwrap();
        assert!(view.patches[&staged].contains("after3"));
        std::fs::write(root.join("new"), "one\ntwo\n").unwrap();
        view.refresh().unwrap();
        assert_eq!(
            view.stats[&Key {
                group: Group::Untracked,
                path: "new".into()
            }]
                .to_string(),
            "+2 −0"
        );
    }

    #[test]
    fn image_rows_follow_status_folds_and_preserve_the_scrolled_row() {
        let key = Key {
            group: Group::Staged,
            path: "image.png".into(),
        };
        let mut view = StatusView::default();
        view.snapshot.entries.push(Entry {
            record: String::new(),
            key: key.clone(),
            label: "M".into(),
            original: None,
            raw_path: "image.png".into(),
            raw_original: None,
            stats_blobs: Vec::new(),
        });
        view.patches.insert(key.clone(), "diff --git a/image.png b/image.png\nindex abcd1234..abcd5678 100644\nBinary files a/image.png and b/image.png differ\n".into());
        view.enable_images(true);
        assert_eq!(
            view.rows.iter().filter(|row| row.preview.is_some()).count(),
            24
        );
        view.cursor = view
            .rows
            .iter()
            .position(|row| row.preview.as_ref().is_some_and(|p| p.row == 7))
            .unwrap();
        view.offset = view.cursor - 2;
        let old = view.rows[view.cursor].preview.clone();
        view.rebuild();
        assert_eq!(view.rows[view.cursor].preview, old);
        assert_eq!(view.cursor - view.offset, 2);
        view.toggle();
        assert!(!view.rows.iter().any(|row| row.preview.is_some()));
        view.toggle();
        assert_eq!(
            view.rows.iter().filter(|row| row.preview.is_some()).count(),
            24
        );
        view.toggle_stat();
        assert!(!view.rows.iter().any(|row| row.preview.is_some()));
        view.toggle();
        assert_eq!(
            view.rows.iter().filter(|row| row.preview.is_some()).count(),
            24
        );
    }

    #[test]
    fn stats_hotkey_counts_changes_and_restores_reading_line_across_refresh() {
        use crate::app::{App, Mode};
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use std::fs;

        let directory = TestDirectory::new();
        let root = directory.path().to_path_buf();
        let git = |args: &[&str]| {
            succeed(git_command(args).current_dir(&root));
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "commit.gpgsign", "false"]);
        fs::write(root.join("file.txt"), "old\n").unwrap();
        fs::write(root.join("old name.txt"), "rename me\n").unwrap();
        fs::write(root.join("binary"), b"old\0").unwrap();
        fs::write(root.join("Cargo.lock"), "old\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        fs::write(root.join("file.txt"), "staged\n").unwrap();
        git(&["add", "file.txt"]);
        fs::write(root.join("file.txt"), "reading\nextra\n").unwrap();
        fs::write(root.join("binary"), b"new\0").unwrap();
        fs::write(root.join("Cargo.lock"), "new\n").unwrap();
        git(&["mv", "old name.txt", "new name.txt"]);
        fs::write(root.join("untracked"), "new\n").unwrap();
        let mut view = StatusView {
            root: root.clone(),
            ..StatusView::default()
        };
        view.refresh().unwrap();
        assert!(!view.show_stat);
        assert!(view
            .rows
            .iter()
            .any(|row| row.text.ends_with("file.txt | +2 −1")));
        assert!(!view
            .patches
            .keys()
            .any(|key| key.path == std::path::Path::new("Cargo.lock")
                || key.group == Group::Untracked));
        let key = Key {
            group: Group::Unstaged,
            path: "file.txt".into(),
        };
        view.cursor = view
            .rows
            .iter()
            .position(|row| row.key == RowKey::File(key.clone()))
            .unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Status;
        app.status_view = Some(view);
        let enter = |app: &mut App| {
            crate::input::handle(
                Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                app,
            )
        };
        enter(&mut app);
        let view = app.status_view.as_mut().unwrap();
        assert!(view.rows[view.cursor].key == RowKey::File(key.clone()));
        assert!(view.rows[view.cursor].text.starts_with("  ▶"));
        assert!(!view
            .rows
            .iter()
            .any(|row| matches!(&row.key, RowKey::Patch(current, _) if current == &key)));
        view.refresh().unwrap();
        assert!(view.rows[view.cursor].text.starts_with("  ▶"));
        enter(&mut app);
        let mut view = app.status_view.take().unwrap();
        assert!(view.rows[view.cursor].text.starts_with("  ▼"));
        view.cursor = view
            .rows
            .iter()
            .position(|row| crate::ansi::plain(&row.text) == "+reading")
            .unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Status;
        app.status_view = Some(view);
        let press_s = |app: &mut App| {
            crate::input::handle(
                Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE)),
                app,
            )
        };
        press_s(&mut app);
        assert!(app.show_stat);
        let view = app.status_view.as_mut().unwrap();
        assert!(view.show_stat);
        assert_eq!(view.error, None);
        assert!(view.rows[view.cursor].key == RowKey::File(key.clone()));
        assert!(view.rows[view.cursor].text.ends_with(" | +2 −1"));
        assert!(view.rows.iter().any(|row| row.key
            == RowKey::File(Key {
                group: Group::Staged,
                path: "file.txt".into()
            })
            && row.text.ends_with("file.txt | +1 −1")));
        assert!(view
            .rows
            .iter()
            .any(|row| row.text.contains("old name.txt → new name.txt | +0 −0")));
        assert!(view
            .rows
            .iter()
            .any(|row| row.text.ends_with("binary | binary")));
        assert!(view
            .rows
            .iter()
            .any(|row| row.text.ends_with("untracked | +1 −0")));
        assert!(!view
            .rows
            .iter()
            .any(|row| matches!(row.key, RowKey::Patch(_, _))));
        assert!(!view.patches.keys().any(|key| key.group == Group::Untracked));
        view.toggle();
        assert!(view
            .rows
            .iter()
            .any(|row| matches!(row.key, RowKey::Patch(_, _))));
        fs::write(root.join("file.txt"), "inserted\nreading\nextra\n").unwrap();
        view.refresh().unwrap();
        assert!(view.rows[view.cursor].text.ends_with(" | +3 −1"));
        assert!(view.expanded_folds.contains(&key));
        view.toggle();
        press_s(&mut app);
        let view = app.status_view.as_mut().unwrap();
        assert!(!view.show_stat);
        assert_eq!(crate::ansi::plain(&view.rows[view.cursor].text), "+reading");
        press_s(&mut app);
        let view = app.status_view.as_mut().unwrap();
        view.cursor = view
            .rows
            .iter()
            .position(|row| row.text.contains("untracked | +1 −0"))
            .unwrap();
        view.toggle();
        assert!(view.rows[view.cursor].text.ends_with("untracked | +1 −0"));
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let screen = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(screen.contains("file.txt | +3 −1"));
        assert!(screen.contains("s summary"));
        for mode in [false, true] {
            press_s(&mut app);
            assert_eq!(app.show_stat, mode);
            app.status_view.as_mut().unwrap().cursor = 0;
            terminal
                .draw(|frame| crate::ui::draw(frame, &mut app))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let mut checked = false;
            for y in 0..buffer.area.height {
                let line: String = (0..120).map(|x| buffer[(x, y)].symbol()).collect();
                if let Some(index) = line
                    .chars()
                    .collect::<Vec<_>>()
                    .windows(5)
                    .position(|chars| chars == ['+', '3', ' ', '−', '1'])
                {
                    assert_eq!(buffer[(index as u16, y)].fg, Color::Green);
                    assert_eq!(buffer[(index as u16 + 3, y)].fg, Color::Red);
                    checked = true;
                }
                if line.contains("Staged (") || line.contains("Unstaged (") {
                    assert!(
                        (0..120).all(|x| !matches!(buffer[(x, y)].fg, Color::Green | Color::Red))
                    );
                }
            }
            assert!(checked, "statistics stay visible in both modes");
        }
        app.show_stat = false;
        app.open_status();
        assert!(!app.status_view.as_ref().unwrap().show_stat);
        app.show_stat = true;
        app.open_status();
        assert!(app.status_view.as_ref().unwrap().show_stat);
    }

    #[test]
    fn status_records_separate_index_worktree_untracked_and_conflicts() {
        let data = b"# branch.head feature\0# branch.upstream origin/main\0# branch.ab +2 -1\x001 MM N... 100644 100644 100644 a b both.txt\0? new file.txt\0u UU N... 100644 100644 100644 100644 a b c conflict.txt\0";
        let parsed = parse(data).unwrap();
        assert_eq!(parsed.branch, "feature");
        assert_eq!(parsed.upstream, "origin/main");
        assert_eq!(parsed.ahead_behind, "ahead 2, behind 1");
        assert_eq!(
            parsed
                .entries
                .iter()
                .map(|entry| entry.key.group)
                .collect::<Vec<_>>(),
            [
                Group::Staged,
                Group::Unstaged,
                Group::Untracked,
                Group::Conflicts
            ]
        );
        assert_eq!(parsed.entries[0].key.path, parsed.entries[1].key.path);
    }

    #[test]
    fn rename_statistics_and_patches_agree_despite_git_configuration() {
        let directory = TestDirectory::new();
        let root = directory.path().to_path_buf();
        let git = |args: &[&str]| {
            succeed(git_command(args).current_dir(&root));
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("old pure.txt"), "unchanged\n".repeat(10)).unwrap();
        let original = (0..10)
            .map(|i| format!("line {i}\n"))
            .collect::<Vec<_>>()
            .concat();
        std::fs::write(root.join("old edited.txt"), &original).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        git(&["mv", "old pure.txt", "new pure.txt"]);
        git(&["mv", "old edited.txt", "new edited.txt"]);
        std::fs::write(
            root.join("new edited.txt"),
            original.replace("line 0", "replacement"),
        )
        .unwrap();
        git(&["add", "."]);

        for (status_renames, diff_renames) in [
            ("true", "false"),
            ("false", "true"),
            ("false", "false"),
            ("true", "true"),
            ("copies", "copies"),
        ] {
            git(&["config", "status.renames", status_renames]);
            git(&["config", "diff.renames", diff_renames]);
            let mut view = StatusView {
                root: root.clone(),
                ..StatusView::default()
            };
            view.refresh().unwrap();
            assert_eq!(
                view.snapshot.entries.len(),
                2,
                "status={status_renames}, diff={diff_renames}"
            );
            for (path, expected) in [("new pure.txt", 0), ("new edited.txt", 1)] {
                let entry = view
                    .snapshot
                    .entries
                    .iter()
                    .find(|entry| entry.key.path == std::path::Path::new(path))
                    .unwrap();
                assert_eq!(entry.label, "renamed");
                assert_eq!(
                    view.stats[&entry.key].to_string(),
                    format!("+{expected} −{expected}"),
                    "status={status_renames}, diff={diff_renames}, {path}"
                );
                let files = crate::diff::file_sections(&view.patches[&entry.key]);
                assert_eq!(files.len(), 1);
                assert_eq!(
                    (files[0].additions, files[0].deletions),
                    (expected, expected)
                );
            }
        }
    }

    #[test]
    fn staged_rename_keeps_unstaged_patches_separate_from_recreated_source() {
        let directory = TestDirectory::new();
        let root = directory.path().to_path_buf();
        let git = |args: &[&str]| {
            succeed(git_command(args).current_dir(&root));
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("old.txt"), "original\n".repeat(10)).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        git(&["mv", "old.txt", "new.txt"]);
        std::fs::write(root.join("old.txt"), "recreated source\n").unwrap();
        git(&["add", "-N", "old.txt"]);
        std::fs::write(
            root.join("new.txt"),
            format!("edited\n{}", "original\n".repeat(9)),
        )
        .unwrap();

        let mut view = StatusView {
            root,
            ..StatusView::default()
        };
        view.refresh().unwrap();
        for (group, path, added, deleted) in [
            (Group::Unstaged, "new.txt", 1, 1),
            (Group::Unstaged, "old.txt", 1, 0),
            (Group::Staged, "new.txt", 0, 0),
        ] {
            let key = Key {
                group,
                path: path.into(),
            };
            let entry = view
                .snapshot
                .entries
                .iter()
                .find(|entry| entry.key == key)
                .unwrap();
            let patch = view.patch(entry).unwrap();
            let files = crate::diff::file_sections(&patch);
            assert_eq!(files.len(), 1, "{group:?} {path}: {patch}");
            assert_eq!(files[0].path, path);
            assert_eq!((files[0].additions, files[0].deletions), (added, deleted));
            assert_eq!(view.stats[&key].to_string(), format!("+{added} −{deleted}"));
            if group == Group::Staged {
                assert_eq!(entry.original.as_deref(), Some("old.txt"));
                assert!(patch.contains("rename from old.txt"));
                assert!(patch.contains("rename to new.txt"));
            } else {
                assert!(entry.original.is_none());
                assert!(entry.raw_original.is_none());
            }
        }
    }

    #[test]
    fn copy_detection_settings_keep_status_entries_matched_to_their_patches() {
        let directory = TestDirectory::new();
        let root = directory.path().to_path_buf();
        let git = |args: &[&str]| {
            succeed(git_command(args).current_dir(&root));
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "commit.gpgsign", "false"]);
        git(&["config", "diff.renames", "copies"]);
        let original = "original\n".repeat(10);
        std::fs::write(root.join("a.txt"), &original).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        std::fs::write(root.join("b.txt"), &original).unwrap();
        std::fs::write(root.join("a.txt"), format!("edited\n{original}")).unwrap();
        git(&["add", "."]);

        let mut view = StatusView {
            root,
            ..StatusView::default()
        };
        view.refresh().unwrap();
        let staged: Vec<_> = view
            .snapshot
            .entries
            .iter()
            .filter(|entry| entry.key.group == Group::Staged)
            .collect();
        assert_eq!(staged.len(), 2);
        for entry in staged {
            let patch = view.patch(entry).unwrap();
            let files = crate::diff::file_sections(&patch);
            assert_eq!(files.len(), 1, "{:?}: {patch}", entry.key.path);
            assert_eq!(files[0].path, entry.key.path);
            assert_eq!(
                view.stats[&entry.key].to_string(),
                format!("+{} −{}", files[0].additions, files[0].deletions)
            );
        }
    }

    #[test]
    fn tracked_patches_use_delta_like_untracked_ones() {
        let directory = TestDirectory::new();
        let root = directory.path().to_path_buf();
        let git = |args: &[&str]| {
            let output = succeed(git_command(args).current_dir(&root));
            output.stdout
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("file.txt"), "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        std::fs::write(root.join("file.txt"), "two\n").unwrap();

        let mut view = StatusView {
            root: root.clone(),
            ..StatusView::default()
        };
        view.refresh().unwrap();
        let entry = view
            .snapshot
            .entries
            .iter()
            .find(|entry| entry.key.group == Group::Unstaged)
            .unwrap();
        let raw = git(&[
            "-c",
            "core.quotePath=true",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            RENAME_DETECTION,
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--no-relative",
            "--color=always",
            "--full-index",
            "--submodule=short",
            "--",
            "file.txt",
        ]);
        let delta_enabled = !matches!(
            std::env::var("GLOG_DELTA").as_deref(),
            Ok("0" | "false" | "no" | "off")
        );
        let expected = delta_enabled
            .then(|| {
                crate::git::pipe_through(
                    Command::new("delta").args(["--paging=never", "--color-only"]),
                    &raw,
                )
            })
            .flatten()
            .unwrap_or_else(|| String::from_utf8_lossy(&raw).into_owned());
        assert_eq!(view.patch(entry).unwrap(), expected);
    }

    #[cfg(unix)]
    #[test]
    fn colliding_display_names_keep_distinct_status_contents_and_folds() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let directory = TestDirectory::new();
        let root = directory.path().to_path_buf();
        let git = |args: &[&OsStr]| {
            let output = succeed(git_command(&[]).current_dir(&root).args(args));
            String::from_utf8(output.stdout).unwrap()
        };
        git(&["init".as_ref(), "-q".as_ref()]);
        // Index-only paths work even when the filesystem rejects these names.
        for (name, contents) in [
            (b"caf\xe8.txt", "first\n"),
            (b"caf\xe9.txt", "second\nextra\n"),
        ] {
            std::fs::write(root.join("blob"), contents).unwrap();
            let blob = git(&["hash-object".as_ref(), "-w".as_ref(), "blob".as_ref()]);
            let mut info = format!("100644,{},", blob.trim()).into_bytes();
            info.extend_from_slice(name);
            git(&[
                "update-index".as_ref(),
                "--add".as_ref(),
                "--cacheinfo".as_ref(),
                OsStr::from_bytes(&info),
            ]);
        }
        std::fs::remove_file(root.join("blob")).unwrap();
        std::fs::write(
            root.join(".git/info/attributes"),
            b"caf\xe8.txt custom=first\ncaf\xe9.txt custom=second\n",
        )
        .unwrap();
        let mut view = StatusView {
            root,
            ..StatusView::default()
        };
        view.refresh().unwrap();
        let entries: Vec<_> = view
            .snapshot
            .entries
            .iter()
            .filter(|entry| entry.key.group == Group::Unstaged)
            .cloned()
            .collect();
        assert_eq!(entries.len(), 2);
        assert_eq!(view.stats[&entries[0].key].to_string(), "+0 −1");
        assert_eq!(view.stats[&entries[1].key].to_string(), "+0 −2");
        assert_ne!(entries[0].key, entries[1].key);
        // Distinct names must also look distinct.
        for name in [r"caf\350.txt", r"caf\351.txt"] {
            assert!(
                view.rows.iter().any(|row| row.text.contains(name)),
                "{name}"
            );
        }
        let attributes = view.attributes(&view.snapshot).unwrap();
        assert_ne!(
            attributes[&entries[0].key.path],
            attributes[&entries[1].key.path]
        );
        assert!(crate::ansi::plain(&view.patches[&entries[0].key]).contains("-first"));
        assert!(crate::ansi::plain(&view.patches[&entries[1].key]).contains("-second"));
        view.cursor = view
            .rows
            .iter()
            .position(|row| row.key == RowKey::File(entries[0].key.clone()))
            .unwrap();
        view.toggle();
        view.refresh().unwrap();
        assert!(!view
            .rows
            .iter()
            .any(|row| matches!(&row.key, RowKey::Patch(key, _) if key == &entries[0].key)));
        assert!(view
            .rows
            .iter()
            .any(|row| matches!(&row.key, RowKey::Patch(key, _) if key == &entries[1].key)));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_filenames_do_not_break_the_status_view() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let directory = TestDirectory::new();
        let root = directory.path().to_path_buf();
        let git = |args: &[&OsStr]| {
            let output = succeed(git_command(&[]).current_dir(&root).args(args));
            String::from_utf8(output.stdout).unwrap()
        };
        git(&["init".as_ref(), "-q".as_ref()]);
        std::fs::write(root.join("blob"), "contents\n").unwrap();
        let blob = git(&["hash-object".as_ref(), "-w".as_ref(), "blob".as_ref()]);
        std::fs::remove_file(root.join("blob")).unwrap();
        // Some filesystems reject such names, so record the file only in the index.
        let info = format!("100644,{},", blob.trim());
        let mut cacheinfo = info.into_bytes();
        cacheinfo.extend_from_slice(b"caf\xe9.txt");
        git(&[
            "update-index".as_ref(),
            "--add".as_ref(),
            "--cacheinfo".as_ref(),
            OsStr::from_bytes(&cacheinfo),
        ]);

        let mut view = StatusView {
            root: root.clone(),
            ..StatusView::default()
        };
        view.refresh().unwrap();
        let key = Key {
            group: Group::Unstaged,
            path: raw_path(b"caf\xe9.txt"),
        };
        assert_eq!(view.stats[&key].to_string(), "+0 −1");
        view.cursor = view
            .rows
            .iter()
            .position(|row| row.key == RowKey::File(key.clone()))
            .unwrap();
        view.toggle();
        assert!(crate::ansi::plain(&view.patches[&key]).contains("-contents"));
    }

    #[test]
    fn rename_records_keep_both_paths_without_splitting_whitespace() {
        let parsed = parse(
            b"2 R. N... 100644 100644 100644 a b R100 new\nname.txt\0old name.txt\0? other.txt\0",
        )
        .unwrap();
        assert_eq!(parsed.entries[0].key.path, PathBuf::from("new\nname.txt"));
        assert_eq!(parsed.entries[0].original.as_deref(), Some("old name.txt"));
        assert_eq!(parsed.entries.len(), 2);
        assert_eq!(
            crate::diff::display_path(&crate::git::path_bytes(&parsed.entries[0].key.path)),
            "new\\nname.txt"
        );
        assert!(parse(b"2 R. N... 100644 100644 100644 a b R100 new.txt\0").is_err());
    }

    #[test]
    fn status_preserves_collapsed_groups_and_patch_line_after_insertions() {
        let snapshot = parse(b"1 .M N... 100644 100644 100644 a b file.txt\0").unwrap();
        let key = snapshot.entries[0].key.clone();
        let mut view = StatusView {
            snapshot,
            ..StatusView::default()
        };
        view.collapsed.insert(Group::Staged);
        view.patches
            .insert(key.clone(), "one\nreading\nafter".into());
        view.rebuild();
        view.cursor = view
            .rows
            .iter()
            .position(|row| row.text == "reading")
            .unwrap();
        view.offset = view.cursor - 1;
        view.patches
            .insert(key, "inserted\none\nreading\nafter".into());
        view.rebuild();
        assert_eq!(view.rows[view.cursor].text, "reading");
        assert_eq!(view.cursor - view.offset, 1);
        assert!(view.collapsed.contains(&Group::Staged));
        view.toggle();
        assert!(view.rows[view.cursor].text.starts_with("  ▶"));
        view.toggle_stat();
        assert!(matches!(view.rows[view.cursor].key, RowKey::File(_)));
        assert!(!view
            .rows
            .iter()
            .any(|row| matches!(row.key, RowKey::Patch(_, _))));
    }

    #[test]
    fn clicks_move_the_cursor_and_only_expand_folded_rows() {
        let snapshot = parse(b"1 .M N... 100644 100644 100644 a b file.txt\0").unwrap();
        let key = snapshot.entries[0].key.clone();
        let mut view = StatusView {
            snapshot,
            height: 20,
            ..StatusView::default()
        };
        view.patches
            .insert(key.clone(), "one\nreading\nafter".into());
        view.rebuild();
        let row = |view: &StatusView, key: &RowKey| {
            view.rows.iter().position(|row| &row.key == key).unwrap() as u16
        };
        let reading = view
            .rows
            .iter()
            .position(|row| row.text == "reading")
            .unwrap();
        view.click(reading as u16);
        assert_eq!(view.cursor, reading);
        assert_eq!(view.rows[view.cursor].text, "reading");
        view.click(row(&view, &RowKey::File(key.clone())));
        assert!(view.rows[view.cursor].key == RowKey::File(key.clone()));
        assert!(view.rows.iter().any(|row| row.text == "reading"));
        view.click(row(&view, &RowKey::Group(Group::Unstaged)));
        assert!(!view.collapsed.contains(&Group::Unstaged));

        // Folded rows still expand on click, as in Show.
        view.toggle();
        assert!(view.collapsed.contains(&Group::Unstaged));
        view.click(row(&view, &RowKey::Group(Group::Unstaged)));
        assert!(!view.collapsed.contains(&Group::Unstaged));
        view.cursor = row(&view, &RowKey::File(key.clone())).into();
        view.toggle();
        assert!(!view.rows.iter().any(|row| row.text == "reading"));
        view.click(row(&view, &RowKey::File(key.clone())));
        assert!(view.rows.iter().any(|row| row.text == "reading"));
    }
    #[test]
    fn enter_opens_the_commit_a_rebase_stopped_at_in_show() {
        use crate::{
            app::{App, Mode},
            input,
        };
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q", "-b", "main"]);
        std::fs::write("file", "base\n").unwrap();
        git(&["add", "file"]);
        git(&["commit", "-qm", "base"]);
        git(&["checkout", "-qb", "feature"]);
        std::fs::write("file", "feature\n").unwrap();
        git(&["commit", "-qam", "change on feature"]);
        let stopped = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-q", "main"]);
        std::fs::write("file", "main\n").unwrap();
        git(&["commit", "-qam", "change on main"]);
        git(&["checkout", "-q", "feature"]);
        fail(&mut git_command(&["rebase", "main"]));

        let view = StatusView::load().unwrap();
        // Enter on the first row folds a section rather than leaving Status.
        assert!(view.rows[0].key == RowKey::Commits);
        let RowKey::Commit(commit) = &view.rows[1].key else {
            panic!("expected the stopped commit under the Commits section");
        };
        let label = commit.label.to_string();
        assert!(label.starts_with("Stopped at "), "{label}");
        assert!(label.ends_with(" change on feature"), "{label}");
        let mut app = App::new(vec![crate::git::working_tree_commit(&view.summary())]);
        app.status_view = Some(view);
        app.mode = Mode::Status;
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        input::handle(key(KeyCode::Enter), &mut app);
        assert_eq!(app.mode, Mode::Status);
        let view = app.status_view.as_ref().unwrap();
        assert!(!view
            .rows
            .iter()
            .any(|row| matches!(row.key, RowKey::Commit(_))));
        input::handle(key(KeyCode::Enter), &mut app);
        input::handle(key(KeyCode::Down), &mut app);
        input::handle(key(KeyCode::Enter), &mut app);
        assert_eq!(app.mode, Mode::Show);
        assert_eq!(app.commits[app.selected].hash, stopped);
        input::handle(key(KeyCode::Backspace), &mut app);
        assert_eq!(app.mode, Mode::Status);
    }
    #[test]
    fn history_of_changes_over_a_staged_rename_uses_the_old_name() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("old.txt", "one\ntwo\nthree\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add the file"]);
        git(&["mv", "old.txt", "new.txt"]);
        std::fs::write("new.txt", "one\ntwo\nthree\nfour\n").unwrap();
        let view = StatusView::load().unwrap();
        for group in [Group::Staged, Group::Unstaged] {
            let key = Key {
                group,
                path: "new.txt".into(),
            };
            let history = view.row_history(&RowKey::File(key)).unwrap();
            assert!(history.exists());
            assert_eq!(history.load().unwrap().commits.len(), 1);
        }
    }
    #[test]
    fn history_of_a_rename_prefers_the_committed_name_over_a_deleted_file() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("new.txt", "unrelated\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add another file"]);
        git(&["rm", "-q", "new.txt"]);
        git(&["commit", "-qm", "delete another file"]);
        std::fs::write("old.txt", "one\ntwo\nthree\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add the file"]);
        git(&["mv", "old.txt", "new.txt"]);
        let history = |view: &StatusView| {
            let key = view.snapshot.entries[0].key.clone();
            let item = view.row_item(&RowKey::File(key.clone())).unwrap();
            assert!(item.has_history());
            let app = view.row_history(&RowKey::File(key)).unwrap().load();
            let commits = app.unwrap().commits;
            commits
                .iter()
                .map(|commit| commit.subject.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(history(&StatusView::load().unwrap()), ["add the file"]);
        // A file created again has only the history from before it was deleted.
        git(&["reset", "-q", "--hard"]);
        std::fs::write("new.txt", "again\n").unwrap();
        git(&["add", "."]);
        assert_eq!(
            history(&StatusView::load().unwrap()),
            ["delete another file", "add another file"]
        );
    }
    #[test]
    fn menus_act_only_on_the_patch_line_they_were_opened_on() {
        use crate::{
            app::{App, Mode},
            input,
        };
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file.txt", "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add the file"]);
        std::fs::write("file.txt", "one\ntwo\n").unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Status;
        app.status_view = Some(StatusView::load().unwrap());
        let press = |app: &mut App, code| {
            input::handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), app);
        };
        let select = |app: &mut App, text: &str| {
            let view = app.status_view.as_mut().unwrap();
            view.cursor = (view.rows.iter())
                .position(|row| crate::ansi::plain(&row.text) == text)
                .unwrap();
        };
        let open_menu = |app: &mut App| {
            press(app, KeyCode::Char('.'));
            assert!(app.item_menu.is_some());
        };
        let choose = |app: &mut App| {
            let menu = app.item_menu.as_ref().unwrap();
            let entry = menu.entry_for(crate::keys::Action::Copy).unwrap();
            crate::item_actions::choose(app, entry);
        };
        select(&mut app, "+two");
        open_menu(&mut app);
        app.status_view.as_mut().unwrap().refresh().unwrap();
        choose(&mut app);
        assert_eq!(app.notice, None);
        assert_eq!(app.pending_copy.take().as_deref(), Some("file.txt"));

        select(&mut app, "+two");
        open_menu(&mut app);
        std::fs::write("file.txt", "zero\none\ntwo\n").unwrap();
        app.status_view.as_mut().unwrap().refresh().unwrap();
        choose(&mut app);
        assert_eq!(app.pending_copy, None);
        assert_eq!(
            app.notice.as_deref(),
            Some("The line of file.txt is no longer selected")
        );
    }
    #[test]
    fn menus_offer_no_history_for_newly_added_files() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        std::fs::write("old.txt", "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add the file"]);
        std::fs::write("old.txt", "two\n").unwrap();
        std::fs::write("new.txt", "one\n").unwrap();
        git(&["add", "."]);
        std::fs::write("new.txt", "two\n").unwrap();
        std::fs::write("marked.txt", "one\n").unwrap();
        git(&["add", "-N", "marked.txt"]);
        let view = StatusView::load().unwrap();
        assert_eq!(view.snapshot.entries.len(), 4);
        for entry in &view.snapshot.entries {
            let item = view.row_item(&RowKey::File(entry.key.clone())).unwrap();
            assert_eq!(
                item.has_history(),
                item.title == "old.txt",
                "{}",
                item.title
            );
        }
        // Git can't stash files that are only marked to be added.
        git(&["rm", "-q", "--cached", "marked.txt"]);
        git(&["stash", "-q"]);
        let mut app = crate::stash::load_app(&[]).unwrap();
        app.switch_mode();
        app.ensure_show_rows();
        let mut titles = std::collections::BTreeSet::new();
        for row in 0..app.show_rows.len() {
            if app.show_rows[row].file.is_some() {
                let item = app.show_path_item(row, &Default::default()).unwrap();
                assert_eq!(
                    item.has_history(),
                    item.title == "old.txt",
                    "{}",
                    item.title
                );
                titles.insert(item.title);
            }
        }
        assert_eq!(titles.len(), 2);
    }
    #[test]
    fn diff_menus_offer_history_only_for_files_in_head() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["commit", "-q", "--allow-empty", "-m", "start"]);
        std::fs::write("old.txt", "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add the file"]);
        std::fs::write("old.txt", "two\n").unwrap();
        std::fs::write("new.txt", "one\n").unwrap();
        git(&["add", "."]);
        // Both files are new since HEAD~, but only one was committed.
        for args in [&["--cached"][..], &["HEAD"], &["HEAD~"]] {
            let args: Vec<_> = args.iter().map(|&arg| arg.to_owned()).collect();
            let mut app = crate::git::load_diff_app(&args).unwrap();
            app.ensure_show_rows();
            let mut titles = std::collections::BTreeSet::new();
            for row in 0..app.show_rows.len() {
                if app.show_rows[row].file.is_some() {
                    let item = app.show_path_item(row, &Default::default()).unwrap();
                    assert_eq!(item.has_history(), item.title == "old.txt", "{args:?}");
                    let opened = app
                        .show_path_history(row, &Default::default())
                        .and_then(|history| history.load());
                    assert_eq!(opened.is_ok(), item.has_history(), "{args:?}");
                    titles.insert(item.title);
                }
            }
            assert_eq!(titles.len(), 2, "{args:?}");
        }
    }
    #[test]
    fn commits_of_a_submodule_show_their_labels_and_copy_their_hashes() {
        use crate::{
            app::{App, Mode},
            input,
        };
        use crossterm::event::{Event, KeyCode};
        let mut commit = crate::operation::Commit {
            hash: "0123456789abcdef0123456789abcdef01234567".into(),
            label: Default::default(),
        };
        commit.label.push("Stopped at 0123456 Fix the layout");
        let mut child = StatusView::default();
        child.snapshot.state.commits.push(commit.clone());
        child.rebuild();
        let mut view = StatusView {
            snapshot: parse(b"1 .M S.M. 160000 160000 160000 11111111 11111111 module\0").unwrap(),
            ..StatusView::default()
        };
        let key = view.snapshot.entries[0].key.clone();
        view.patches.insert(key.clone(), String::new());
        view.expanded_folds.insert(key.clone());
        view.submodules.insert(key, child);
        view.rebuild();
        view.cursor = (view.rows.iter())
            .position(|row| row.key.hash().is_some())
            .unwrap();
        let line = view.rows[view.cursor].line().to_string();
        assert_eq!(line, format!("      {}", commit.label));

        let mut app = App::new(vec![crate::git::working_tree_commit(&view.summary())]);
        app.status_view = Some(view);
        app.mode = Mode::Status;
        input::handle(Event::Key(KeyCode::Char('y').into()), &mut app);
        assert_eq!(app.pending_copy, Some(commit.hash));
    }
    #[test]
    fn working_tree_detail_keyboard_mouse_and_conflict_sections() {
        use crate::{
            app::{App, Mode},
            input,
        };
        use crossterm::event::{
            Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        let mut view = StatusView { snapshot: parse(b"# branch.head feature\0u UU N... 100644 100644 100644 100644 a b c conflict.txt\0? new.txt\0").unwrap(), ..StatusView::default() };
        view.rebuild();
        let mut app = App::new(vec![crate::git::working_tree_commit(&view.summary())]);
        app.status_view = Some(view);
        app.mode = Mode::Status;
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("Log │ Status"));
        assert!(screen.contains("▼ Conflicts (1)"));
        assert!(screen.contains("both modified  conflict.txt"));
        input::handle(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut app,
        );
        assert!(app
            .status_view
            .as_ref()
            .unwrap()
            .collapsed
            .contains(&Group::Conflicts));
        input::handle(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            &mut app,
        );
        assert_eq!(app.mode, Mode::Log);
        input::handle(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: app.show_tab_start + 2,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            &mut app,
        );
        assert_eq!(app.mode, Mode::Status);
        assert!(app
            .status_view
            .as_ref()
            .unwrap()
            .collapsed
            .contains(&Group::Conflicts));
        for expected in [Mode::Log, Mode::Status, Mode::Log] {
            input::handle(
                Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
                &mut app,
            );
            assert_eq!(app.mode, expected);
        }
    }

    #[test]
    fn clean_and_unborn_status_render_without_commits() {
        for (record, expected) in [
            ("# branch.head main\0", "main · Working tree clean"),
            (
                "# branch.head main\0# branch.oid (initial)\0",
                "No commits yet",
            ),
            ("# branch.head (detached)\0", "Detached HEAD"),
        ] {
            let mut view = StatusView {
                snapshot: parse(record.as_bytes()).unwrap(),
                ..StatusView::default()
            };
            view.rebuild();
            let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
            terminal
                .draw(|frame| view.draw(frame, frame.area()))
                .unwrap();
            let heading: String = (0..80)
                .map(|x| terminal.backend().buffer()[(x, 0)].symbol())
                .collect();
            assert!(heading.contains(expected), "{heading}");
            assert_eq!(view.rows.len(), 3);
            for index in 0..3 {
                assert!(view.rows[index].text.starts_with("  "));
                view.cursor = index;
                view.toggle();
                assert!(view.collapsed.is_empty());
            }
        }
    }
}
