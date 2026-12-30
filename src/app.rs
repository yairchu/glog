use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    time::{Duration, Instant},
};

use tui_input::Input;

use crate::{
    diff::{self, FileSection},
    git::{self, Commit, CommitKind},
    keys::{Action, Keymap},
    pager::PagerView,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Status,
    Grep,
    GithubFile,
    RangeDiff,
    Log,
    Show,
}

#[derive(Clone, Debug)]
pub struct ShowRow {
    pub path: Option<crate::summary_paths::Path>,
    pub preview: Option<crate::images::Row>,
    pub text: String,
    pub source: usize,
    pub file: Option<usize>,
    pub folded: bool,
    pub summary: bool,
}

impl ShowRow {
    /// The file whose patch text this row displays.
    fn patch_file(&self) -> Option<usize> {
        self.file
            .filter(|_| !self.folded && !self.summary && self.preview.is_none())
    }

    /// Message entries are keyed by source line and never apply to patch rows.
    pub(crate) fn message_entry<'a, T>(&self, entries: &'a HashMap<usize, T>) -> Option<&'a T> {
        entries.get(&self.source).filter(|_| self.file.is_none())
    }
}

pub(crate) struct ShowLinkMenu {
    pub options: Vec<(String, Option<crate::commit_links::Target>)>,
    pub selected: usize,
    pull_request: Option<PullRequestCheck>,
}

/// Check the reference represented by the pending menu option.
struct PullRequestCheck {
    option: usize,
    number: u64,
    has_issue: bool,
    read: git::BackgroundRead<
        Result<Option<crate::github_pull_request::VerifiedPullRequest>, String>,
    >,
}

impl ShowLinkMenu {
    pub(crate) fn disabled(&self, option: usize) -> bool {
        self.options[option].1.is_none()
    }

    fn checking(&self) -> bool {
        self.pull_request.is_some()
    }

    fn poll(&mut self, status: &mut Option<String>) -> bool {
        use crate::commit_links::Target;

        let Some(check) = &self.pull_request else {
            return false;
        };
        let result = match check.read.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return false,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err("PR check stopped".into()),
        };
        let PullRequestCheck {
            option,
            number,
            has_issue,
            ..
        } = self.pull_request.take().unwrap();
        match result {
            Ok(Some(pr)) => {
                let url = pr.repository;
                let browse = format!("Browse PR #{number} commits");
                self.options[option] = if let Some(reason) = pr.unbrowsable {
                    (format!("{browse} ({})", reason.label()), None)
                } else {
                    (
                        browse,
                        Some(Target::PullRequest {
                            repository: url.clone(),
                            number,
                            issue_number: None,
                        }),
                    )
                };
                let open = (
                    format!("Open PR #{number} on GitHub"),
                    Some(Target::Url(format!("{url}/pull/{number}"))),
                );
                if has_issue {
                    self.options[option + 1] = open;
                } else {
                    self.options.insert(option + 1, open);
                    if self.selected > option {
                        self.selected += 1;
                    }
                }
            }
            Ok(None) | Err(_) => {
                let reason = if result.is_ok() {
                    format!("No matching PR for #{number}")
                } else {
                    format!("Couldn’t verify PR #{number}")
                };
                if has_issue {
                    self.options.remove(option);
                    if self.selected > option {
                        self.selected -= 1;
                    }
                    if result.is_err() {
                        *status = Some(reason);
                    }
                } else {
                    self.options[option] = (reason, None);
                }
            }
        }
        true
    }
}

struct SearchableShowLine<'a> {
    route: Vec<Vec<u8>>,
    source: usize,
    text: &'a str,
    unresolved_file: Option<(usize, &'a [u8])>,
    file: Option<&'a FileSection>,
}

struct HunkSearch {
    reverse: bool,
    cached_scopes: bool,
    /// The line the search starts after, as a route and source line.
    origin: (Vec<Vec<u8>>, usize),
    /// The header to recheck once its file's breadcrumbs resolve, so that
    /// each batch continues where the last one stopped.
    resume: Option<(Vec<Vec<u8>>, usize)>,
}

#[derive(Clone, Copy)]
pub enum ShowScroll {
    Cursor,
    Bottom,
    Search,
    PreserveCursorPosition(isize),
}

/// The kind of browsing session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum History {
    Log,
    Reflog,
    Blame,
    Stash,
    Branches,
    Bisect,
    RangeDiff,
    Grep,
    GithubSearch,
}

/// The command to repeat when this view watches its repository.
#[derive(Clone)]
pub enum WatchSource {
    /// A Log, which also shows the working tree when it starts at HEAD and
    /// is not limited to paths.
    Log {
        args: Vec<String>,
        /// Asked of Git once watching needs it, so unwatched Logs start
        /// without the extra Git processes.
        working_tree: std::sync::OnceLock<bool>,
        /// Resolved once, rather than on every poll and reload.
        worktree: std::sync::OnceLock<git::Worktree>,
    },
    Branches(Vec<String>),
    Bisect(Vec<String>),
    Stashes(Vec<String>),
    Reflog(Vec<String>),
    /// The tracked files matching these pathspecs.
    Files(Vec<String>),
    /// A branch's Log opened from a picker with these arguments.
    BranchLog {
        picker: Vec<String>,
        branch: crate::branches::Branch,
    },
}

/// Consume glog's watch flag while retaining values belonging to Git options.
pub(crate) fn watch_args(args: &[String]) -> (bool, Vec<String>) {
    let mut watch = false;
    let mut filtered = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--watch" {
            watch = true;
        } else {
            filtered.push(arg.clone());
            if matches!(arg.as_str(), "--date" | "-n" | "--max-count") {
                filtered.extend(args.next().cloned());
            }
        }
    }
    (watch, filtered)
}

/// A repository state, or why it could not be read.
pub type WatchSnapshot = Result<u64, String>;

/// When to retry a failed watch refresh. Backing off keeps a lasting
/// failure, such as a deleted branch, from reloading the view on every poll,
/// while a passing one, such as a lock held by another Git command, still
/// recovers on its own. A change to the repository, such as recreating the
/// branch, retries right away.
#[derive(Clone, Copy)]
struct WatchRetry {
    at: Instant,
    delay: Duration,
    /// The repository state the failed load read, when the snapshot
    /// succeeded.
    snapshot: Option<u64>,
}

impl WatchRetry {
    const FIRST_DELAY: Duration = Duration::from_secs(2);
    const MAX_DELAY: Duration = Duration::from_secs(60);
}

impl WatchSource {
    /// A Log of the current repository, with the working tree when Git
    /// finds that the arguments name no revision and no path.
    pub fn log(args: Vec<String>) -> Self {
        Self::Log {
            args,
            working_tree: std::sync::OnceLock::new(),
            worktree: std::sync::OnceLock::new(),
        }
    }

    /// Take this before loading the view, so that a change during the load
    /// is reloaded on the first poll.
    pub fn snapshot(&self, repository: Option<&git::Repository>) -> WatchSnapshot {
        match self {
            Self::Log { worktree, .. } if self.shows_working_tree(repository) => {
                git::watch_fingerprint_in(Self::worktree(worktree)?)
            }
            Self::Bisect(_) => crate::bisect::fingerprint(),
            Self::Stashes(_) | Self::Reflog(_) => git::reflog_fingerprint(),
            Self::Files(paths) => crate::grep::tracked_files_fingerprint(paths),
            _ => git::refs_fingerprint_at(repository),
        }
    }

    /// The watched worktree, resolved on first use.
    fn worktree(worktree: &std::sync::OnceLock<git::Worktree>) -> Result<&git::Worktree, String> {
        match worktree.get() {
            Some(worktree) => Ok(worktree),
            None => {
                let resolved = git::Worktree::current()?;
                Ok(worktree.get_or_init(|| resolved))
            }
        }
    }

    fn shows_working_tree(&self, repository: Option<&git::Repository>) -> bool {
        match self {
            Self::Log {
                args, working_tree, ..
            } if repository.is_none() => {
                *working_tree.get_or_init(|| git::log_shows_working_tree(args))
            }
            _ => false,
        }
    }

    pub fn load(&self, repository: Option<&git::Repository>) -> Result<git::LoadedLog, String> {
        self.load_cancellable(repository, &git::Cancel::default())
    }

    pub(crate) fn load_cancellable(
        &self,
        repository: Option<&git::Repository>,
        cancel: &git::Cancel,
    ) -> Result<git::LoadedLog, String> {
        Ok(match self {
            Self::Log { args, worktree, .. } if self.shows_working_tree(repository) => {
                git::load_log_with_working_tree(args, Self::worktree(worktree)?, cancel)?
            }
            Self::Log { args, .. } => git::load_log_cancellable(args, repository, cancel)?,
            Self::Branches(args) => crate::branches::load_watched(args)?.into(),
            Self::Bisect(args) => crate::bisect::load_app(args)?.commits.into(),
            Self::Stashes(args) => crate::stash::load_app(args)?.commits.into(),
            Self::Reflog(args) => git::load_reflog(args)?.into(),
            Self::Files(_) => return Err("Files have no commits to load".into()),
            Self::BranchLog { picker, branch } => {
                let rows = crate::branches::load_graph(picker)?;
                let args = crate::branches::followed_log_args(&rows, branch)?;
                git::load_log_at(&args, repository)?
            }
        })
    }
}

/// What a view shows, for its header and the view menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Title {
    /// A glog command's arguments.
    Command(String),
    /// A working tree file, which no Git command shows.
    Path(String),
}

impl std::ops::Deref for Title {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            Self::Command(text) | Self::Path(text) => text,
        }
    }
}

impl std::fmt::Display for Title {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self)
    }
}

#[cfg(test)]
impl<T: AsRef<str>> PartialEq<T> for Title {
    fn eq(&self, text: &T) -> bool {
        **self == *text.as_ref()
    }
}

impl<T: Into<String>> From<T> for Title {
    fn from(command: T) -> Self {
        Self::Command(command.into())
    }
}

/// A blame view to return to after blaming a parent.
struct BlameFrame {
    commits: Vec<Commit>,
    selected: usize,
    log_offset: usize,
    context: Title,
}

/// The repository and recorded endpoints of an expanded submodule patch.
struct SubmodulePatch {
    repository: git::Repository,
    old: String,
    new: String,
}

/// Every action that filters or folds history rows, so each history can
/// accept only the actions it supports in one place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogAction {
    Type(String),
    Merges,
    Reset,
    HideSelectedType,
    Fold,
    FoldAll,
}

/// The file section beneath a Show row of a view's own patch.
enum CursorFile<'a> {
    /// A row of an expanded submodule's nested diff, beneath its gitlink.
    Submodule {
        gitlink: &'a FileSection,
        view: &'a App,
        row: usize,
    },
    Own {
        file: &'a FileSection,
        /// The row's line within the file's patch.
        line: usize,
    },
}

/// A file section selected in Show, with the view that owns it.
struct ShowFile<'a> {
    app: &'a App,
    file: &'a FileSection,
    patch: String,
    line: usize,
}

impl ShowFile<'_> {
    /// The selected row, or the first change when a file header is selected,
    /// as it is in a collapsed file, so that the file opens where it changed.
    fn source_line(&self) -> usize {
        if crate::hunk::position(&self.patch, self.line).is_some() {
            return self.line;
        }
        crate::hunk::first_change(&self.patch).unwrap_or(self.line)
    }
}

/// The branches and tags at a commit, and any others, for copying their names.
fn copied_names<'a>(
    commit: &'a Commit,
    others: impl Iterator<Item = &'a str>,
    repository: Option<&git::Repository>,
) -> Vec<(String, String)> {
    let mut names = Vec::new();
    let decorated = commit.decorations.split(", ").filter_map(|decoration| {
        if let Some(name) = decoration
            .strip_prefix("tag: ")
            .or_else(|| decoration.strip_prefix("HEAD -> "))
        {
            return Some(name);
        }
        match decoration {
            "" | "HEAD" => None,
            // Short branch names can collide with Git's pseudo-decorations.
            "grafted" | "replaced" => git::read_command_at(repository)
                .args(["show-ref", "--hash", "--verify"])
                .arg(format!("refs/heads/{decoration}"))
                .output()
                .ok()
                .filter(|output| {
                    output.status.success()
                        && output.stdout.strip_suffix(b"\n") == Some(commit.hash.as_bytes())
                })
                .map(|_| decoration),
            name => Some(name),
        }
    });
    for name in decorated.chain(others) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
        .into_iter()
        .map(|name| (name.to_owned(), name.to_owned()))
        .collect()
}

/// A path for copying, unless it isn't text. Folders may end with a slash.
pub(crate) fn copied_path(path: &[u8]) -> Option<String> {
    let path = std::str::from_utf8(path).ok()?;
    Some(path.strip_suffix('/').unwrap_or(path).to_owned())
}

fn commit_title(commit: &Commit) -> String {
    match commit.kind {
        CommitKind::Revision => format!("Commit {}", commit.short_hash),
        // Its subject counts the files changed so far.
        CommitKind::WorkingTree => "Working tree".into(),
        _ => commit.subject.clone(),
    }
}

impl App {
    fn patch_sides(&self, file: &FileSection) -> Result<crate::blame::PatchSides, String> {
        Ok(match &self.submodule_patch {
            Some(patch) => crate::blame::PatchSides::Pair {
                old: Some(git::Version::Revision(patch.old.clone())),
                new: git::Version::Revision(patch.new.clone()),
            },
            // Only Git's tracked paths can be blamed.
            None if self.raw_untracked_files.contains(&file.key) => {
                crate::blame::PatchSides::Pair {
                    old: None,
                    new: git::Version::Untracked,
                }
            }
            None => match &self.diff_sides {
                Some(sides) => sides.clone()?,
                None => crate::blame::PatchSides::of(
                    self.commits
                        .get(self.selected)
                        .ok_or("No commit selected")?,
                    file,
                )?,
            },
        })
    }

    /// Whether the patch converted the file's text. Submodule and untracked
    /// patches are raw, as is a patch from a blame that was.
    fn patch_textconv(&self, file: &FileSection) -> bool {
        self.submodule_patch.is_none()
            && !self.raw_untracked_files.contains(&file.key)
            && self.commits.get(self.selected).is_none_or(Commit::textconv)
    }
}

/// GitHub comparisons of dependency pins, keyed by file index, then by the
/// source line of the patch row whose revision they underline, with the
/// reads of files still being linked. Clearing drops both together.
#[derive(Default)]
struct PinLinks {
    links: HashMap<usize, HashMap<usize, Vec<crate::commit_links::Link>>>,
    reads: HashMap<usize, git::BackgroundRead<HashMap<usize, Vec<crate::commit_links::Link>>>>,
}

impl PinLinks {
    fn started(&self, file: usize) -> bool {
        self.links.contains_key(&file) || self.reads.contains_key(&file)
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

struct PendingMessageLink {
    revision: String,
    task: crate::activity::Task,
    read: git::BackgroundRead<Result<Box<App>, String>>,
}

/// Links are resolved on first display, so revisiting a commit runs no Git process.
struct CachedShow {
    text: String,
    links: Option<HashMap<usize, Vec<crate::commit_links::Link>>>,
    /// The session's context lines when the text loaded.
    context: Option<u32>,
}

/// A fixup row's link to the commit it names, by Log row index.
#[derive(Clone, Copy, Debug)]
pub struct LogLink {
    pub from: usize,
    pub target: usize,
}

struct LogBookmark {
    hash: String,
    offset: usize,
    /// The filters following cleared, to hide again on return.
    shown_type: Option<String>,
    shown_merges: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct KeyboardLayoutHint {
    pub letter: char,
    pub since: Instant,
    pub flashing: bool,
}

impl KeyboardLayoutHint {
    pub fn new(letter: char) -> Self {
        Self {
            letter,
            since: Instant::now(),
            flashing: true,
        }
    }
}

#[derive(PartialEq, Eq)]
struct EditorSelection {
    mode: Mode,
    history: History,
    revision: Option<String>,
    row: EditorRow,
}

#[derive(PartialEq, Eq)]
enum EditorRow {
    Show(Vec<Vec<u8>>, usize),
    Status(Option<crate::status::RowKey>),
    Cursor(usize),
}

struct EditorDiagnosis {
    selection: EditorSelection,
    message: String,
    read: git::BackgroundRead<Option<String>>,
}

pub struct App {
    pub activity: crate::activity::Indicator,
    pub(crate) views: crate::views::Session,
    pub view_menu: Option<usize>,
    pub(crate) show_link_menu: Option<ShowLinkMenu>,
    pub(crate) item_menu: Option<crate::item_actions::Menu>,
    pub images: crate::images::Images,
    pub status_view: Option<crate::status::StatusView>,
    pub grep_view: Option<crate::grep::View>,
    pub range_diff_view: Option<crate::range_diff::View>,
    pub github_file_view: Option<crate::github_search::FileView>,
    pending_command: Option<crate::git::BackgroundRead<Result<Box<App>, String>>>,
    pending_github_file: Option<crate::github_search::Pending>,
    pending_message_link: Option<PendingMessageLink>,
    pub(crate) branch_pull_requests: crate::branches::pull_requests::State,
    pub(crate) branch_similarity: crate::branches::similarity::State,
    pending_branch_diff:
        Option<git::BackgroundRead<Result<crate::branches::remote_diff::Loaded, String>>>,
    pub branch_diff_button: Option<ratatui::layout::Rect>,
    pub commits: Vec<Commit>,
    pub(crate) pending_reflog: Option<git::PendingReflog>,
    pending_interchanges: Option<git::interchanges::Pending>,
    /// The last completed marker read, kept so refreshes need not flicker.
    interchanges: Option<std::sync::Arc<git::interchanges::Bases>>,
    pub history: History,
    pub pending_blame: Option<crate::blame::FileSnapshot>,
    blame_stack: Vec<BlameFrame>,
    // Scroll the Log so the selection is centered on the next draw.
    pub center_selection: bool,
    pub log_folds: crate::log_folds::LogFolds,
    /// Each Log commit's fixup target, resolved with its folds' layout.
    pub fixups: Vec<Option<crate::fixups::Target>>,
    pub log_format: crate::log_format::LogFormat,
    log_date_column: Option<crate::log_format::DateColumn>,
    pub selected: usize,
    pub mode: Mode,
    pub log_offset: usize,
    // Viewport offsets are screen rows; the cursor indexes logical Show rows.
    pub show_offset: usize,
    pub show_cursor: usize,
    // Associate a wrapped continuation with its logical row so jumps to other
    // rows cannot accidentally inherit a continuation.
    show_continuation: (usize, usize),
    pub show_text: String,
    /// The session's context lines when `show_text` loaded, to reload it
    /// once they change.
    show_context: Option<u32>,
    pub show_links: HashMap<usize, Vec<crate::commit_links::Link>>,
    pub show_message_styles: HashMap<usize, crate::message_format::Ranges>,
    pub visible_show_links: Vec<(ratatui::layout::Rect, crate::commit_links::Target)>,
    reference_back: Option<Box<App>>,
    /// The command line that reopens this followed view, if any. Restarting
    /// a followed view without one reopens the view it was followed from.
    followed_args: Option<Vec<String>>,
    /// The date style of Blames opened from this view, or None for Git's
    /// configured one. Views opened from this one inherit it unless their
    /// command requests another.
    pub(crate) blame_date: Option<String>,
    /// When to color the branch list printed on quitting, if its command says.
    pub(crate) branch_color: crate::print::ColorWhen,
    followed_show_reference: bool,
    log_back: Vec<LogBookmark>,
    pub visible_log_links: Vec<(ratatui::layout::Rect, LogLink)>,
    pub visible_log_urls: Vec<(ratatui::layout::Rect, String)>,
    /// Branch names leaving the history, which open the branch's own Log.
    pub visible_log_forks: Vec<(ratatui::layout::Rect, git::Fork)>,
    /// Remotes rarely change during a session, so look up issue links once.
    github_repository: Option<Option<String>>,
    // Explicit repository for views reached across a submodule boundary.
    repository: Option<git::Repository>,
    // Each browser opener still running, which may yet report an error.
    browser_results: Vec<crate::commit_links::BrowserResult>,
    pub visible_show_paths: Vec<(ratatui::layout::Rect, usize, crate::summary_paths::Target)>,
    pub summary_cursor: crate::path_groups::Cursor,
    collapsed_directories: HashSet<Vec<u8>>,
    pub file_filters: crate::file_filters::Filters,
    pub file_filter_buttons: Vec<(ratatui::layout::Rect, Option<crate::file_filters::Category>)>,
    pub show_stat: bool,
    pub code_stats: bool,
    pub code_stats_button: Option<ratatui::layout::Rect>,
    pub stat_unit: crate::diff_stats::Unit,
    pub stat_unit_button: Option<ratatui::layout::Rect>,
    text_counts: crate::code_stats::BackgroundCounts<Vec<u8>, crate::diff_stats::TextCounts>,
    code_counts: crate::code_stats::ShowCounts,
    // Status shares show_stat, so it can change while Show's rows are hidden.
    show_rows_stat: bool,
    stat_bookmark: Option<(Vec<u8>, usize, Option<crate::images::Row>)>,
    stat_submodule_bookmark: Option<(Vec<u8>, usize)>,
    pub show_rows: Vec<ShowRow>,
    // Start of each wrapped row, followed by the total screen height.
    pub show_row_starts: Vec<usize>,
    // The width show_row_starts wraps rows to.
    pub show_rows_width: u16,
    pub(crate) show_wrap: bool,
    pub(crate) show_pan: crate::pager::Pan,
    pub(crate) blame_pan: crate::pager::Pan,
    pub(crate) blame_wrap: crate::ui::BlameWrap,
    pub(crate) hide_blame_line_numbers: bool,
    pub show_scroll: Option<ShowScroll>,
    pub status: Option<String>,
    /// What the last key or click came to, shown until the next one.
    pub notice: Option<String>,
    pub(crate) keyboard_layout_hint: Option<KeyboardLayoutHint>,
    /// Whether the terminal last reported having focus. Terminals that don't
    /// report focus leave this set.
    pub focused: bool,
    pub search: Option<crate::search::Query>,
    pub search_input: Option<Input>,
    pub command_input: Option<Input>,
    /// While Tab cycles completions: all of them, and the one shown.
    completing: Option<(Vec<crate::help::Completion>, usize)>,
    prompt_candidates: crate::prompt_operands::Candidates,
    pub search_reverse: bool,
    pub(crate) search_input_reverse: bool,
    pub(crate) search_input_regex: bool,
    pub search_match: Option<(Mode, usize)>,
    // Several hidden gitlink lines share one visible summary row.
    show_search_location: Option<(Vec<Vec<u8>>, usize)>,
    pub help: Option<crate::ui::Help>,
    pub help_scroll: crate::ui::HelpScroll,
    pub log_row_origin: u16,
    pub type_buttons: Vec<(ratatui::layout::Rect, LogAction)>,
    pub visible_log_rows: Vec<Option<usize>>,
    pub bisect_graph: Option<crate::bisect::Graph>,
    pub visible_bisect_gaps: Vec<(ratatui::layout::Rect, usize, crate::compact_graph::Edge)>,
    pub show_row_origin: u16,
    pub visible_show_rows: usize,
    pub watch: bool,
    pub watch_source: Option<WatchSource>,
    // The repository state the view was last loaded from.
    watch_snapshot: Option<u64>,
    watch_retry: Option<WatchRetry>,
    pub context: Title,
    pub title_command: Option<String>,
    pub title_revision: Option<String>,
    pub log_tab_start: u16,
    pub log_tab_end: u16,
    pub show_tab_start: u16,
    pub show_tab_end: u16,
    pub quit: bool,
    /// Quitting to start the installed glog in this view.
    pub restart: bool,
    pub(crate) prompt_launch_args: Vec<String>,
    pub exit_on_esc: bool,
    /// Exit, saying so, when the launched view turns out to have nothing to
    /// show, rather than opening it empty, as restarts and watched views do.
    pub exit_when_empty: bool,
    pub pending_history: Option<Vec<String>>,
    pub show_paths: Vec<String>,
    pub redraw: bool,
    editor_diagnosis: Option<EditorDiagnosis>,
    pub pending_editor: Option<std::process::Command>,
    /// Text to put in the clipboard.
    pub pending_copy: Option<String>,
    histories: crate::prompt_history::Histories,
    pub keys: Keymap,
    history_index: usize,
    history_draft: Input,
    history_draft_regex: bool,
    cache: HashMap<String, CachedShow>,
    cache_order: VecDeque<String>,
    show_files: Vec<FileSection>,
    hunk_scopes: HashMap<usize, HashMap<usize, String>>,
    pin_links: PinLinks,
    pending_hunk_search: Option<HunkSearch>,
    // Raw untracked patches stay raw after their lazy placeholders are replaced.
    raw_untracked_files: HashSet<Vec<u8>>,
    expanded_folds: HashSet<Vec<u8>>,
    collapsed_patches: HashSet<Vec<u8>>,
    submodules: HashMap<Vec<u8>, Box<App>>,
    submodule_rows: HashMap<usize, (Vec<u8>, usize)>,
    submodule_patch: Option<SubmodulePatch>,
    /// The versions a `glog diff` patch compares, resolved when it loaded.
    pub diff_sides: Option<Result<crate::blame::PatchSides, String>>,
}

/// The glog command line running `command` with `args`.
fn command_line(command: &str, args: impl IntoIterator<Item = String>) -> Vec<String> {
    std::iter::once(command.to_owned()).chain(args).collect()
}

impl App {
    pub fn new(loaded: impl Into<git::LoadedLog>) -> Self {
        let git::LoadedLog {
            commits,
            interchanges,
        } = loaded.into();
        let mut app = Self {
            activity: Default::default(),
            views: crate::views::Session::default(),
            view_menu: None,
            show_link_menu: None,
            item_menu: None,
            images: crate::images::Images::default(),
            status_view: None,
            grep_view: None,
            range_diff_view: None,
            github_file_view: None,
            pending_command: None,
            pending_github_file: None,
            pending_message_link: None,
            branch_pull_requests: Default::default(),
            branch_similarity: Default::default(),
            pending_branch_diff: None,
            branch_diff_button: None,
            pending_reflog: None,
            pending_interchanges: interchanges,
            interchanges: None,
            history: match commits
                .first()
                .and_then(|commit| commit.annotation.as_ref())
            {
                None => History::Log,
                Some(git::Annotation::Reflog(_)) => History::Reflog,
                Some(git::Annotation::Blame(_)) => History::Blame,
                Some(git::Annotation::Stash(_)) => History::Stash,
                Some(git::Annotation::Branch(_)) => History::Branches,
                Some(git::Annotation::Bisect(_)) => History::Bisect,
            },
            commits,
            pending_blame: None,
            blame_stack: Vec::new(),
            center_selection: false,
            log_folds: crate::log_folds::LogFolds::default(),
            fixups: Vec::new(),
            log_format: crate::log_format::LogFormat::default(),
            log_date_column: None,
            selected: 0,
            mode: Mode::Log,
            log_offset: 0,
            show_offset: 0,
            show_cursor: 0,
            show_continuation: (0, 0),
            show_text: String::new(),
            show_context: None,
            show_links: HashMap::new(),
            show_message_styles: HashMap::new(),
            visible_show_links: Vec::new(),
            reference_back: None,
            followed_args: None,
            blame_date: None,
            branch_color: crate::print::ColorWhen::default(),
            followed_show_reference: false,
            log_back: Vec::new(),
            visible_log_links: Vec::new(),
            visible_log_urls: Vec::new(),
            visible_log_forks: Vec::new(),
            github_repository: None,
            repository: None,
            browser_results: Vec::new(),
            visible_show_paths: Vec::new(),
            summary_cursor: crate::path_groups::Cursor::default(),
            collapsed_directories: HashSet::new(),
            file_filters: crate::file_filters::Filters::default(),
            file_filter_buttons: Vec::new(),
            show_stat: false,
            code_stats: false,
            code_stats_button: None,
            stat_unit: Default::default(),
            stat_unit_button: None,
            text_counts: Default::default(),
            code_counts: Default::default(),
            show_rows_stat: false,
            stat_bookmark: None,
            stat_submodule_bookmark: None,
            show_rows: Vec::new(),
            show_row_starts: Vec::new(),
            show_rows_width: 0,
            show_wrap: true,
            show_pan: Default::default(),
            blame_pan: Default::default(),
            blame_wrap: Default::default(),
            hide_blame_line_numbers: false,
            show_scroll: None,
            status: None,
            notice: None,
            keyboard_layout_hint: None,
            focused: true,
            search: None,
            search_input: None,
            command_input: None,
            completing: None,
            prompt_candidates: Default::default(),
            search_reverse: false,
            search_input_reverse: false,
            search_input_regex: false,
            search_match: None,
            show_search_location: None,
            help: None,
            help_scroll: crate::ui::HelpScroll::default(),
            log_row_origin: 0,
            type_buttons: Vec::new(),
            visible_log_rows: Vec::new(),
            bisect_graph: None,
            visible_bisect_gaps: Vec::new(),
            show_row_origin: 0,
            visible_show_rows: 0,
            watch: false,
            watch_source: None,
            watch_snapshot: None,
            watch_retry: None,
            context: String::new().into(),
            title_command: None,
            title_revision: None,
            log_tab_start: 7,
            log_tab_end: 12,
            show_tab_start: 13,
            show_tab_end: 19,
            quit: false,
            restart: false,
            prompt_launch_args: Vec::new(),
            exit_on_esc: false,
            exit_when_empty: false,
            pending_history: None,
            show_paths: Vec::new(),
            redraw: false,
            editor_diagnosis: None,
            pending_editor: None,
            pending_copy: None,
            histories: Default::default(),
            keys: Keymap::default(),
            history_index: 0,
            history_draft: Input::default(),
            history_draft_regex: false,
            cache: HashMap::new(),
            cache_order: VecDeque::new(),
            show_files: Vec::new(),
            hunk_scopes: HashMap::new(),
            pin_links: PinLinks::default(),
            pending_hunk_search: None,
            raw_untracked_files: HashSet::new(),
            expanded_folds: HashSet::new(),
            collapsed_patches: HashSet::new(),
            submodules: HashMap::new(),
            submodule_rows: HashMap::new(),
            submodule_patch: None,
            diff_sides: None,
        };
        if matches!(
            app.history,
            History::Reflog | History::Branches | History::Bisect
        ) {
            app.refresh_log_folds();
            app.ensure_log_selection();
        }
        app
    }

    /// Display range-diff as text, without interpreting its nested patches.
    pub fn range_diff(view: crate::range_diff::View) -> Self {
        let mut app = Self::new(Vec::new());
        app.history = History::RangeDiff;
        app.mode = Mode::RangeDiff;
        app.range_diff_view = Some(view);
        app
    }

    /// Blame without attribution columns is a plain file view: line history
    /// starts from a visible column.
    pub fn file_view(&self) -> bool {
        self.history == History::Blame
            && !crate::log_format::Field::ATTRIBUTION
                .into_iter()
                .any(|field| self.log_format.shows(field))
    }

    /// Switch between the file view and all of Blame's columns.
    pub fn toggle_attribution(&mut self) {
        let show = self.file_view();
        if show && !self.ensure_blame() {
            return;
        }
        for field in crate::log_format::Field::ATTRIBUTION {
            if self.log_format.shows(field) != show {
                self.log_format.toggle(field);
            }
        }
        self.search_match = None;
        self.status = None;
    }

    /// Explain how to reach line history when the file view has none.
    fn refuse_in_file_view(&mut self) -> bool {
        if self.file_view() {
            self.status = Some(format!(
                "Line history needs blame columns.{}",
                self.keys.advice(Action::BlameColumns, "show them")
            ));
        }
        self.file_view()
    }

    /// Describe the session, keeping the title stable while browsing commits.
    pub(crate) fn terminal_title(&self, main_repository: &std::path::Path) -> String {
        if self.history == History::GithubSearch {
            return format!("GitHub · {}", self.context)
                .chars()
                .filter(|ch| !ch.is_control())
                .collect();
        }
        let directory = self
            .repository
            .as_ref()
            .map_or(main_repository, |repo| repo.directory());
        let folder = directory
            .file_name()
            .unwrap_or(directory.as_os_str())
            .to_string_lossy();
        let status_session = self.mode == Mode::Status
            || (self.watch
                && self
                    .watch_source
                    .as_ref()
                    .is_some_and(|source| source.shows_working_tree(self.repository.as_ref())));
        let label = if status_session {
            "Status"
        } else if let Some(command) = &self.title_command {
            command
        } else {
            match self.history {
                History::Log => "Log",
                History::Reflog => "Reflog",
                History::Blame => "Blame",
                History::Stash => "Stash",
                History::Branches => "Branches",
                History::Bisect => "Bisect",
                History::RangeDiff => "Range diff",
                History::Grep => "Grep",
                History::GithubSearch => "GitHub search",
            }
        };
        let revision = self
            .title_revision
            .as_deref()
            .filter(|_| self.history == History::Log && !status_session);
        let title = match revision {
            Some(revision) => format!("{label} {revision} ({folder})"),
            None => format!("{label} ({folder})"),
        };
        // Repository paths may contain terminal control characters.
        title.chars().filter(|ch| !ch.is_control()).collect()
    }

    pub(crate) fn set_repository(&mut self, repository: Option<git::Repository>) {
        self.log_folds.set_repository(repository.clone());
        self.github_repository = None;
        self.repository = repository;
    }

    /// Resolve attribution only once a column needs it.
    /// Keep the file and pending request intact on failure so the user can retry.
    pub fn ensure_blame(&mut self) -> bool {
        let Some(file) = &self.pending_blame else {
            return true;
        };
        match file.blame(self.blame_date.as_deref()) {
            Ok(commits) => {
                self.commits = commits;
                self.selected = self.selected.min(self.commits.len().saturating_sub(1));
                self.pending_blame = None;
                self.search_match = None;
                self.status = None;
                true
            }
            Err(error) => {
                self.status = Some(error);
                false
            }
        }
    }

    fn load_history(&mut self) {
        let Some(args) = self.pending_history.clone() else {
            return;
        };
        let repository = self.repository.as_ref();
        let origin_history = self
            .commits
            .get(self.selected)
            .and_then(|commit| self.reference_log(&commit.hash));
        match origin_history.map_or_else(
            || match &self.watch_source {
                Some(source) if self.watch => source.load(repository),
                _ => git::load_log_at(&args, repository),
            },
            Ok,
        ) {
            Ok(commits) => {
                self.pending_history = None;
                self.replace_commits(commits);
            }
            Err(error) => self.status = Some(format!("Could not load history: {error}")),
        }
    }

    pub fn bisect_controls(&self) -> &[crate::bisect::Control] {
        match self
            .commits
            .get(self.selected)
            .and_then(|row| row.annotation.as_ref())
        {
            Some(git::Annotation::Bisect(entry)) => &entry.gaps,
            _ => &[],
        }
    }

    pub fn focused_bisect_gap(&self) -> Option<crate::compact_graph::Edge> {
        let focus = self.bisect_graph.as_ref()?.focus.as_ref()?;
        self.bisect_controls()
            .iter()
            .any(|control| &control.edge == focus)
            .then(|| focus.clone())
    }

    fn move_bisect_row(&mut self, delta: isize, amount: usize) {
        let focused = self.focused_bisect_gap();
        let Some(graph) = &mut self.bisect_graph else {
            return;
        };
        let current = graph.display.selected(self.selected, focused.as_ref());
        let next = if delta < 0 {
            current.saturating_sub(amount)
        } else {
            current
                .saturating_add(amount)
                .min(graph.display.rows.len().saturating_sub(1))
        };
        let Some(row) = graph.display.rows.get(next) else {
            return;
        };
        match &row.target {
            crate::bisect::Target::Commit(index) => {
                self.selected = *index;
                graph.focus = None;
            }
            crate::bisect::Target::Gap { source, control } => {
                self.selected = *source;
                graph.focus = Some(control.edge.clone());
            }
        }
    }

    pub fn move_bisect_gap(&mut self, right: bool) {
        let controls = self.bisect_controls();
        let focused = self.focused_bisect_gap();
        let index = controls
            .iter()
            .position(|control| Some(&control.edge) == focused.as_ref());
        let next = match (index, right) {
            (None, true) => Some(0),
            (None, false) | (Some(0), false) => None,
            (Some(index), true) => Some((index + 1).min(controls.len().saturating_sub(1))),
            (Some(index), false) => Some(index - 1),
        };
        let edge = next
            .and_then(|index| controls.get(index))
            .map(|control| control.edge.clone());
        if let Some(graph) = &mut self.bisect_graph {
            graph.focus = edge;
        }
    }

    pub fn toggle_bisect_gap(&mut self) {
        let edge = self
            .focused_bisect_gap()
            .or_else(|| {
                self.bisect_controls()
                    .first()
                    .map(|control| control.edge.clone())
            })
            .or_else(|| {
                self.bisect_graph
                    .as_ref()?
                    .containing(&self.commits.get(self.selected)?.hash)
            });
        let Some(edge) = edge else { return };
        let source = self
            .commits
            .iter()
            .position(|row| row.hash == edge.from)
            .unwrap_or(self.selected);
        let Some(graph) = &mut self.bisect_graph else {
            return;
        };
        graph.focus = Some(edge.clone());
        match graph.toggle(&edge) {
            Ok(rows) => {
                self.selected = source;
                self.replace_commits(rows);
            }
            Err(error) => self.status = Some(error),
        }
    }

    pub fn click_bisect_gap(&mut self, row: usize, edge: crate::compact_graph::Edge) {
        let activate = self.selected == row && self.focused_bisect_gap().as_ref() == Some(&edge);
        self.selected = row;
        if let Some(graph) = &mut self.bisect_graph {
            graph.focus = Some(edge);
        }
        if activate {
            self.toggle_bisect_gap();
        }
    }

    pub fn open_bisect(&mut self) {
        if !self
            .status_view
            .as_ref()
            .is_some_and(|view| view.has_bisect())
        {
            return;
        }
        let loaded = crate::bisect::load_app(&["--watch".into()]).and_then(|mut target| {
            if target.commits.is_empty() {
                return Err("No bisect session in progress".into());
            }
            target.context = "bisect log".into();
            target.github_repository = self.github_repository.clone();
            target.file_filters = self.file_filters.clone();
            Ok(target)
        });
        self.enter_followed(loaded, Some(command_line("bisect", ["--watch".into()])));
    }

    pub fn open_status(&mut self) {
        let view = self.status_view.get_or_insert_with(|| {
            crate::status::StatusView::load().unwrap_or_else(crate::status::StatusView::unavailable)
        });
        view.enable_images(self.images.enabled);
        view.set_code_stats(self.code_stats);
        view.set_stat_unit(self.stat_unit);
        if view.show_stat != self.show_stat {
            view.toggle_stat();
        }
        self.search_input = None;
        // Messages from the previous view, such as search results, do not apply.
        self.status = None;
        self.mode = Mode::Status;
    }

    pub fn has_log_view(&self) -> bool {
        !matches!(
            self.history,
            History::RangeDiff | History::Grep | History::GithubSearch
        ) && !self.commits.get(self.selected).is_some_and(|commit| {
            matches!(
                commit.kind,
                CommitKind::Comparison { .. } | CommitKind::Staged | CommitKind::Unstaged
            )
        })
    }

    /// Open the selected row's commit, or in the file view, a symlink's target.
    pub fn open_log_row(&mut self) {
        let link = self
            .commits
            .get(self.selected)
            .filter(|_| self.file_view())
            .and_then(Commit::blame)
            .filter(|line| line.is_symlink());
        match link.map(|line| crate::blame::load_symlink_target(&line.file)) {
            Some(loaded) => self.enter_source_view(loaded),
            None => self.switch_mode(),
        }
    }

    pub fn switch_mode(&mut self) {
        // Branches have no detail view; Enter and clicks open a branch's Log.
        if self.history == History::Branches {
            return;
        }
        if self.mode == Mode::Log && self.refuse_in_file_view() {
            return;
        }
        if !self.has_log_view() {
            return;
        }
        if self.mode == Mode::Log
            && (self.opening_reflog() || !self.log_folds.visible(self.selected))
        {
            return;
        }
        if self.mode == Mode::Log
            && self
                .commits
                .get(self.selected)
                .is_some_and(|commit| commit.kind == CommitKind::WorkingTree)
        {
            self.open_status();
            return;
        }
        self.mode = if self.mode == Mode::Log {
            Mode::Show
        } else {
            Mode::Log
        };
        if self.mode == Mode::Show {
            self.load_show();
        } else {
            // Folds and filters waiting for omitted history may have hidden
            // the commit Show had open.
            self.ensure_log_selection();
            self.load_history();
        }
    }

    /// The full-screen text view of the current mode, if it has one.
    pub fn pager_view(&mut self) -> Option<&mut dyn PagerView> {
        match self.mode {
            Mode::Grep => self.grep_view.as_mut().map(|view| view as _),
            Mode::RangeDiff => self.range_diff_view.as_mut().map(|view| view as _),
            Mode::GithubFile => self
                .github_file_view
                .as_mut()
                .map(|view| &mut view.pager as _),
            Mode::Log | Mode::Show | Mode::Status => None,
        }
    }

    /// Whether there is nothing to browse.
    pub fn is_empty(&mut self) -> bool {
        match self.pager_view() {
            Some(view) => view.is_empty(),
            None => self.commits.is_empty(),
        }
    }

    pub fn move_by(&mut self, delta: isize, page: usize) {
        match self.mode {
            Mode::Status => {}
            Mode::Grep | Mode::RangeDiff | Mode::GithubFile => {
                if let Some(view) = self.pager_view() {
                    if delta.abs() == 1 {
                        view.move_by(delta);
                    } else {
                        view.page(delta);
                    }
                }
            }
            Mode::Log => {
                if self.commits.is_empty() {
                    return;
                }
                let amount = if delta.abs() == 1 { 1 } else { page.max(1) };
                if self.history == History::Bisect && self.bisect_graph.is_some() {
                    self.move_bisect_row(delta, amount);
                } else if self.history == History::Blame && self.blame_wrap.enabled {
                    crate::ui::move_wrapped_blame(self, delta.signum() * amount as isize);
                } else {
                    self.selected = self.log_selection(delta, amount);
                }
            }
            Mode::Show => {
                self.ensure_show_layout();
                // Explicit movement supersedes a reveal queued by an earlier
                // key in the same input burst, before the next frame.
                self.show_scroll = None;
                let amount = if delta.abs() == 1 { 1 } else { page.max(1) };
                let screen = self
                    .show_cursor_screen()
                    .saturating_add_signed(if delta < 0 {
                        -(amount as isize)
                    } else {
                        amount as isize
                    });
                self.set_show_cursor_screen(screen);
            }
        }
    }

    pub(crate) fn text_view(&self) -> bool {
        self.mode == Mode::Show || (self.mode == Mode::Log && self.history == History::Blame)
    }

    pub(crate) fn toggle_text_wrap(&mut self) {
        if self.mode == Mode::Show {
            self.set_show_wrap(!self.show_wrap);
        } else {
            self.set_blame_wrap(!self.blame_wrap.enabled);
        }
    }

    fn set_show_wrap(&mut self, wrap: bool) {
        if self.show_wrap == wrap {
            return;
        }
        // A view not yet drawn keeps its own initial scroll request.
        let drawn = self.show_rows_width > 0;
        if drawn {
            self.ensure_show_layout();
            let position = self.show_cursor_screen() as isize - self.show_offset as isize;
            self.show_scroll = Some(ShowScroll::PreserveCursorPosition(position));
        }
        self.show_wrap = wrap;
        self.show_pan.offset = 0;
        self.show_row_starts.clear();
    }

    fn set_blame_wrap(&mut self, wrap: bool) {
        if self.blame_wrap.enabled != wrap {
            self.blame_wrap.toggle();
            self.blame_pan.offset = 0;
        }
    }

    /// Start blame content that replaced the previous one at its own origin.
    fn replace_blame_viewport(&mut self) {
        self.blame_pan.offset = 0;
        self.blame_wrap.forget_position();
    }

    pub(crate) fn pan_text(&mut self, right: bool) {
        if self.mode == Mode::Show {
            if self.show_wrap {
                self.ensure_show_layout();
                if !right || self.show_pan.max == 0 {
                    return;
                }
                self.toggle_text_wrap();
            }
            self.show_pan.step(right);
            if matches!(self.show_scroll, Some(ShowScroll::Search)) {
                self.show_scroll = None;
            }
        } else {
            if self.blame_wrap.enabled {
                if !right || self.blame_pan.max == 0 {
                    return;
                }
                self.toggle_text_wrap();
            }
            self.blame_pan.step(right);
            self.blame_wrap.reveal_search = false;
        }
    }

    /// Rebuild wrapping invalidated by an earlier input in the same burst,
    /// using the last drawn width until the next frame supplies a new one.
    fn ensure_show_layout(&mut self) {
        let width = self.show_rows_width;
        if width > 0 {
            crate::ui::layout_show_rows(self, width);
        }
    }

    pub fn show_cursor_continuation(&self) -> usize {
        if self.show_continuation.0 != self.show_cursor {
            return 0;
        }
        let height = self
            .show_row_starts
            .get(self.show_cursor + 1)
            .zip(self.show_row_starts.get(self.show_cursor))
            .map_or(1, |(end, start)| end - start);
        self.show_continuation.1.min(height.saturating_sub(1))
    }

    pub fn show_cursor_screen(&self) -> usize {
        self.show_row_starts
            .get(self.show_cursor)
            .copied()
            .unwrap_or(self.show_cursor)
            + self.show_cursor_continuation()
    }

    pub fn set_show_cursor_screen(&mut self, screen: usize) {
        let total = self
            .show_row_starts
            .last()
            .copied()
            .unwrap_or(self.show_rows.len());
        let screen = screen.min(total.saturating_sub(1));
        self.show_cursor = self.show_row_at_screen(screen);
        let start = self
            .show_row_starts
            .get(self.show_cursor)
            .copied()
            .unwrap_or(self.show_cursor);
        self.show_continuation = (self.show_cursor, screen.saturating_sub(start));
    }

    pub fn scroll_show(&mut self, delta: isize) {
        self.ensure_show_layout();
        let height = self.visible_show_rows.max(1);
        let total = self
            .show_row_starts
            .last()
            .copied()
            .unwrap_or(self.show_rows.len());
        let max_offset = total.saturating_sub(height);
        self.show_offset = if delta < 0 {
            self.show_offset.saturating_sub(delta.unsigned_abs())
        } else {
            self.show_offset
                .saturating_add(delta as usize)
                .min(max_offset)
        };
        let screen = self
            .show_cursor_screen()
            .clamp(self.show_offset, self.show_offset + height - 1);
        self.set_show_cursor_screen(screen);
    }

    pub fn move_selection(&mut self, delta: isize) -> bool {
        if !self.has_log_view() {
            return false;
        }
        // Standalone Show starts at the newest commit in its history.
        // A message link can open a commit farther down the origin's log.
        if delta < 0 && self.pending_history.is_some() && !self.has_show_reference_back() {
            return false;
        }
        let previous = self
            .commits
            .get(self.selected)
            .map(|commit| commit.hash.clone());
        self.load_history();
        if self.commits.is_empty() {
            return false;
        }
        // Loading path-filtered history may already move off an unmatched
        // starting commit. Do not skip the first match by moving again.
        if self.commits.get(self.selected).map(|commit| &commit.hash) != previous.as_ref() {
            return true;
        }
        let selected = self.adjacent_selection(delta);
        if selected == self.selected {
            return false;
        }
        self.selected = selected;
        true
    }

    /// Move to the previous or next commit, or blame chunk.
    pub fn move_adjacent(&mut self, delta: isize) {
        if self.refuse_in_file_view() {
            return;
        }
        self.selected = self.adjacent_selection(delta);
    }

    fn adjacent_selection(&self, delta: isize) -> usize {
        if self.history != History::Blame || self.commits.is_empty() {
            return self.log_selection(delta, 1);
        }
        let starts_chunk = |index: usize| {
            self.commits[index]
                .blame()
                .is_none_or(|line| line.starts_chunk)
        };
        if delta > 0 {
            return (self.selected + 1..self.commits.len())
                .find(|&index| starts_chunk(index))
                .unwrap_or(self.selected);
        }
        let chunk_start = |index: usize| {
            (0..=index)
                .rev()
                .find(|&index| starts_chunk(index))
                .unwrap_or(0)
        };
        match chunk_start(self.selected.min(self.commits.len().saturating_sub(1))) {
            0 => self.selected,
            start => chunk_start(start - 1),
        }
    }

    /// Blame the selected line's file as it was before the selected commit.
    pub fn blame_parent(&mut self) {
        if self.refuse_in_file_view() {
            return;
        }
        let Some(commit) = self.commits.get(self.selected) else {
            return;
        };
        let Some(line) = commit.blame() else {
            return;
        };
        match crate::blame::load_parent(commit, line) {
            Ok(parent) if parent.commits.is_empty() => {
                self.status = Some("The file was empty before this commit".into());
            }
            Ok(crate::blame::ParentBlame {
                commits,
                selected,
                context,
            }) => {
                // Keep the selection at the same height on screen.
                let screen_row = self.selected.saturating_sub(self.log_offset);
                self.blame_stack.push(BlameFrame {
                    commits: std::mem::replace(&mut self.commits, commits),
                    selected: std::mem::replace(&mut self.selected, selected),
                    log_offset: self.log_offset,
                    context: std::mem::replace(&mut self.context, context.into()),
                });
                self.log_offset = selected.saturating_sub(screen_row);
                self.replace_blame_viewport();
                self.search_match = None;
                self.status = None;
            }
            Err(error) => self.status = Some(error),
        }
    }

    pub fn has_blame_back(&self) -> bool {
        !self.blame_stack.is_empty() || self.has_reference_back()
    }

    /// Return to the previous blame view or the review that opened it.
    pub fn blame_back(&mut self) {
        let Some(frame) = self.blame_stack.pop() else {
            if self.has_reference_back() {
                self.reference_back();
            } else {
                self.status = Some("No earlier blame view to return to".into());
            }
            return;
        };
        // A frame holds a blame, so return to it even from its Show.
        self.mode = Mode::Log;
        self.commits = frame.commits;
        self.selected = frame.selected;
        self.log_offset = frame.log_offset;
        self.replace_blame_viewport();
        self.context = frame.context;
        self.search_match = None;
        self.status = None;
    }

    fn log_selection(&self, delta: isize, amount: usize) -> usize {
        let mut selected = self.selected;
        let mut remaining = amount;
        let indices: Box<dyn Iterator<Item = usize>> = if delta < 0 {
            Box::new((0..self.selected).rev())
        } else {
            Box::new(self.selected + 1..self.commits.len())
        };
        for index in indices {
            if self.log_folds.visible(index) {
                selected = index;
                remaining -= 1;
                if remaining == 0 {
                    break;
                }
            }
        }
        selected
    }

    /// The selected commit's type, unless that type is already filtered.
    /// Branch points, ref-labelled commits, and folded merges can stay visible.
    pub fn selected_hideable_type(&self) -> Option<std::borrow::Cow<'_, str>> {
        self.commits
            .get(self.selected)
            .filter(|_| self.log_folds.visible(self.selected))
            .and_then(crate::log_folds::commit_type)
            .filter(|kind| !self.log_folds.hidden_types.contains(kind.as_ref()))
    }

    fn hide_selected_type(&mut self) {
        if let Some(kind) = self
            .selected_hideable_type()
            .map(std::borrow::Cow::into_owned)
        {
            self.toggle_commit_type(Some(&kind));
        } else if self.log_folds.visible(self.selected)
            && self
                .commits
                .get(self.selected)
                .is_some_and(|commit| crate::log_folds::commit_type(commit).is_none())
        {
            self.status = Some("Selected commit has no Conventional Commit type".into());
        }
    }

    /// Apply a user's filter change. Returning from a fixup then leaves
    /// alone any filter the user has changed since following it.
    fn change_log_filter(
        &mut self,
        change: impl FnOnce(&mut crate::log_folds::LogFolds, &[Commit]) -> Result<(), String>,
    ) {
        let hidden_types = self.log_folds.hidden_types.clone();
        let hide_merges = self.log_folds.hide_merges;
        self.status = change(&mut self.log_folds, &self.commits).err();
        for bookmark in &mut self.log_back {
            if bookmark.shown_type.as_ref().is_some_and(|kind| {
                hidden_types.contains(kind) != self.log_folds.hidden_types.contains(kind)
            }) {
                bookmark.shown_type = None;
            }
            bookmark.shown_merges &= hide_merges == self.log_folds.hide_merges;
        }
    }

    fn toggle_commit_type(&mut self, kind: Option<&str>) {
        self.change_log_filter(|folds, commits| folds.toggle_type(kind, commits));
        if kind.is_none() {
            // Clearing filters shows everything, including what following showed.
            for bookmark in &mut self.log_back {
                bookmark.shown_type = None;
                bookmark.shown_merges = false;
            }
        }
        self.ensure_log_selection();
        self.log_offset = 0;
        self.search_match = None;
    }

    pub fn apply_log_action(&mut self, action: LogAction) {
        if self.history == History::Reflog && action == LogAction::Fold {
            // Other rows have nothing to fold, so keep whatever the status says.
            if self.log_folds.in_reflog_fold(self.selected) {
                self.status = self.log_folds.toggle(self.selected, &self.commits).err();
                self.ensure_log_selection();
                self.search_match = None;
            }
            return;
        }
        // Other histories do not support commit graph actions.
        if self.history != History::Log {
            return;
        }
        match action {
            LogAction::Type(kind) => self.toggle_commit_type(Some(&kind)),
            LogAction::Reset => self.toggle_commit_type(None),
            LogAction::HideSelectedType => self.hide_selected_type(),
            LogAction::Fold => self.toggle_log_merge(),
            LogAction::FoldAll => self.toggle_all_log_merges(),
            LogAction::Merges => self.toggle_merges(),
        }
    }

    fn toggle_merges(&mut self) {
        self.change_log_filter(|folds, commits| folds.toggle_merges(commits));
        self.ensure_log_selection();
        self.log_offset = 0;
        self.search_match = None;
    }

    fn ensure_log_selection(&mut self) {
        self.selected = self.log_folds.shown_or_containing(self.selected);
        if !self.log_folds.visible(self.selected) {
            self.selected = (self.selected..self.commits.len())
                .chain((0..self.selected).rev())
                .find(|&i| self.log_folds.visible(i))
                .unwrap_or(0);
        }
    }

    fn toggle_log_merge(&mut self) {
        // A filter may still hide the selection while omitted history is read.
        if !self.log_folds.visible(self.selected) {
            return;
        }
        let result = self.log_folds.toggle_at(self.selected, &self.commits);
        if matches!(result, Ok(false)) {
            return;
        }
        self.status = result.err();
        // An expanded merge may itself be filtered out.
        self.ensure_log_selection();
        self.search_match = None;
    }

    fn toggle_all_log_merges(&mut self) {
        match self.log_folds.toggle_all(self.selected, &self.commits) {
            Ok(selected) => {
                self.selected = selected;
                self.status = None;
            }
            Err(error) => self.status = Some(error),
        }
        self.ensure_log_selection();
        self.search_match = None;
    }

    /// Prepare the Log for newly loaded commits.
    pub fn refresh_log_folds(&mut self) {
        self.refresh_fixups();
        self.layout_log_folds();
    }

    /// Lay out the Log's folds and filters, reporting only failures.
    fn layout_log_folds(&mut self) {
        if let Err(error) = self.log_folds.refresh(&self.commits) {
            self.status = Some(error);
        }
    }

    pub fn fixup_label(&self, index: usize) -> Option<crate::fixups::Label> {
        let target = self.fixups.get(index).copied().flatten()?;
        Some(target.label(&self.commits[index], &self.commits))
    }

    /// Resolve fixup targets once per history rather than on every redraw.
    fn refresh_fixups(&mut self) {
        self.fixups = if self.history == History::Log {
            crate::fixups::resolve(&self.commits, self.repository.as_ref())
        } else {
            Vec::new()
        };
    }

    /// Start optional marker work after drawing the first frame.
    pub fn start_interchanges(&mut self) {
        if let Some(pending) = &mut self.pending_interchanges {
            pending.start();
        }
    }

    pub fn poll_keyboard_layout_hint(&mut self, now: Instant) -> bool {
        let Some(hint) = &mut self.keyboard_layout_hint else {
            return false;
        };
        let elapsed = now.saturating_duration_since(hint.since);
        if elapsed >= Duration::from_secs(3) {
            self.keyboard_layout_hint = None;
            true
        } else if hint.flashing && elapsed >= Duration::from_millis(150) {
            hint.flashing = false;
            true
        } else {
            false
        }
    }

    /// Only the current view contributes work; saved views keep their own state.
    pub fn poll_activity(&mut self, now: Instant) -> bool {
        use crate::activity::Task;
        let mut tasks = Vec::new();
        if self.pending_command.is_some() {
            tasks.push(Task::Command);
        }
        if self.pending_github_file.is_some() {
            tasks.push(Task::GithubFile);
        }
        if self.editor_diagnosis.is_some() {
            tasks.push(Task::EditorDiagnosis);
        }
        if self.mode == Mode::Grep
            && self
                .grep_view
                .as_ref()
                .is_some_and(crate::grep::View::searching)
        {
            tasks.push(Task::Grep);
        }
        if let Some(pending) = &self.pending_message_link {
            tasks.push(pending.task);
        }
        if self.searching_hunks() {
            tasks.push(Task::HunkSearch);
        }
        if self.pending_branch_diff.is_some() {
            tasks.push(Task::RangeDiff);
        }
        if self.history == History::Branches && self.branch_pull_requests.loading() {
            tasks.push(Task::PullRequests);
        }
        if self.history == History::Branches && self.branch_similarity.loading() {
            tasks.push(Task::PatchMatches);
        }
        let counting = match self.mode {
            Mode::Show => self.code_stats && self.counting_code(),
            Mode::Status => self
                .status_view
                .as_ref()
                .is_some_and(crate::status::StatusView::counting_code),
            _ => false,
        };
        if counting {
            tasks.push(Task::CodeStats);
        }
        if matches!(self.mode, Mode::Log | Mode::Show) {
            if self.pending_reflog.is_some() {
                tasks.push(Task::Reflog);
            }
            if self.log_folds.loading() {
                tasks.push(Task::History);
            }
            if self
                .pending_interchanges
                .as_ref()
                .is_some_and(git::interchanges::Pending::reading)
            {
                tasks.push(Task::BranchConnections);
            }
        }
        if matches!(self.mode, Mode::Show | Mode::Status) && self.images.loading() {
            tasks.push(Task::Images);
        }
        if !self.browser_results.is_empty() {
            tasks.push(Task::Browser);
        }
        self.activity.poll(&tasks, &self.keys.cancels(), now)
    }

    pub(crate) fn apply_reflog(
        &mut self,
        snapshot: Option<WatchSnapshot>,
        update: git::ReflogUpdate,
    ) -> Result<(), String> {
        if let Some(snapshot) = snapshot {
            self.apply_watch_snapshot(Some(snapshot));
        }
        let page = match update {
            git::ReflogUpdate::Recent(page) => page,
            git::ReflogUpdate::Complete(result) => {
                self.pending_reflog = None;
                result.inspect_err(|_| self.watch_snapshot = None)?
            }
        };
        let selected = (!self.commits.is_empty()).then_some(self.selected);
        self.commits = page.commits;
        self.log_folds
            .install_reflog(page.folds, &self.commits, selected);
        self.ensure_log_selection();
        self.log_date_column = None;
        Ok(())
    }

    pub fn opening_reflog(&self) -> bool {
        self.pending_reflog.is_some() && self.commits.is_empty()
    }

    pub fn poll_reflog(&mut self) -> Result<bool, String> {
        use std::sync::mpsc::TryRecvError;
        let Some(pending) = &self.pending_reflog else {
            return Ok(false);
        };
        let (snapshot, update) = match pending.result.try_recv() {
            Ok(message) => message,
            Err(TryRecvError::Empty) => return Ok(false),
            Err(TryRecvError::Disconnected) => (
                None,
                git::ReflogUpdate::Complete(Err("reflog reader stopped".into())),
            ),
        };
        self.apply_reflog(snapshot, update)?;
        Ok(true)
    }

    /// Apply completed marker and omitted-history reads without moving selection.
    pub fn poll_log(&mut self) -> bool {
        let marked = self
            .pending_interchanges
            .as_mut()
            .is_some_and(|pending| pending.poll(&mut self.commits));
        if marked {
            self.interchanges = self
                .pending_interchanges
                .take()
                .and_then(git::interchanges::Pending::into_result);
            self.layout_log_folds();
        }
        let Some(result) = self.log_folds.poll(&self.commits) else {
            return marked;
        };
        self.log_read(result);
        true
    }

    /// Wait for omitted history, as if `poll_log` ran once it was read.
    pub fn settle_log(&mut self) {
        if let Some(pending) = self.pending_interchanges.take() {
            self.interchanges = pending.settle(&mut self.commits);
            self.layout_log_folds();
        }
        if let Some(result) = self.log_folds.settle(&self.commits) {
            self.log_read(result);
        }
    }

    /// Show the folds and filters that waited for omitted history.
    fn log_read(&mut self, result: Result<(), String>) {
        // Leave other messages shown meanwhile, as `message` shows the wait.
        if let Err(error) = result {
            self.status = Some(error);
        }
        // Show keeps its commit, which the Log selects again on return.
        if self.mode == Mode::Log {
            self.ensure_log_selection();
        }
    }

    /// Wait for everything still loading in the background, failing if the
    /// view cannot be shown as requested.
    pub fn settle(&mut self) -> Result<(), String> {
        while let Some(pending) = &self.pending_reflog {
            let (snapshot, update) = pending.result.recv().map_err(|_| "reflog reader stopped")?;
            self.apply_reflog(snapshot, update)?;
        }
        self.settle_log();
        self.log_folds.status()
    }

    pub fn toggle_watch(&mut self) {
        if self.watch_source.is_none() {
            self.status = Some("This view cannot be watched".into());
            return;
        }
        self.watch = !self.watch;
        if self.watch {
            // Reload, and retry a failure, right away.
            self.watch_snapshot = None;
            self.watch_retry = None;
        }
        self.status = None;
    }

    /// Each view retains its own snapshot, including while a followed view
    /// is open. Returning compares against that snapshot on the next poll.
    pub fn poll_watch(&mut self) -> bool {
        self.poll_watch_at(Instant::now())
    }

    pub(crate) fn poll_watch_at(&mut self, now: Instant) -> bool {
        if self.pending_reflog.is_some() {
            return false;
        }
        let Some(source) = self.watch_source.as_ref().filter(|_| self.watch) else {
            return false;
        };
        let waiting = self.watch_retry.filter(|retry| now < retry.at);
        if waiting.is_some_and(|retry| retry.snapshot.is_none()) {
            return false;
        }
        let snapshot = source.snapshot(self.repository.as_ref());
        // Snapshots cost far less than loads, so keep comparing them.
        if let Some(failed) = waiting.and_then(|retry| retry.snapshot) {
            if !snapshot.as_ref().is_ok_and(|current| *current != failed) {
                return false;
            }
        }
        let snapshot = match snapshot {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.watch_failed(error, None, now);
                return true;
            }
        };
        match self.refresh_watched(snapshot) {
            Ok(changed) => {
                self.watch_retry = None;
                changed
            }
            Err(error) => {
                self.watch_failed(error, Some(snapshot), now);
                true
            }
        }
    }

    /// Report a failure and retry later, waiting longer after each
    /// consecutive failure. Whatever the view shows, the first success
    /// reloads it, which also clears the report.
    fn watch_failed(&mut self, error: String, snapshot: Option<u64>, now: Instant) {
        self.status = Some(format!("Watch refresh failed: {error}"));
        self.watch_snapshot = None;
        let delay = self.watch_retry.map_or(WatchRetry::FIRST_DELAY, |retry| {
            (retry.delay * 2).min(WatchRetry::MAX_DELAY)
        });
        self.watch_retry = Some(WatchRetry {
            at: now + delay,
            delay,
            snapshot,
        });
    }

    /// Set what the view watches, with the snapshot taken before loading it
    /// when it starts watched.
    pub fn set_watch_source(&mut self, source: WatchSource, snapshot: Option<WatchSnapshot>) {
        self.watch_source = Some(source);
        self.apply_watch_snapshot(snapshot);
    }

    fn apply_watch_snapshot(&mut self, snapshot: Option<WatchSnapshot>) {
        self.watch_retry = None;
        self.watch_snapshot = match snapshot {
            Some(Err(error)) => {
                self.watch_failed(error, None, Instant::now());
                None
            }
            snapshot => snapshot.and_then(Result::ok),
        };
    }

    /// Reload the view unless the repository is still at this snapshot.
    fn refresh_watched(&mut self, snapshot: u64) -> Result<bool, String> {
        let Some(source) = &self.watch_source else {
            return Ok(false);
        };
        if self.watch_snapshot == Some(snapshot) {
            return Ok(false);
        }
        if let (WatchSource::Files(paths), Some(view)) = (source, &mut self.grep_view) {
            let matched = self.search_match == Some((Mode::Grep, view.cursor));
            let kept = view.reload_tracked(paths)?;
            self.search_match = (matched && kept).then_some((Mode::Grep, view.cursor));
            self.status = None;
            self.watch_snapshot = Some(snapshot);
            return Ok(true);
        }
        let commits = if let WatchSource::Bisect(args) = source {
            let mut fresh = crate::bisect::load_app(args)?;
            if let (Some(graph), Some(old)) = (&mut fresh.bisect_graph, &self.bisect_graph) {
                graph.inherit(old);
                fresh.commits = graph.rows()?;
            }
            self.bisect_graph = fresh.bisect_graph;
            // Bisect omits HEAD in graph refs, while Show includes it. Ref
            // refreshes must also invalidate changes hidden by that omission.
            self.cache.clear();
            self.cache_order.clear();
            fresh.commits.into()
        } else {
            source.load(self.repository.as_ref())?
        };
        self.status = None;
        self.watch_snapshot = Some(snapshot);
        self.replace_commits(commits);
        Ok(true)
    }

    /// The date width changes only when the Log/Reflog history is replaced.
    /// Graph/hash and author widths follow the visible rows on each draw.
    pub fn log_date_column(&mut self) -> Option<crate::log_format::DateColumn> {
        if !matches!(
            self.history,
            History::Log | History::Reflog | History::Bisect
        ) || !self.log_format.is_tabular()
        {
            return None;
        }
        Some(
            *self
                .log_date_column
                .get_or_insert_with(|| crate::log_format::DateColumn::measure(&self.commits)),
        )
    }

    pub fn replace_commits(&mut self, loaded: impl Into<git::LoadedLog>) {
        self.pending_reflog = None;
        let git::LoadedLog {
            mut commits,
            mut interchanges,
        } = loaded.into();
        if let Some(pending) = &mut interchanges {
            pending.resume(self.interchanges.as_ref(), &mut commits);
        }
        self.pending_interchanges = interchanges;
        self.log_date_column = None;
        // Follow progress only while the candidate is selected in the graph;
        // reading an older result or its patch keeps that commit selected.
        let follows_bisect = self.history == History::Bisect
            && self.mode == Mode::Log
            && self.focused_bisect_gap().is_none()
            && self.commits.get(self.selected).is_none_or(|row| {
                matches!(&row.annotation, Some(git::Annotation::Bisect(entry)) if entry.testing)
            });
        let bisect_selection = if follows_bisect {
            crate::bisect::selection(&commits)
        } else {
            None
        };
        let selected_branch = self.commits.get(self.selected).and_then(Commit::branch);
        let moved_branch = selected_branch.and_then(|node| {
            node.branches
                .iter()
                .filter(|branch| branch.current)
                .chain(node.branches.iter().filter(|branch| !branch.current))
                .find_map(|branch| {
                    commits.iter().position(|commit| {
                        commit.branch().is_some_and(|node| {
                            node.branches.iter().any(|new| new.same_ref(branch))
                        })
                    })
                })
        });
        // Full-reflog occurrence numbers distinguish same-second visits even
        // when count limits trim older identical events from the display.
        let reflog_selection = self.commits.get(self.selected).and_then(|selected| {
            let event = selected.reflog()?;
            commits.iter().position(|commit| {
                commit.hash == selected.hash
                    && commit.reflog().is_some_and(|other| {
                        other.reference == event.reference
                            && other.timestamp == event.timestamp
                            && other.occurrence == event.occurrence
                            && other.actor == event.actor
                            && other.action == event.action
                    })
            })
        });
        let selected = self
            .commits
            .get(self.selected)
            // A removed reflog event must not become another visit to its hash.
            .filter(|commit| commit.reflog().is_none())
            .map(|commit| (commit.kind, commit.hash.clone()));
        // Commit contents are immutable, but the decorations in cached Show text
        // follow mutable refs. Invalidate affected views even while Log is open.
        let decorations: HashMap<_, _> = commits
            .iter()
            .map(|commit| (&commit.hash, &commit.decorations))
            .collect();
        for old in &self.commits {
            if decorations.get(&old.hash).copied() != Some(&old.decorations) {
                self.cache.remove(&old.show_cache_key());
            }
        }
        self.cache_order
            .retain(|hash| self.cache.contains_key(hash));
        self.commits = commits;
        let preserved = bisect_selection
            .or(reflog_selection)
            .or(moved_branch)
            .or_else(|| {
                selected.and_then(|key| {
                    self.commits
                        .iter()
                        .position(|commit| commit.kind == key.0 && commit.hash == key.1)
                })
            });
        self.selected =
            preserved.unwrap_or_else(|| self.selected.min(self.commits.len().saturating_sub(1)));
        self.refresh_log_folds();
        if preserved.is_some() {
            // Keep the selected commit visible even if a newly arrived merge
            // would fold it under --fold-merges.
            self.log_folds.reveal(self.selected, &self.commits);
        } else if !self.log_folds.visible(self.selected) {
            // A folded commit took the row of one that disappeared. Keep the
            // folds, and select the nearest visible commit instead.
            self.selected = (self.selected..self.commits.len())
                .chain((0..self.selected).rev())
                .find(|&i| self.log_folds.visible(i))
                .unwrap_or(0);
        }
        self.ensure_log_selection();
        // Searches index the old history and must restart from the selection.
        if self.search_match.is_some_and(|(mode, _)| mode == Mode::Log) {
            self.search_match = None;
        }
        // Keep the viewport so a refresh visibly moves changed history; drawing
        // scrolls only if the selected commit would leave the screen.
        if self.mode == Mode::Show {
            if preserved.is_some() {
                self.refresh_show();
            } else {
                self.show_offset = 0;
                self.show_cursor = 0;
                self.show_scroll = None;
                self.search_match = None;
                self.load_show();
            }
        }
    }

    fn refresh_show(&mut self) {
        let Some(commit) = self.commits.get(self.selected) else {
            return;
        };
        // Unchanged cached revisions retain their reading context without I/O.
        if commit.kind == CommitKind::Revision && self.cache.contains_key(&commit.show_cache_key())
        {
            return;
        }
        let text = match git::show_at(commit, &self.show_paths, self.repository.as_ref()) {
            Ok(text) => text,
            Err(error) => {
                self.status = Some(error);
                return;
            }
        };
        if commit.kind == CommitKind::Revision {
            let key = commit.show_cache_key();
            self.insert_cache(key.clone(), text.clone());
            if text == self.show_text {
                // The links shown already belong to this text.
                self.cache.get_mut(&key).expect("inserted above").links =
                    Some(self.show_links.clone());
            }
        }
        if text == self.show_text {
            return;
        }
        self.replace_show_text(text);
    }

    /// Replaces the Show text with a refreshed one, keeping folds and the
    /// reading position where the files they belong to remain.
    /// Reopen folded files by path, loading fresh contents for lazy
    /// untracked files too.
    fn reopen_show_files(&mut self, paths: impl IntoIterator<Item = Vec<u8>>) {
        for path in paths {
            if let Some(index) = self.show_rows.iter().position(|row| {
                row.folded
                    && row
                        .file
                        .is_some_and(|file| self.show_files[file].key == path)
            }) {
                self.show_cursor = index;
                self.toggle_show_file();
            }
        }
    }

    fn replace_show_text(&mut self, text: String) {
        let old_cursor = self.show_cursor;
        let old_continuation = self.show_cursor_continuation();
        let cursor_row = self.show_rows.get(old_cursor).cloned();
        let cursor_file = cursor_row
            .as_ref()
            .and_then(|row| row.file)
            .map(|index| self.show_files[index].clone());
        let screen_position = self.show_cursor_screen() as isize - self.show_offset as isize;
        let expanded = self.expanded_folds.clone();
        let directories = self.collapsed_directories.clone();
        let collapsed_patches = std::mem::take(&mut self.collapsed_patches);
        let nested_cursor = self.submodule_rows.get(&old_cursor).cloned();
        let old_submodules: HashMap<_, _> = self
            .show_files
            .iter()
            .filter_map(|file| {
                file.submodule
                    .as_ref()
                    .map(|ids| (file.key.clone(), ids.clone()))
            })
            .collect();
        let mut children = std::mem::take(&mut self.submodules);
        self.show_text = text;
        self.reset_show_folds();
        // Child patches describe immutable recorded commits. Retain their folds
        // and row indices when only the surrounding Show text has changed.
        children.retain(|path, _| {
            self.show_files.iter().any(|file| {
                &file.key == path
                    && file.submodule.as_ref() == old_submodules.get(path)
                    && file.submodule.is_some()
            })
        });
        let nested_cursor = nested_cursor.filter(|(path, _)| children.contains_key(path));
        self.submodules = children;
        self.reopen_show_files(expanded);
        self.collapsed_directories = directories;
        self.collapsed_patches = collapsed_patches;
        self.rebuild_show_rows();
        let candidates: Vec<_> = self
            .show_rows
            .iter()
            .enumerate()
            .filter(|(_, row)| match (&cursor_file, row.file) {
                (Some(old), Some(index)) => self.show_files[index].key == old.key,
                (None, None) => true,
                _ => false,
            })
            .collect();
        let relative_source = cursor_row
            .as_ref()
            .map(|row| {
                row.source
                    .saturating_sub(cursor_file.as_ref().map_or(0, |file| file.start))
            })
            .unwrap_or(0);
        let distance = |row: &ShowRow| {
            row.source
                .saturating_sub(row.file.map_or(0, |index| self.show_files[index].start))
                .abs_diff(relative_source)
        };
        let restored_cursor = candidates
            .iter()
            .filter(|(_, row)| {
                cursor_row.as_ref().is_some_and(|old| {
                    old.text == row.text && old.folded == row.folded && old.preview == row.preview
                })
            })
            .min_by_key(|(_, row)| distance(row))
            .or_else(|| candidates.iter().min_by_key(|(_, row)| distance(row)))
            .map(|(index, _)| *index);
        self.show_cursor = nested_cursor
            .and_then(|location| {
                self.submodule_rows
                    .iter()
                    .find_map(|(row, current)| (*current == location).then_some(*row))
            })
            .or(restored_cursor)
            .unwrap_or(old_cursor.min(self.show_rows.len().saturating_sub(1)));
        self.search_match = None;
        self.show_continuation = (self.show_cursor, old_continuation);
        self.show_scroll = Some(ShowScroll::PreserveCursorPosition(screen_position));
    }

    /// The footer's message, if any.
    pub fn message(&self) -> Option<&str> {
        self.notice
            .as_deref()
            .or(self.status.as_deref())
            .or_else(|| {
                (self.mode == Mode::Log && self.log_folds.reading())
                    .then_some(crate::log_folds::READING)
            })
    }

    pub fn top(&mut self) {
        match self.mode {
            Mode::Status => {}
            Mode::Grep | Mode::RangeDiff | Mode::GithubFile => {
                if let Some(view) = self.pager_view() {
                    view.top();
                }
            }
            Mode::Log => {
                self.blame_wrap.cursor = (0, 0);
                self.selected = (0..self.commits.len())
                    .find(|&i| self.log_folds.visible(i))
                    .unwrap_or(0)
            }
            Mode::Show => {
                self.show_cursor = 0;
                self.show_continuation = (0, 0);
                self.show_offset = 0;
                self.show_scroll = None;
            }
        }
    }
    pub fn bottom(&mut self) {
        match self.mode {
            Mode::Status => {}
            Mode::Grep | Mode::RangeDiff | Mode::GithubFile => {
                if let Some(view) = self.pager_view() {
                    view.bottom();
                }
            }
            Mode::Log => {
                self.selected = (0..self.commits.len())
                    .rev()
                    .find(|&i| self.log_folds.visible(i))
                    .unwrap_or(0);
                self.blame_wrap.cursor = (self.selected, usize::MAX);
            }
            Mode::Show => {
                self.ensure_show_layout();
                if let Some(&total) = self.show_row_starts.last() {
                    // Apply navigation now so later keys in the same burst
                    // start at the final wrapped row, without needing a frame.
                    self.set_show_cursor_screen(total.saturating_sub(1));
                    self.show_offset = total.saturating_sub(self.visible_show_rows.max(1));
                    self.show_scroll = None;
                } else {
                    // The first layout must measure wrapping before finding
                    // the final screen row.
                    self.show_cursor = self.show_rows.len().saturating_sub(1);
                    self.show_scroll = Some(ShowScroll::Bottom);
                }
            }
        }
    }

    pub fn load_show(&mut self) {
        if self
            .commits
            .get(self.selected)
            .is_some_and(|commit| commit.kind == CommitKind::WorkingTree)
        {
            self.open_status();
            return;
        }
        let Some(commit) = self.commits.get(self.selected).cloned() else {
            self.show_text = "No commits matched the supplied arguments.".to_owned();
            self.reset_show_folds();
            return;
        };
        if commit.kind == CommitKind::Revision {
            if let Some(cached) = self
                .cache
                .get(&commit.show_cache_key())
                .filter(|cached| cached.context == crate::patch_options::session_context())
            {
                let changed = self.show_text != cached.text;
                self.show_text = cached.text.clone();
                self.show_context = cached.context;
                if changed {
                    self.show_pan.offset = 0;
                    self.reset_show_folds();
                    self.focus_blamed_file();
                } else if self.show_rows_stat != self.show_stat {
                    self.show_stat = self.show_rows_stat;
                    self.toggle_show_stat();
                }
                return;
            }
        }
        self.show_offset = 0;
        self.show_cursor = 0;
        self.show_pan.offset = 0;
        self.show_context = crate::patch_options::session_context();
        match git::show_at(&commit, &self.show_paths, self.repository.as_ref()) {
            Ok(text) => {
                self.show_text = text.clone();
                if commit.kind == CommitKind::Revision {
                    self.insert_cache(commit.show_cache_key(), text);
                }
                self.reset_show_folds();
                self.focus_blamed_file();
                self.status = None;
            }
            Err(error) => {
                self.show_text = error.clone();
                self.reset_show_folds();
                self.status = Some(error);
            }
        }
    }

    /// Start a commit opened from blame at the blamed file.
    fn focus_blamed_file(&mut self) {
        let Some(line) = self.commits.get(self.selected).and_then(Commit::blame) else {
            return;
        };
        let path = &line.source_path;
        if let Some(row) = self.show_rows.iter().position(|row| {
            row.file
                .is_some_and(|file| self.show_files[file].path_bytes == *path)
        }) {
            self.show_cursor = row;
            self.show_scroll = Some(ShowScroll::Cursor);
        }
    }

    fn reset_show_folds(&mut self) {
        self.show_link_menu = None;
        self.visible_show_links.clear();
        let message = self.commits.get(self.selected).filter(|commit| {
            commit.kind == CommitKind::Revision
                && !matches!(commit.annotation, Some(git::Annotation::Stash(_)))
        });
        if let Some(commit) = message {
            let cached = self
                .cache
                .get_mut(&commit.show_cache_key())
                .filter(|cached| cached.text == self.show_text);
            self.show_links = match cached {
                Some(CachedShow {
                    links: Some(links), ..
                }) => links.clone(),
                cached => {
                    let links = crate::commit_links::collect_at(
                        &self.show_text,
                        &mut self.github_repository,
                        self.repository.as_ref(),
                        Some(&commit.hash),
                    );
                    if let Some(cached) = cached {
                        cached.links = Some(links.clone());
                    }
                    links
                }
            };
            self.show_message_styles = crate::message_format::collect(&self.show_text);
        } else {
            self.show_links.clear();
            self.show_message_styles.clear();
        }
        self.show_search_location = None;
        self.show_files = diff::file_sections(&self.show_text);
        self.hunk_scopes.clear();
        self.pin_links.clear();
        self.pending_hunk_search = None;
        self.text_counts = Default::default();
        self.code_counts = Default::default();
        self.raw_untracked_files = self
            .show_files
            .iter()
            .filter(|file| file.lazy_untracked_path.is_some())
            .map(|file| file.key.clone())
            .collect();
        self.submodules.clear();
        self.collapsed_directories.clear();
        self.summary_cursor = crate::path_groups::Cursor::default();
        self.expanded_folds.clear();
        self.collapsed_patches.clear();
        self.stat_bookmark = None;
        self.stat_submodule_bookmark = None;
        self.rebuild_show_rows();
    }

    pub fn request_editor(&mut self) {
        self.cancel_editor_diagnosis();
        if self.history == History::Branches {
            if let Some(url) = self
                .commits
                .get(self.selected)
                .and_then(crate::branches::pull_requests::selected_url)
            {
                self.follow_link(&crate::commit_links::Target::Url(url));
            } else {
                self.status = Some("No PR found for this branch".into());
            }
            return;
        }
        if self.history == History::GithubSearch {
            if let Some(view) = &self.github_file_view {
                let url = view.url();
                self.follow_link(&crate::commit_links::Target::Url(url));
            } else {
                self.request_github_file(crate::github_search::Action::Browse);
            }
            return;
        }
        let target = if self.mode == Mode::Status {
            self.status_view
                .as_ref()
                .ok_or_else(|| "No file selected".to_owned())
                .and_then(|view| view.editor_target())
        } else if self.mode == Mode::Grep {
            self.grep_view
                .as_ref()
                .ok_or_else(|| "No file selected".to_owned())
                .and_then(|view| view.editor_target())
        } else if self.mode == Mode::Log && self.history == History::Blame {
            self.commits
                .get(self.selected)
                .and_then(Commit::blame)
                .ok_or_else(|| "No file selected".to_owned())
                .and_then(|line| line.editor_target())
        } else {
            self.show_editor_target(self.show_cursor)
        };
        match target
            .map_err(crate::editor::Failure::from)
            .and_then(crate::editor::Target::command)
        {
            Ok(command) => {
                self.set_external_error(None);
                self.pending_editor = Some(command);
            }
            Err(crate::editor::Failure { message, diagnosis }) => {
                self.editor_diagnosis = diagnosis.map(|read| EditorDiagnosis {
                    selection: self.editor_selection(),
                    message: message.clone(),
                    read,
                });
                self.set_external_error(Some(message));
            }
        }
    }

    fn editor_selection(&self) -> EditorSelection {
        EditorSelection {
            mode: self.mode,
            history: self.history,
            revision: self
                .commits
                .get(self.selected)
                .map(|commit| commit.hash.clone()),
            row: match self.mode {
                Mode::Show => {
                    let (route, source) = self.show_location(self.show_cursor);
                    EditorRow::Show(route, source)
                }
                Mode::Status => EditorRow::Status(
                    self.status_view
                        .as_ref()
                        .and_then(|view| view.selected_row_key())
                        .cloned(),
                ),
                Mode::Grep => {
                    EditorRow::Cursor(self.grep_view.as_ref().map_or(0, |view| view.cursor))
                }
                _ => EditorRow::Cursor(self.selected),
            },
        }
    }

    pub(crate) fn cancel_editor_diagnosis(&mut self) -> bool {
        self.editor_diagnosis.take().is_some()
    }

    pub(crate) fn cancel_stale_editor_diagnosis(&mut self) -> bool {
        let stale = self.editor_diagnosis.as_ref().is_some_and(|pending| {
            let current_message = if self.mode == Mode::Status {
                self.status_view
                    .as_ref()
                    .and_then(|view| view.error.as_deref())
            } else {
                self.status.as_deref()
            };
            pending.selection != self.editor_selection()
                || current_message != Some(pending.message.as_str())
        });
        stale && self.cancel_editor_diagnosis()
    }

    pub(crate) fn poll_editor_diagnosis(&mut self) -> bool {
        if self.cancel_stale_editor_diagnosis() {
            return true;
        }
        let Some(pending) = &self.editor_diagnosis else {
            return false;
        };
        match pending.read.try_recv() {
            Ok(Some(reason)) => {
                self.set_external_error(Some(format!("{} {reason}", pending.message)));
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => return false,
            _ => {}
        }
        self.cancel_editor_diagnosis()
    }

    pub fn blame_show_line(&mut self) {
        self.enter_source_view(self.show_blame(self.show_cursor, self.blame_date.as_deref()));
    }

    pub fn open_show_file(&mut self) {
        let loaded = (|| {
            let selected = self.show_file(self.show_cursor)?;
            let repository = selected
                .app
                .show_repository()
                .map_or_else(git::Repository::main, |repository| Ok(repository.clone()))?;
            let (parent, line) =
                crate::blame::patch_position(&selected.patch, selected.source_line())
                    .ok_or("Select a code line or hunk")?;
            let (version, path) = crate::blame::patch_file(
                &selected.app.patch_sides(selected.file)?,
                &selected.patch,
                parent,
                &selected.file.path_bytes,
                &repository,
            )?;
            let git::Version::Revision(revision) = version else {
                return Err("Select a line from a committed file".into());
            };
            crate::blame::read_file_at(
                revision,
                path,
                repository,
                Some(line),
                false,
                selected.app.patch_textconv(selected.file),
            )
        })();
        self.enter_source_view(loaded);
    }

    /// Open the selected commit of Status, or fold another row.
    pub(crate) fn open_status_row(&mut self) {
        let commit = (self.status_view.as_ref())
            .and_then(|view| view.selected_commit())
            .map(str::to_owned);
        match commit {
            Some(commit) => self.follow_reference(&commit),
            None => self.toggle_status_row(),
        }
    }

    pub(crate) fn toggle_status_row(&mut self) {
        if let Some(view) = &mut self.status_view {
            view.toggle();
        }
    }

    pub fn blame_status_line(&mut self) {
        let loaded = self
            .status_view
            .as_ref()
            .ok_or_else(|| "No file selected".to_owned())
            .and_then(|view| view.blame(self.blame_date.as_deref()));
        self.enter_source_view(loaded);
    }

    /// Open the history of the file or folder selected in Show or Status, or
    /// shown in Blame, up to the version shown.
    pub fn open_selected_history(&mut self) {
        let loaded = if self.mode == Mode::Status {
            self.status_view
                .as_ref()
                .ok_or_else(|| "Select a file".to_owned())
                .and_then(|view| view.path_history())
        } else if self.mode == Mode::Log && self.history == History::Blame {
            self.commits
                .get(self.selected)
                .and_then(Commit::blame)
                .ok_or_else(|| "No file selected".to_owned())
                .map(|line| line.path_history())
        } else {
            self.ensure_show_rows();
            self.show_path_history(self.show_cursor, &self.summary_cursor)
        };
        let loaded = loaded.and_then(|history| history.load()).map(|mut target| {
            // The selection may be inside a submodule.
            let repository = target.repository.take();
            self.prepare_followed(&mut target);
            target.set_repository(repository);
            target.refresh_log_folds();
            // Filters carried over may hide the newest commit.
            target.top();
            target
        });
        self.enter_followed(loaded, None);
    }

    /// The history of the file at `cursor`, or of the folder that `focus`
    /// picks from its path.
    pub(crate) fn show_path_history(
        &self,
        cursor: usize,
        focus: &crate::path_groups::Cursor,
    ) -> Result<crate::blame::PathHistory, String> {
        const SELECT: &str = "Select a file or folder";
        if let Some((key, row)) = self.submodule_rows.get(&cursor) {
            return self.submodules[key].show_path_history(*row, focus);
        }
        let row = self.show_rows.get(cursor).ok_or(SELECT)?;
        let file = &self.show_files[row.file.ok_or(SELECT)?];
        let sides = if file.stash_layer.is_some() {
            // The commit the stash was made on, rather than those storing it.
            let stash = self.commits.get(self.selected).ok_or(SELECT)?;
            let base = git::Version::Revision(format!("{}^1", stash.hash));
            crate::blame::PatchSides::Pair {
                old: Some(base.clone()),
                new: base,
            }
        } else {
            self.patch_sides(file)?
        };
        let version = sides.side(None)?;
        let repository = self.show_repository();
        let focused = row.path.as_ref().and_then(|path| path.focused(focus));
        let mut versions = Vec::new();
        if let Some(crate::summary_paths::Target::Directory(path)) = focused {
            versions.push((version, path.clone()));
            versions.extend(sides.side(Some(0)).ok().map(|old| (old, path.clone())));
        } else {
            versions.push((version, file.path_bytes.clone()));
            // The new side may lack the file, or its new name.
            let main;
            let repository = match repository {
                Some(repository) => repository,
                None => {
                    main = git::Repository::main()?;
                    &main
                }
            };
            versions.extend(crate::blame::patch_file(
                &sides,
                &self.file_patch(file),
                Some(0),
                &file.path_bytes,
                repository,
            ));
        }
        Ok(crate::blame::PathHistory {
            versions,
            repository: repository.cloned(),
        })
    }

    fn enter_source_view(&mut self, loaded: Result<App, String>) {
        let loaded = loaded.map(|mut target| {
            target.file_filters = self.file_filters.clone();
            target
        });
        self.enter_followed(loaded, None);
    }

    /// Blame the patch line at `cursor` in the `date` style.
    pub(crate) fn show_blame(&self, cursor: usize, date: Option<&str>) -> Result<App, String> {
        let selected = self.show_file(cursor)?;
        let app = selected.app;
        let repository = match app.show_repository() {
            Some(repository) => repository.clone(),
            None => git::Repository::main()?,
        };
        crate::blame::load_patch(
            selected.app.patch_sides(selected.file)?,
            selected.app.patch_textconv(selected.file),
            &selected.patch,
            selected.source_line(),
            &selected.file.path_bytes,
            repository,
            date,
        )
    }

    /// The file section of this view's own patch beneath `cursor`.
    fn cursor_file(&self, cursor: usize) -> Option<CursorFile<'_>> {
        if let Some((key, row)) = self.submodule_rows.get(&cursor) {
            let gitlink = self.show_files.iter().find(|file| &file.key == key)?;
            return Some(CursorFile::Submodule {
                gitlink,
                view: &self.submodules[key],
                row: *row,
            });
        }
        let row = self.show_rows.get(cursor)?;
        if row
            .path
            .as_ref()
            .is_some_and(|path| path.directory.is_some())
        {
            return None;
        }
        let file = &self.show_files[row.file?];
        Some(CursorFile::Own {
            file,
            line: row.source - file.start,
        })
    }

    /// The patch file beneath `cursor`, resolved inside expanded submodules.
    fn show_file(&self, cursor: usize) -> Result<ShowFile<'_>, String> {
        match self.cursor_file(cursor).ok_or("No file selected")? {
            CursorFile::Submodule { view, row, .. } => view.show_file(row),
            CursorFile::Own { file, .. } if file.submodule.is_some() => {
                Err("Expand the submodule and select a file".into())
            }
            CursorFile::Own { file, line } => Ok(ShowFile {
                app: self,
                file,
                patch: self.file_patch(file),
                line,
            }),
        }
    }

    /// The lines of `show_text` that make up one file's patch.
    fn file_patch(&self, file: &crate::diff::FileSection) -> String {
        self.show_text
            .lines()
            .skip(file.start)
            .take(file.end - file.start)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn show_repository(&self) -> Option<&git::Repository> {
        self.repository
            .as_ref()
            .or_else(|| self.submodule_patch.as_ref().map(|patch| &patch.repository))
    }

    pub fn set_external_error(&mut self, error: Option<String>) {
        if self.mode == Mode::Status {
            if let Some(view) = &mut self.status_view {
                view.error = error;
            }
        } else {
            self.status = error;
        }
    }

    pub(crate) fn show_editor_target(
        &self,
        cursor: usize,
    ) -> Result<crate::editor::Target, String> {
        let selected = self.show_file(cursor)?;
        let app = selected.app;
        let file = selected.file;
        let root = match app.show_repository() {
            Some(repository) => repository.work_tree()?.to_owned(),
            None => git::repository_root()?,
        };
        let worktree = app.commits.get(app.selected).is_some_and(|commit| {
            matches!(
                commit.kind,
                CommitKind::Unstaged | CommitKind::Comparison { worktree: true }
            )
        });
        let prefix = crate::ui::show_editor_prefix(self, cursor, &selected.patch, selected.line);
        // A deleted file only exists on the old side of its patch.
        let parent = crate::hunk::file_headers(&selected.patch)
            .any(|line| line.starts_with("deleted file mode "))
            .then_some(0);
        Ok(crate::editor::Target::from_patch(
            root,
            git::raw_path(&file.path_bytes),
            &selected.patch,
            selected.source_line(),
            worktree,
            if selected.app.patch_textconv(selected.file) {
                crate::editor::Textconv::Allowed
            } else {
                crate::editor::Textconv::Disabled
            },
        )
        .with_column_prefix(prefix)
        .with_version(
            selected
                .app
                .patch_sides(selected.file)
                .and_then(|sides| sides.side(parent))
                .ok(),
        ))
    }

    pub fn enable_images(&mut self) {
        self.images = crate::images::Images::from_env();
        self.rebuild_show_rows();
        if let Some(view) = &mut self.status_view {
            view.enable_images(self.images.enabled);
        }
    }

    /// Show or hide images in a view whose image support follows its parent's.
    pub(crate) fn set_images_enabled(&mut self, enabled: bool) {
        if self.images.enabled != enabled {
            self.images.enabled = enabled;
            self.rebuild_show_rows();
        }
    }

    pub fn ensure_show_rows(&mut self) {
        if self.show_rows.is_empty() && !self.show_text.is_empty() {
            self.reset_show_folds();
        }
    }

    /// Visit every changed file, including those in loaded submodules, with
    /// its path from this repository and whether filters hide it. Hiding a
    /// submodule's entry hides its files too.
    fn each_file<'a>(
        &'a self,
        prefix: Option<&[u8]>,
        parent_hidden: bool,
        visit: &mut dyn FnMut(&'a FileSection, Vec<u8>, bool),
    ) {
        for file in &self.show_files {
            let path = prefix.map_or_else(
                || file.path_bytes.clone(),
                |prefix| crate::path_groups::join(prefix, &file.path_bytes),
            );
            let hidden = parent_hidden || self.file_filters.hides(file);
            if let Some(child) = self.submodules.get(&file.key) {
                child.each_file(Some(&path), hidden, visit);
            }
            visit(file, path, hidden);
        }
    }

    pub fn hidden_file_count(&self) -> usize {
        let mut hidden = HashSet::new();
        self.each_file(None, false, &mut |_, path, is_hidden| {
            if is_hidden {
                hidden.insert(path);
            }
        });
        hidden.len()
    }

    pub fn file_filter_counts(
        &self,
    ) -> std::collections::BTreeMap<crate::file_filters::Category, usize> {
        // Keep every directory filter's button, even once it matches nothing.
        let mut paths: std::collections::BTreeMap<_, HashSet<Vec<u8>>> = self
            .file_filters
            .directories()
            .map(|directory| {
                (
                    crate::file_filters::Category::Directory(directory.clone()),
                    HashSet::new(),
                )
            })
            .collect();
        self.each_file(None, false, &mut |file, path, _| {
            let directories = self
                .file_filters
                .directories()
                .filter(|directory| crate::file_filters::in_directory(file, &path, directory))
                .map(|directory| crate::file_filters::Category::Directory(directory.clone()));
            for category in crate::file_filters::Category::of(file)
                .into_iter()
                .chain(directories)
            {
                paths.entry(category).or_default().insert(path.clone());
            }
        });
        paths
            .into_iter()
            .map(|(category, paths)| (category, paths.len()))
            .collect()
    }

    fn selected_file_category(&self, cursor: usize) -> Option<crate::file_filters::Category> {
        if let Some(crate::summary_paths::Target::Directory(path)) = self
            .show_rows
            .get(cursor)
            .and_then(|row| row.path.as_ref())
            .and_then(|path| path.focused(&self.summary_cursor))
        {
            return Some(crate::file_filters::Category::Directory(path.clone()));
        }
        match self.cursor_file(cursor)? {
            CursorFile::Own { file, .. } => Some(crate::file_filters::Category::selected(file)),
            CursorFile::Submodule { gitlink, view, row } => view
                .selected_file_category(row)
                .map(|category| category.under(&gitlink.path_bytes)),
        }
    }

    pub fn hide_selected_file_category(&mut self) {
        self.ensure_show_rows();
        if let Some(category) = self.selected_file_category(self.show_cursor) {
            self.toggle_file_filter(Some(category));
        }
    }

    pub fn toggle_file_filter(&mut self, category: Option<crate::file_filters::Category>) {
        let mut filters = self.file_filters.clone();
        if let Some(category) = category {
            filters.toggle(category);
        } else {
            filters.clear();
        }
        self.set_file_filters(filters);
    }

    /// Apply new file filters, keeping the cursor on what it showed.
    fn set_file_filters(&mut self, filters: crate::file_filters::Filters) {
        self.ensure_show_rows();
        let source = self.show_rows.get(self.show_cursor).map(|row| row.source);
        let location = self.show_location(self.show_cursor);
        self.file_filters = filters;
        self.search_match = None;
        self.status = None;
        self.show_search_location = None;
        self.stat_bookmark = None;
        self.stat_submodule_bookmark = None;
        self.rebuild_show_rows();
        if let Some(source) = source {
            self.show_cursor = (0..self.show_rows.len())
                .find(|&row| self.show_location(row) == location)
                .or_else(|| self.show_rows.iter().position(|row| row.source >= source))
                .unwrap_or_else(|| self.show_rows.len().saturating_sub(1));
        }
        self.summary_cursor = crate::path_groups::Cursor::default();
        self.show_scroll = Some(ShowScroll::Cursor);
    }

    pub(crate) fn on_summary_path(&self) -> bool {
        self.show_stat
            && self
                .show_rows
                .get(self.show_cursor)
                .is_some_and(|row| row.path.is_some())
    }

    pub fn move_summary_path(&mut self, right: bool) {
        let count = self
            .show_rows
            .get(self.show_cursor)
            .and_then(|row| row.path.as_ref())
            .map_or(0, |path| path.components.len());
        self.summary_cursor.step(right, count);
        self.show_scroll = Some(ShowScroll::Cursor);
    }

    /// Move the cursor to a screen row and a component of its path.
    fn focus_summary_path(
        &mut self,
        row: usize,
        target: &crate::summary_paths::Target,
        screen: usize,
    ) {
        self.set_show_cursor_screen(screen);
        if let Some(path) = self.show_rows.get(row).and_then(|row| row.path.as_ref()) {
            if let Some(component) = path
                .components
                .iter()
                .position(|(_, candidate)| candidate == target)
            {
                self.summary_cursor.select(component, path.components.len());
            }
        }
        self.show_scroll = None;
    }

    /// Select the row at a screen position, without acting on it.
    pub(crate) fn select_show_row_at(&mut self, position: ratatui::layout::Position) -> bool {
        let Some(line) = position.y.checked_sub(self.show_row_origin) else {
            return false;
        };
        let line = usize::from(line);
        let screen = self.show_offset.saturating_add(line);
        let total = self.show_row_starts.last();
        if line >= self.visible_show_rows || total.is_some_and(|&total| screen >= total) {
            return false;
        }
        let path = self
            .visible_show_paths
            .iter()
            .find(|(rect, _, _)| rect.contains(position))
            .cloned();
        if let Some((_, row, target)) = path {
            self.focus_summary_path(row, &target, screen);
        } else {
            self.set_show_cursor_screen(screen);
            self.summary_cursor = crate::path_groups::Cursor::default();
        }
        true
    }

    /// The path beneath `cursor`, resolved inside expanded submodules, and
    /// whether it is a submodule's own entry.
    fn show_path(&self, cursor: usize) -> Option<(Vec<u8>, bool)> {
        match self.cursor_file(cursor)? {
            CursorFile::Own { file, .. } => {
                Some((file.path_bytes.clone(), file.submodule.is_some()))
            }
            CursorFile::Submodule { gitlink, view, row } => {
                let (path, submodule) = view.show_path(row)?;
                let path = crate::path_groups::join(&gitlink.path_bytes, &path);
                Some((path, submodule))
            }
        }
    }

    pub(crate) fn copy_hash(&mut self) {
        match self.commits.get(self.selected) {
            Some(commit) if commit.kind == CommitKind::Revision => {
                self.pending_copy = Some(commit.hash.clone());
            }
            _ => self.notice = Some("These changes have no commit hash".into()),
        }
    }

    pub(crate) fn copy_branch(&mut self) {
        let node = self.commits.get(self.selected).and_then(Commit::branch);
        match node.and_then(|node| node.by_preference().next()) {
            Some(branch) => self.pending_copy = Some(branch.name.clone()),
            None => self.copy_hash(),
        }
    }

    /// The node selected in Branches, for its menu.
    pub(crate) fn branch_item(&mut self) -> Option<crate::item_actions::Item> {
        use crate::item_actions::{Item, Kind};
        let github = self.github_commit_url().ok();
        let commit = self.commits.get(self.selected)?;
        let node = commit.branch()?;
        let names: Vec<_> = node
            .by_preference()
            .map(|branch| branch.name.as_str())
            .collect();
        let title = if names.is_empty() {
            commit_title(commit)
        } else {
            names.join(", ")
        };
        let mut item = Item::new(title, Kind::Other);
        item.github = github;
        item.commit = true;
        item.pull_request = crate::branches::pull_requests::selected_url(commit);
        if crate::branches::single_base(commit, &self.commits) {
            item.diverged = node
                .by_preference()
                .filter(|branch| branch.remote_diff_name().is_ok())
                .cloned()
                .collect();
        }
        if let Some((first, others)) = names.split_first() {
            item.branch = Some((*first).to_owned());
            item.texts = copied_names(commit, others.iter().copied(), self.repository.as_ref());
            item.texts.retain(|(name, _)| name != first);
            item.texts.push(("hash".into(), commit.hash.clone()));
        } else {
            item.texts = copied_names(commit, std::iter::empty(), self.repository.as_ref());
        }
        Some(item)
    }

    /// The commit selected in Log, for its menu.
    pub(crate) fn log_item(&mut self) -> Option<crate::item_actions::Item> {
        use crate::item_actions::{Item, Kind};
        if self.history != History::Log || !self.log_folds.visible(self.selected) {
            return None;
        }
        let github = self.github_commit_url().ok();
        let commit = self.commits.get(self.selected)?;
        let mut item = Item::new(commit_title(commit), Kind::Other);
        item.fold = match self.log_folds.marker(self.selected) {
            Some("▶") => Some("Expand merged commits"),
            Some(_) => Some("Fold merged commits"),
            None => (self.log_folds.in_merge(self.selected, &self.commits))
                .then_some("Fold enclosing merge"),
        };
        item.category = self
            .selected_hideable_type()
            .map(|kind| format!("{kind} commits"));
        item.github = github;
        item.forks.clone_from(&commit.forks);
        item.commit = commit.kind == CommitKind::Revision;
        let forks = commit.forks.iter().map(|fork| fork.name.as_str());
        item.texts
            .extend(copied_names(commit, forks, self.repository.as_ref()));
        item.fixup = match self.fixups.get(self.selected).copied().flatten() {
            Some(crate::fixups::Target::Commit(target)) => {
                let link = LogLink {
                    from: self.selected,
                    target,
                };
                Some((link, self.commits.get(target)?.short_hash.clone()))
            }
            _ => None,
        };
        Some(item)
    }

    /// The branches at the selected commit of Log, or leaving there, that
    /// diverged from where they are pushed.
    pub(crate) fn log_diverged(&self) -> Vec<crate::branches::Branch> {
        let Some(commit) = self.commits.get(self.selected).filter(|commit| {
            commit.kind == CommitKind::Revision
                && !(commit.decorations.is_empty() && commit.forks.is_empty())
        }) else {
            return Vec::new();
        };
        let forks: Vec<_> = (commit.forks.iter())
            .map(|fork| fork.refname.as_str())
            .collect();
        crate::branches::remote_diff::diverged(&commit.hash, &forks, self.repository.as_ref())
    }

    /// Select the row at a screen position in Log or Blame, without acting on it.
    pub(crate) fn select_log_row_at(&mut self, row: u16) -> bool {
        let selected = row
            .checked_sub(self.log_row_origin)
            .and_then(|row| self.visible_log_rows.get(usize::from(row)).copied()?);
        if let Some(selected) = selected {
            if self.history == History::Blame && self.blame_wrap.enabled {
                let row = usize::from(row - self.log_row_origin);
                crate::ui::focus_wrapped_blame(self, row, selected);
            } else {
                self.selected = selected;
            }
        }
        selected.is_some()
    }

    /// The file at `cursor` in Show, or the folder that `focus` picks from its
    /// path, for its menu.
    pub(crate) fn show_path_item(
        &self,
        cursor: usize,
        focus: &crate::path_groups::Cursor,
    ) -> Option<crate::item_actions::Item> {
        use crate::{
            item_actions::{Item, Kind},
            summary_paths::Target,
        };
        let row = self.show_rows.get(cursor)?;
        let focused = row.path.as_ref().and_then(|path| path.focused(focus));
        let history = self.show_path_history(cursor, focus).ok();
        let mut item = if let Some(Target::Directory(path)) = focused {
            let mut item = Item::of_path(path.clone(), Kind::Folder);
            item.history = history;
            item.fold = Some("Fold / expand");
            return Some(item);
        } else {
            let (path, submodule) = self.show_path(cursor)?;
            Item::of_path(path, if submodule { Kind::Other } else { Kind::File })
        };
        item.history = history;
        if let (true, Ok(selected)) = (item.file(), self.show_file(cursor)) {
            let sides = selected.app.patch_sides(selected.file).ok();
            let position = |line| crate::blame::patch_position(&selected.patch, line);
            let version =
                position(selected.source_line()).and_then(|(parent, _)| sides?.side(parent).ok());
            item.blamable = version.is_some();
            item.committed = matches!(version, Some(git::Version::Revision(_)));
            item.within_file = !row.summary && selected.line > 0;
            // Deleted lines have no number in the version shown.
            let position = position(selected.line);
            item.line = position.and_then(|(parent, line)| parent.is_none().then_some(line));
            // The displayed row gains a breadcrumb later, unlike the patch.
            let text = selected.patch.lines().nth(selected.line);
            item.patch_line =
                (item.within_file).then(|| (position, text.unwrap_or_default().to_owned()));
        }
        item.fold = row.file.is_some().then_some("Fold / expand");
        Some(item)
    }

    /// The line selected in Blame or File, for its menu.
    pub(crate) fn blame_item(&mut self) -> Option<crate::item_actions::Item> {
        use crate::item_actions::{Item, Kind};
        let github = self.github_commit_url().ok();
        let file_view = self.file_view();
        let commit = self.commits.get(self.selected)?;
        let line = commit.blame()?;
        let mut item = Item::of_path(line.path().to_vec(), Kind::File);
        item.title = format!("{}:{}", item.title, line.number);
        item.line = Some(line.number);
        item.within_file = true;
        item.opens = line.is_symlink();
        item.history = Some(line.path_history());
        item.github = github;
        let committed = commit.kind == CommitKind::Revision;
        // The file view doesn't show which commit each line is from.
        item.commit = committed && !file_view;
        item.parent = line.previous.is_some() || committed && !commit.parents.is_empty();
        Some(item)
    }

    /// The selected row of Show, for its menu.
    pub(crate) fn show_item(&mut self) -> Option<crate::item_actions::Item> {
        use crate::item_actions::{Item, Kind};
        self.ensure_show_rows();
        let github = self.github_commit_url().ok();
        let cursor = self.show_cursor;
        let mut item = match self.show_path_item(cursor, &self.summary_cursor) {
            Some(item) => item,
            None => Item::new(commit_title(self.commits.get(self.selected)?), Kind::Other),
        };
        let row = self.show_rows.get(cursor)?;
        item.category = self
            .selected_file_category(cursor)
            .map(|category| category.label());
        item.link = row
            .message_entry(&self.show_links)
            .is_some_and(|links| !links.is_empty());
        item.github = github;
        let commit = self.commits.get(self.selected)?;
        item.commit = commit.kind == CommitKind::Revision;
        item.texts.extend(copied_names(
            commit,
            std::iter::empty(),
            self.repository.as_ref(),
        ));
        Some(item)
    }

    pub fn click_summary_path(
        &mut self,
        row: usize,
        target: crate::summary_paths::Target,
        screen: usize,
    ) {
        let already_focused = self.show_cursor_screen() == screen
            && self
                .show_rows
                .get(row)
                .and_then(|row| row.path.as_ref())
                .and_then(|path| path.focused(&self.summary_cursor))
                == Some(&target);
        self.focus_summary_path(row, &target, screen);
        if already_focused {
            self.activate_summary_path(row, target);
        }
    }

    fn activate_summary_path(&mut self, row: usize, target: crate::summary_paths::Target) {
        self.show_cursor = row;
        self.summary_cursor = crate::path_groups::Cursor::default();
        if let Some((key, child_row)) = self.submodule_rows.get(&row).cloned() {
            let prefix = &self
                .show_files
                .iter()
                .find(|file| file.key == key)
                .expect("visible gitlink")
                .path_bytes;
            let target = match target {
                crate::summary_paths::Target::Directory(path) => {
                    let prefix = crate::path_groups::join(prefix, b"");
                    crate::summary_paths::Target::Directory(
                        path.strip_prefix(prefix.as_slice())
                            .expect("nested path")
                            .to_vec(),
                    )
                }
                target => target,
            };
            let child = self.submodules.get_mut(&key).expect("visible child");
            child.activate_summary_path(child_row, target);
            let selected = child.show_cursor;
            self.rebuild_show_rows();
            self.show_cursor = self
                .submodule_rows
                .iter()
                .find_map(|(row, current)| (*current == (key.clone(), selected)).then_some(*row))
                .unwrap_or(self.show_cursor);
            self.show_scroll = Some(ShowScroll::Cursor);
            return;
        }
        match target {
            crate::summary_paths::Target::Directory(path) => self.toggle_summary_directory(path),
            crate::summary_paths::Target::File => self.toggle_show_file(),
        }
    }

    fn toggle_summary_directory(&mut self, path: Vec<u8>) {
        let source = self
            .show_rows
            .get(self.show_cursor)
            .map_or(0, |row| row.source);
        let layer = self
            .show_rows
            .get(self.show_cursor)
            .and_then(|row| row.file)
            .and_then(|file| self.show_files[file].stash_layer);
        let key = crate::summary_paths::key(&path, layer);
        if !self.collapsed_directories.remove(&key) {
            self.collapsed_directories.insert(key);
        }
        self.search_match = None;
        self.rebuild_show_rows();
        self.show_cursor = self
            .show_rows
            .iter()
            .position(|row| {
                row.path
                    .as_ref()
                    .is_some_and(|p| p.directory.as_ref() == Some(&path))
                    && row
                        .file
                        .is_some_and(|file| self.show_files[file].stash_layer == layer)
            })
            .or_else(|| self.show_rows.iter().position(|row| row.source >= source))
            .unwrap_or(0);
        self.summary_cursor = crate::path_groups::Cursor::default();
        self.show_scroll = Some(ShowScroll::Cursor);
    }

    pub fn toggle_code_stats(&mut self) {
        self.code_stats = !self.code_stats;
        self.stat_unit = crate::diff_stats::Unit::Lines;
        if let Some(view) = &mut self.status_view {
            view.set_stat_unit(self.stat_unit);
            view.set_code_stats(self.code_stats);
        }
        self.rebuild_show_rows_preserving_cursor();
    }

    pub fn cycle_stat_unit(&mut self) {
        self.code_stats = false;
        if let Some(view) = &mut self.status_view {
            view.set_code_stats(false);
        }
        self.set_stat_unit(self.stat_unit.next());
    }

    /// Reload the patch with more or fewer context lines, keeping folds and
    /// the cursor on the same file line.
    pub fn adjust_show_context(&mut self, delta: i32) {
        let explicit = self
            .commits
            .get(self.selected)
            .and_then(|commit| crate::patch_options::explicit_context(&commit.diff_args));
        let lines = crate::patch_options::adjust_context(
            delta,
            explicit,
            self.repository.as_ref().map(git::Repository::directory),
        );
        if explicit.is_some() {
            let commit = &mut self.commits[self.selected];
            commit.diff_args = crate::patch_options::with_context(&commit.diff_args, lines);
        }
        self.reload_show_context();
        if self.status.is_none() {
            self.status = Some(format!("{lines} context lines"));
        }
    }

    /// Reload a Show whose patches have other than the session's context
    /// lines, keeping folds and the cursor on the same file line.
    fn reload_show_context(&mut self) {
        let anchor = match self.cursor_file(self.show_cursor) {
            Some(CursorFile::Own { file, line }) => {
                let position = crate::hunk::position(&self.file_patch(file), line);
                Some((file.key.clone(), position.map(|position| position.new)))
            }
            _ => None,
        };
        // Keep the cursor where it is on screen rather than scrolling it to
        // the top, unless the view has not been drawn yet.
        let screen_position = (self.show_rows_width > 0).then(|| {
            self.ensure_show_layout();
            self.show_cursor_screen() as isize - self.show_offset as isize
        });
        let old_cursor = self.show_cursor;
        let collapsed_patches = std::mem::take(&mut self.collapsed_patches);
        let collapsed_directories = std::mem::take(&mut self.collapsed_directories);
        let expanded_folds = std::mem::take(&mut self.expanded_folds);
        self.cache.clear();
        self.cache_order.clear();
        self.load_show();
        self.collapsed_patches = collapsed_patches;
        self.collapsed_directories = collapsed_directories;
        // Submodule patches are reloaded only when expanded again, while
        // untracked files load their contents again.
        let (untracked, expanded): (Vec<_>, Vec<_>) = expanded_folds
            .into_iter()
            .filter(|key| {
                self.show_files
                    .iter()
                    .any(|file| file.key == *key && file.submodule.is_none())
            })
            .partition(|key| {
                self.show_files
                    .iter()
                    .any(|file| file.key == *key && file.lazy_untracked_path.is_some())
            });
        self.expanded_folds = expanded.into_iter().collect();
        self.rebuild_show_rows();
        self.reopen_show_files(untracked);
        // Rows outside patches, such as the commit message, keep their index.
        self.show_cursor = anchor
            .and_then(|(key, line)| self.show_context_anchor_row(&key, line))
            .unwrap_or(old_cursor.min(self.show_rows.len().saturating_sub(1)));
        self.show_scroll =
            Some(screen_position.map_or(ShowScroll::Cursor, ShowScroll::PreserveCursorPosition));
    }

    /// The row of `key`'s patch nearest to result line `line`, or its first row.
    fn show_context_anchor_row(&self, key: &[u8], line: Option<u32>) -> Option<usize> {
        let index = self.show_files.iter().position(|file| file.key == key)?;
        let file = &self.show_files[index];
        let positions: Vec<_> = crate::hunk::positions(&self.file_patch(file)).collect();
        let rows = self
            .show_rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.file == Some(index));
        let distance = |source: usize| {
            let position = positions.get(source.checked_sub(file.start)?)?.as_ref()?;
            let line = line?;
            matches!(position.row, crate::hunk::Row::Line { result: true, .. })
                .then(|| position.new.abs_diff(line))
        };
        rows.clone()
            .filter_map(|(row, show_row)| Some((distance(show_row.source)?, row)))
            .min()
            .map(|(_, row)| row)
            .or_else(|| rows.map(|(row, _)| row).next())
    }

    pub(crate) fn set_stat_unit(&mut self, unit: crate::diff_stats::Unit) {
        if self.stat_unit == unit {
            return;
        }
        self.stat_unit = unit;
        if let Some(view) = &mut self.status_view {
            view.set_stat_unit(unit);
        }
        self.rebuild_show_rows_preserving_cursor();
    }

    /// Show code counts as they complete, in submodules too.
    pub fn poll_code_counts(&mut self) -> bool {
        let mut changed = false;
        for child in self.submodules.values_mut() {
            changed |= child.poll_code_counts();
        }
        changed |= self.code_counts.poll();
        changed |= self.text_counts.poll();
        if changed {
            self.rebuild_show_rows_preserving_cursor();
        }
        if let Some(view) = &mut self.status_view {
            changed |= view.poll_code_counts();
        }
        changed
    }

    /// Whether code counts are still running for the displayed patch.
    pub fn counting_code(&self) -> bool {
        self.code_counts.counting()
            || self
                .submodules
                .values()
                .any(|child| child.code_stats && child.counting_code())
    }

    pub fn counting_text(&self) -> bool {
        self.stat_unit != crate::diff_stats::Unit::Lines
            && (self.text_counts.counting()
                || self.submodules.values().any(|child| child.counting_text()))
    }

    /// Wait for code counts, as if `poll_code_counts` ran once they completed.
    #[cfg(test)]
    pub fn settle_code_counts(&mut self) {
        loop {
            let mut settled = false;
            for child in self.submodules.values_mut() {
                if child.counting_code() || child.counting_text() {
                    child.settle_code_counts();
                    settled = true;
                }
            }
            settled |= self.code_counts.settle();
            settled |= self.text_counts.settle();
            if !settled {
                break;
            }
            self.rebuild_show_rows_preserving_cursor();
        }
    }

    /// Keep the focused continuation and its screen position when rebuilding
    /// the same view, including summaries whose wrapping changed.
    fn rebuild_show_rows_preserving_cursor(&mut self) {
        // A preceding rebuild may have invalidated wrapping before a frame
        // could measure it, as when session settings change on view return.
        self.ensure_show_layout();
        let continuation = self.show_cursor_continuation();
        let position = self.show_cursor_screen() as isize - self.show_offset as isize;
        let measured = !self.show_row_starts.is_empty();
        self.rebuild_show_rows();
        self.show_continuation = (self.show_cursor, continuation);
        if measured && self.show_scroll.is_none() {
            self.show_scroll = Some(ShowScroll::PreserveCursorPosition(position));
        }
    }

    fn file_counts(&self, file: &FileSection) -> Option<crate::diff_stats::Tally> {
        if self.stat_unit != crate::diff_stats::Unit::Lines {
            return self.text_counts.get(&file.key)?.get(self.stat_unit);
        }
        if self.code_stats {
            if let Some(counts) = self.code_counts.get(&file.key) {
                return Some(counts.into());
            }
        }
        Some(
            crate::code_stats::Counts {
                additions: file.additions,
                deletions: file.deletions,
            }
            .into(),
        )
    }

    fn sum_file_counts<'a>(
        &self,
        files: impl IntoIterator<Item = &'a FileSection>,
    ) -> (crate::diff_stats::Tally, bool) {
        files.into_iter().fold(
            (crate::diff_stats::Tally::default(), false),
            |(mut total, partial), file| match self.file_counts(file) {
                Some(counts) => {
                    total.add(counts);
                    (total, partial)
                }
                None => (total, true),
            },
        )
    }

    /// Whether `file` shows as a regular patch that folds only on request,
    /// rather than behind a summary row.
    fn ordinary_patch(&self, file: &FileSection) -> bool {
        !self.show_stat && !self.raw_untracked_files.contains(&file.key) && file.submodule.is_none()
    }

    /// Whether patch view folds `file` into the same summary row as stat mode.
    fn folded_patch(&self, file: &FileSection) -> bool {
        if self.show_stat || file.submodule.is_some() {
            false
        } else if self.raw_untracked_files.contains(&file.key) {
            // Untracked files start folded and keep their own fold state.
            !self.expanded_folds.contains(&file.key)
        } else {
            self.collapsed_patches.contains(&file.key)
        }
    }

    /// Whether `file` shows a summary row whose statistics need counting.
    fn summarized(&self, file: &FileSection) -> bool {
        !self.file_filters.hides(file) && (self.show_stat || self.folded_patch(file))
    }

    fn rebuild_show_rows(&mut self) {
        self.visible_show_paths.clear();
        self.show_rows_stat = self.show_stat;
        if self.code_stats && !self.code_counts.counting() {
            let repository = self
                .show_repository()
                .cloned()
                .or_else(|| git::Repository::main().ok());
            // Hidden files do not contribute to any total, so count them
            // only once a filter change reveals them.
            let pending: Vec<_> = self
                .show_files
                .iter()
                .filter(|file| self.code_counts.missing(&file.key) && self.summarized(file))
                .collect();
            if let (Some(repository), false) = (repository, pending.is_empty()) {
                let lines: Vec<_> = self.show_text.lines().collect();
                let patches: Vec<_> = pending
                    .iter()
                    .map(|file| lines[file.start..file.end].join("\n"))
                    .collect();
                let requests: Vec<_> = patches
                    .iter()
                    .map(String::as_str)
                    .zip(pending.iter().copied())
                    .collect();
                self.code_counts.request(&requests, repository);
            }
        }
        for (key, child) in &mut self.submodules {
            let Some(file) = self.show_files.iter().find(|file| file.key == *key) else {
                continue;
            };
            let filters = self.file_filters.within(&file.path_bytes);
            if child.file_filters != filters
                || child.code_stats != self.code_stats
                || child.stat_unit != self.stat_unit
            {
                child.file_filters = filters;
                child.code_stats = self.code_stats;
                child.stat_unit = self.stat_unit;
                child.rebuild_show_rows();
            }
        }
        let lines: Vec<_> = self.show_text.lines().collect();
        if self.stat_unit != crate::diff_stats::Unit::Lines && !self.text_counts.counting() {
            let (keys, patches): (Vec<_>, Vec<_>) = self
                .show_files
                .iter()
                .filter(|file| self.text_counts.missing(&file.key) && self.summarized(file))
                .map(|file| {
                    let patch = (file.submodule.is_none()
                        && file.lazy_untracked_path.is_none()
                        && (file.additions > 0 || file.deletions > 0))
                        .then(|| lines[file.start..file.end].join("\n"));
                    (file.key.clone(), patch)
                })
                .unzip();
            self.text_counts.spawn(keys, move |cancel| {
                patches
                    .iter()
                    .map(|patch| {
                        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                            return None;
                        }
                        match patch {
                            Some(patch) => crate::diff_stats::count(patch),
                            None => Some(crate::diff_stats::TextCounts::default()),
                        }
                    })
                    .collect()
            });
        }
        let mut rows = Vec::new();
        let mut source = 0;
        let groups = if self.show_stat {
            crate::summary_paths::Groups::new(&self.show_files, &self.file_filters)
        } else {
            crate::summary_paths::Groups::default()
        };
        let mut shown_groups = HashSet::new();
        for (file_index, file) in self.show_files.iter().enumerate() {
            for (index, line) in lines[source..file.start].iter().enumerate() {
                rows.push(ShowRow {
                    text: diff::display_metadata(line),
                    source: source + index,
                    file: None,
                    folded: false,
                    summary: false,
                    preview: None,
                    path: None,
                });
            }
            if self.file_filters.hides(file) {
                source = file.end;
                continue;
            }
            let new_file = if file.added && !self.raw_untracked_files.contains(&file.key) {
                " \x1b[32mnew\x1b[m"
            } else {
                ""
            };
            let scopes = self.hunk_scopes.get(&file_index);
            let patch_text = |index, line: &str| {
                if let Some(header) = scopes.and_then(|scopes| scopes.get(&index)) {
                    header.clone()
                } else if index == 0 && !new_file.is_empty() {
                    format!("{line}{new_file}")
                } else {
                    diff::display_metadata(line)
                }
            };
            if self.show_stat {
                if let Some((key, group)) = groups.collapsed(file, &self.collapsed_directories) {
                    if shown_groups.insert(key) {
                        let files = group
                            .members
                            .iter()
                            .map(|&index| &self.show_files[index])
                            .collect::<Vec<_>>();
                        let count = files
                            .iter()
                            .map(|file| &file.path_bytes)
                            .collect::<HashSet<_>>()
                            .len();
                        let (total, partial) = self.sum_file_counts(files);
                        rows.push(ShowRow {
                            text: format!(
                                "▶ {} ({count} file{}) | {total}{}",
                                diff::display_path(&group.path),
                                if count == 1 { "" } else { "s" },
                                if partial { " (partial)" } else { "" }
                            ),
                            source: file.start,
                            file: Some(file_index),
                            folded: true,
                            summary: true,
                            preview: None,
                            path: Some(groups.layout(file, Some(&group.path))),
                        });
                    }
                    source = file.end;
                    continue;
                }
            }
            let folded_patch = self.folded_patch(file);
            if self.show_stat || file.submodule.is_some() || folded_patch {
                let expanded = !folded_patch && self.expanded_folds.contains(&file.key);
                let detail = if let Some((old, new)) = &file.submodule {
                    let dirty = lines[file.start..file.end].iter().any(|line| {
                        crate::ansi::plain(line)
                            .starts_with(&format!("+Subproject commit {new}-dirty"))
                    });
                    format!(
                        "submodule {} → {}{}",
                        &old[..8],
                        &new[..8],
                        if dirty { " (dirty)" } else { "" }
                    )
                } else if file.lazy_untracked_path.is_some() {
                    "contents not loaded".to_owned()
                } else if lines[file.start..file.end].iter().any(|line| {
                    let plain = crate::ansi::plain(line);
                    plain.starts_with("Binary files ") && plain.ends_with(" differ")
                }) {
                    "binary".to_owned()
                } else {
                    self.file_counts(file).map_or_else(
                        || {
                            if self.text_counts.missing(&file.key) {
                                "counting…".to_owned()
                            } else {
                                "statistics unavailable".to_owned()
                            }
                        },
                        |counts| counts.to_string(),
                    )
                };
                rows.push(ShowRow {
                    text: format!(
                        "{} {}{new_file} | {}",
                        if expanded { "▼" } else { "▶" },
                        file.summary_path(),
                        detail
                    ),
                    source: file.start,
                    file: Some(file_index),
                    folded: !expanded,
                    summary: true,
                    preview: None,
                    path: self.show_stat.then(|| groups.layout(file, None)),
                });
                if expanded && file.submodule.is_none() {
                    for (index, line) in lines[file.start..file.end].iter().enumerate() {
                        rows.push(ShowRow {
                            text: patch_text(index, line),
                            source: file.start + index,
                            file: Some(file_index),
                            folded: false,
                            summary: false,
                            preview: None,
                            path: None,
                        });
                    }
                }
            } else {
                let patch_lines = &lines[file.start..file.end];
                for (index, line) in patch_lines.iter().enumerate() {
                    let text = patch_text(index, line);
                    rows.push(ShowRow {
                        // Mark the header as the fold point, opposite folded rows' ▶.
                        text: if index == 0 {
                            format!("\x1b[1;33m▼\x1b[m {text}")
                        } else {
                            text
                        },
                        source: file.start + index,
                        file: Some(file_index),
                        folded: false,
                        summary: false,
                        preview: None,
                        path: None,
                    });
                }
            }
            source = file.end;
        }
        for (index, line) in lines[source..].iter().enumerate() {
            rows.push(ShowRow {
                text: diff::display_metadata(line),
                source: source + index,
                file: None,
                folded: false,
                summary: false,
                preview: None,
                path: None,
            });
        }
        if self.show_stat && !self.show_files.is_empty() {
            // A stash can contain the same path in multiple independent layers.
            let visible: Vec<_> = self
                .show_files
                .iter()
                .filter(|file| !self.file_filters.hides(file))
                .collect();
            let count = visible
                .iter()
                .map(|file| file.path_bytes.as_slice())
                .collect::<HashSet<_>>()
                .len();
            let (total, partial) = self.sum_file_counts(visible.iter().copied());
            let mut text = format!(" {count} file{} changed", if count == 1 { "" } else { "s" });
            if total.net_only {
                text.push_str(&format!(", {total}"));
            } else {
                let crate::code_stats::Counts {
                    additions,
                    deletions,
                } = total.counts;
                for (count, change, sign) in
                    [(additions, "insertion", '+'), (deletions, "deletion", '-')]
                {
                    if count != 0 || (additions == 0 && deletions == 0) {
                        text.push_str(&format!(
                            ", {count} {change}{}({sign})",
                            if count == 1 { "" } else { "s" }
                        ));
                    }
                }
            }
            if visible
                .iter()
                .any(|file| file.lazy_untracked_path.is_some())
            {
                text.push_str(" (unloaded contents excluded)");
            }
            if visible.len() != self.show_files.len() {
                text.push_str(" (filtered)");
            }
            if self.code_stats {
                text.push_str(" (code stats)");
            } else if self.stat_unit != crate::diff_stats::Unit::Lines {
                text.push_str(&format!(" ({})", self.stat_unit.label()));
            }
            if partial {
                text.push_str(if self.counting_text() {
                    " (counting…)"
                } else {
                    " (partial)"
                });
            }
            rows.push(ShowRow {
                text,
                source: lines.len(),
                file: None,
                folded: false,
                summary: false,
                preview: None,
                path: None,
            });
        }
        if self.images.enabled {
            let mut expanded = Vec::new();
            for row in rows {
                let previews = row
                    .file
                    .filter(|_| crate::images::is_binary(&crate::ansi::plain(&row.text)))
                    .map(|index| {
                        let file = &self.show_files[index];
                        crate::images::sources(
                            &lines[file.start..file.end].join("\n"),
                            git::raw_path(&file.path_bytes),
                            self.show_repository()
                                .map_or(&self.images.root, git::Repository::directory),
                            self.commits.get(self.selected).is_some_and(|c| {
                                matches!(
                                    c.kind,
                                    CommitKind::Unstaged
                                        | CommitKind::Comparison { worktree: true }
                                )
                            }),
                        )
                    })
                    .unwrap_or_default();
                expanded.push(row.clone());
                for (label, source) in previews {
                    let mut label_row = row.clone();
                    label_row.text = format!("{label} image");
                    expanded.push(label_row);
                    for y in 0..crate::images::HEIGHT {
                        let mut image_row = row.clone();
                        image_row.text.clear();
                        image_row.preview = Some(crate::images::Row {
                            source: source.clone(),
                            row: y,
                        });
                        expanded.push(image_row);
                    }
                }
            }
            rows = expanded;
        }
        // Insert child rows after image expansion so row routing uses final indices.
        self.submodule_rows.clear();
        let mut nested_rows = Vec::new();
        for row in rows {
            let child = row
                .file
                .filter(|_| row.summary && !row.folded)
                .and_then(|index| self.submodules.get(&self.show_files[index].key));
            nested_rows.push(row.clone());
            if let Some(child) = child {
                let path = self.show_files[row.file.unwrap()].key.clone();
                for (index, child_row) in child.show_rows.iter().enumerate() {
                    let mut nested = child_row.clone();
                    nested.text = format!("  {}", nested.text);
                    if let Some(path) = &mut nested.path {
                        path.offset += 2;
                        let prefix = &self.show_files[row.file.unwrap()].path_bytes;
                        for (_, target) in &mut path.components {
                            *target = target.under(prefix);
                        }
                        path.directory = path
                            .directory
                            .as_ref()
                            .map(|directory| crate::path_groups::join(prefix, directory));
                    }
                    nested.source = row.source;
                    nested.file = row.file;
                    self.submodule_rows
                        .insert(nested_rows.len(), (path.clone(), index));
                    nested_rows.push(nested);
                }
            }
        }
        // The commit message stays visible, so check for file rows rather than any rows.
        if !self.show_files.is_empty() && nested_rows.iter().all(|row| row.file.is_none()) {
            nested_rows.push(ShowRow {
                text: format!(
                    "All files hidden.{}",
                    self.keys.advice(Action::ClearFilters, "clear file filters")
                ),
                source: lines.len(),
                file: None,
                folded: false,
                summary: false,
                preview: None,
                path: None,
            });
        }
        self.show_rows = nested_rows;
        self.show_cursor = self.show_cursor.min(self.show_rows.len().saturating_sub(1));
        self.show_row_starts.clear();
        self.show_continuation = (self.show_cursor, 0);
    }

    /// Show enclosing scopes in the hunk headers of files with rows in
    /// `rows`, returning whether any row's text changed. Each file needs its
    /// snapshots read and parsed, so resolving a large commit's every file up
    /// front would stall the pager.
    pub(crate) fn resolve_hunk_scopes(&mut self, rows: std::ops::Range<usize>) -> bool {
        let rows = rows.start.min(self.show_rows.len())..rows.end.min(self.show_rows.len());
        let mut pending = Vec::new();
        let mut children: HashMap<Vec<u8>, std::ops::Range<usize>> = HashMap::new();
        for index in rows {
            if let Some((path, child_row)) = self.submodule_rows.get(&index) {
                let range = children
                    .entry(path.clone())
                    .or_insert(*child_row..*child_row + 1);
                range.start = range.start.min(*child_row);
                range.end = range.end.max(*child_row + 1);
                continue;
            }
            let row = &self.show_rows[index];
            if let Some(file) = row
                .patch_file()
                .filter(|file| !self.hunk_scopes.contains_key(file))
            {
                if !pending.contains(&file) {
                    pending.push(file);
                }
            }
        }
        let mut changed = false;
        for (path, range) in children {
            let Some(child) = self.submodules.get_mut(&path) else {
                continue;
            };
            if !child.resolve_hunk_scopes(range) {
                continue;
            }
            self.update_child_patch_rows(&path);
            changed = true;
        }
        if !pending.is_empty() {
            self.cache_file_scopes(&pending);
            changed |= self.update_file_scope_rows();
        }
        changed
    }

    /// Start linking the dependency pins changed in the manifests with rows
    /// in `rows`. The links read file versions from Git, so they arrive in
    /// [`Self::poll_pins`].
    pub(crate) fn resolve_pins(&mut self, rows: std::ops::Range<usize>) {
        let rows = rows.start.min(self.show_rows.len())..rows.end.min(self.show_rows.len());
        for index in rows {
            let Some(file) = self.show_rows[index]
                .patch_file()
                .filter(|_| !self.submodule_rows.contains_key(&index))
                .filter(|file| !self.pin_links.started(*file))
            else {
                continue;
            };
            match self.file_pin_links(file) {
                Some(read) => {
                    let read = git::BackgroundRead::start(move |_| read().unwrap_or_default());
                    self.pin_links.reads.insert(file, read);
                }
                None => {
                    self.pin_links.links.insert(file, HashMap::new());
                }
            }
        }
    }

    /// Apply pin links read since the last poll.
    pub fn poll_pins(&mut self) -> bool {
        let mut received = Vec::new();
        self.pin_links
            .reads
            .retain(|file, read| match read.try_recv() {
                Ok(links) => {
                    received.push((*file, links));
                    false
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => true,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    received.push((*file, HashMap::new()));
                    false
                }
            });
        let changed = !received.is_empty();
        self.pin_links.links.extend(received);
        changed
    }

    /// Whether pin links are still being read for displayed files.
    pub fn resolving_pins(&self) -> bool {
        !self.pin_links.reads.is_empty()
    }

    /// The read linking a file's changed pins, which runs Git, or `None`
    /// when the file has none to link.
    fn file_pin_links(
        &self,
        file_index: usize,
    ) -> Option<
        impl FnOnce() -> Option<HashMap<usize, Vec<crate::commit_links::Link>>> + Send + 'static,
    > {
        let file = &self.show_files[file_index];
        let path = String::from_utf8_lossy(&file.path_bytes).into_owned();
        if !crate::pins::supports(&path) || file.submodule.is_some() {
            return None;
        }
        let patch = self
            .show_text
            .lines()
            .skip(file.start)
            .take(file.end - file.start)
            .collect::<Vec<_>>()
            .join("\n");
        let repository = self.scope_repository()?;
        let sides = self.patch_sides(file).ok()?;
        let (start, path_bytes) = (file.start, file.path_bytes.clone());
        Some(move || {
            let positions: Vec<_> = crate::hunk::positions(&patch).collect();
            // Combined diffs have no single old side to compare against.
            if positions
                .iter()
                .flatten()
                .any(|position| position.old.len() != 1)
            {
                return None;
            }
            let read = |parent| {
                let (version, path) =
                    crate::blame::patch_file(&sides, &patch, parent, &path_bytes, &repository)
                        .ok()?;
                let contents =
                    crate::blame::snapshot_contents(&version, &path, &repository, false).ok()?;
                String::from_utf8(contents).ok()
            };
            let (old, new) = (read(Some(0))?, read(None)?);
            let mut links: HashMap<usize, Vec<crate::commit_links::Link>> = HashMap::new();
            for change in crate::pins::changes(&path, &old, &new) {
                let Some(repository) = crate::pins::github(&change.old.repository).filter(|old| {
                    crate::pins::github(&change.new.repository).as_ref() == Some(old)
                }) else {
                    continue;
                };
                let target =
                    github_comparison(&repository, &change.old.revision, &change.new.revision);
                for (pin, result) in [(&change.old, false), (&change.new, true)] {
                    let line = pin.line as u32 + 1;
                    let row = positions.iter().position(|position| {
                        position
                            .as_ref()
                            .is_some_and(|position| match &position.row {
                                crate::hunk::Row::Line {
                                    result: present,
                                    parents,
                                } => {
                                    *present == result
                                        && parents == &[!result]
                                        && if result {
                                            position.new == line
                                        } else {
                                            position.old == [line]
                                        }
                                }
                                _ => false,
                            })
                    });
                    if let Some(row) = row {
                        // Patch rows start with their +/- marker.
                        links
                            .entry(start + row)
                            .or_default()
                            .push(crate::commit_links::Link {
                                range: pin.columns.start + 1..pin.columns.end + 1,
                                target: target.clone(),
                            });
                    }
                }
            }
            Some(links)
        })
    }

    /// The GitHub comparison of a submodule's recorded commits, from the
    /// repository URL that `.gitmodules` records for it on either side.
    fn submodule_comparison(
        &self,
        file: &FileSection,
        old: &str,
        new: &str,
    ) -> Option<crate::commit_links::Target> {
        let repository = self.scope_repository()?;
        let sides = self.patch_sides(file).ok()?;
        let superproject = git::github_repository_at(Some(&repository));
        let github = |parent| {
            let version = sides.side(parent).ok()?;
            let gitmodules =
                crate::blame::snapshot_contents(&version, b".gitmodules", &repository, false)
                    .ok()?;
            let url = git::submodule_url(&gitmodules, &file.path_bytes, superproject.as_deref())?;
            crate::pins::github(&url)
        };
        let repository = github(None)?;
        github(Some(0))?
            .eq_ignore_ascii_case(&repository)
            .then(|| github_comparison(&repository, old, new))
    }

    /// The pin links underlining the Show row at `index`.
    pub(crate) fn pin_links(&self, index: usize) -> Option<&Vec<crate::commit_links::Link>> {
        let row = self.show_rows.get(index)?;
        let file = row
            .patch_file()
            .filter(|_| !self.submodule_rows.contains_key(&index))?;
        self.pin_links.links.get(&file)?.get(&row.source)
    }

    fn update_child_patch_rows(&mut self, path: &[u8]) {
        let child = &self.submodules[path];
        for (row, (row_path, child_row)) in &self.submodule_rows {
            if row_path == path {
                self.show_rows[*row].text = format!("  {}", child.show_rows[*child_row].text);
            }
        }
    }

    fn cache_file_scopes(&mut self, pending: &[usize]) {
        if pending.is_empty() {
            return;
        }
        let lines: Vec<_> = self.show_text.lines().collect();
        let repository = self.scope_repository();
        let resolved: Vec<_> = pending
            .iter()
            .map(|&file| {
                (
                    file,
                    self.file_scopes(&lines, repository.as_ref(), file, None).0,
                )
            })
            .collect();
        self.hunk_scopes.extend(resolved);
    }

    fn scope_repository(&self) -> Option<git::Repository> {
        self.show_repository()
            .cloned()
            .or_else(|| git::Repository::main().ok())
    }

    /// Breadcrumb headers of a file's hunks, from the lines of `show_text`.
    /// See [`crate::hunk_scopes::headers`] for the query.
    fn file_scopes(
        &self,
        lines: &[&str],
        repository: Option<&git::Repository>,
        file_index: usize,
        query: Option<&str>,
    ) -> (HashMap<usize, String>, bool) {
        let file = &self.show_files[file_index];
        repository.zip(self.patch_sides(file).ok()).map_or(
            (HashMap::new(), true),
            |(repository, sides)| {
                crate::hunk_scopes::headers(
                    &lines[file.start..file.end],
                    &file.path_bytes,
                    &sides,
                    repository,
                    self.patch_textconv(file),
                    query,
                )
            },
        )
    }

    fn nested(&self, route: &[Vec<u8>]) -> &Self {
        route.iter().fold(self, |app, path| &app.submodules[path])
    }

    fn nested_mut(&mut self, route: &[Vec<u8>]) -> &mut Self {
        route
            .iter()
            .fold(self, |app, path| app.submodules.get_mut(path).unwrap())
    }

    fn update_file_scope_rows(&mut self) -> bool {
        let mut changed = false;
        for (index, row) in self.show_rows.iter_mut().enumerate() {
            if self.submodule_rows.contains_key(&index) {
                continue;
            }
            let Some((file, scopes)) = row
                .patch_file()
                .and_then(|file| Some((file, self.hunk_scopes.get(&file)?)))
            else {
                continue;
            };
            let start = self.show_files[file].start;
            if let Some(header) = row
                .source
                .checked_sub(start)
                .and_then(|line| scopes.get(&line))
                .filter(|&header| header != &row.text)
            {
                row.text = header.clone();
                changed = true;
            }
        }
        changed
    }

    fn update_search_scope_rows(&mut self) -> bool {
        let mut changed = self.update_file_scope_rows();
        let children: Vec<_> = self
            .submodules
            .iter_mut()
            .filter_map(|(path, child)| {
                if child.update_search_scope_rows() {
                    Some(path.clone())
                } else {
                    None
                }
            })
            .collect();
        for path in children {
            self.update_child_patch_rows(&path);
            changed = true;
        }
        if changed {
            if self.show_scroll.is_none() && !self.show_row_starts.is_empty() {
                let position = self.show_cursor_screen() as isize - self.show_offset as isize;
                self.show_scroll = Some(ShowScroll::PreserveCursorPosition(position));
            }
            self.show_row_starts.clear();
        }
        changed
    }

    pub fn toggle_show_stat(&mut self) {
        self.ensure_show_rows();
        let nested_cursor = self.submodule_rows.get(&self.show_cursor).cloned();
        let current = self.show_rows.get(self.show_cursor).cloned();
        let file = current
            .as_ref()
            .and_then(|row| row.file)
            .map(|index| self.show_files[index].clone());
        if !self.show_stat {
            // Child rows keep their own indices while the parent is collapsed.
            // The flattened row's source points only to the gitlink header.
            self.stat_submodule_bookmark = nested_cursor.clone();
            self.stat_bookmark = file.as_ref().zip(current.as_ref()).map(|(file, row)| {
                (
                    file.key.clone(),
                    row.source.saturating_sub(file.start),
                    row.preview.clone(),
                )
            });
            self.expanded_folds.clear();
        }
        self.show_stat = !self.show_stat;
        if !self.show_stat {
            if let Some(file) = &file {
                if file.lazy_untracked_path.is_none()
                    && (file.submodule.is_none() || self.submodules.contains_key(&file.key))
                {
                    self.expanded_folds.insert(file.key.clone());
                }
            }
        }
        self.rebuild_show_rows();
        if let Some(file) = file {
            let source = if self.show_stat {
                file.start
            } else if let Some(row) = current.as_ref().filter(|row| !row.summary) {
                row.source
            } else {
                file.start
                    + self
                        .stat_bookmark
                        .as_ref()
                        .filter(|(path, _, _)| *path == file.key)
                        .map_or(0, |(_, line, _)| *line)
            };
            let preview = current
                .as_ref()
                .filter(|row| !row.summary)
                .and_then(|row| row.preview.as_ref())
                .or_else(|| {
                    self.stat_bookmark
                        .as_ref()
                        .filter(|(path, _, _)| *path == file.key)
                        .and_then(|(_, _, preview)| preview.as_ref())
                });
            self.show_cursor = self
                .show_rows
                .iter()
                .position(|row| {
                    row.file
                        .is_some_and(|index| self.show_files[index].key == file.key)
                        && (self.show_stat
                            || (row.source == source && row.preview.as_ref() == preview)
                            || row.folded)
                })
                .unwrap_or(self.show_cursor.min(self.show_rows.len().saturating_sub(1)));
            if !self.show_stat {
                let nested = nested_cursor.as_ref().or_else(|| {
                    self.stat_submodule_bookmark
                        .as_ref()
                        .filter(|(path, _)| *path == file.key)
                });
                if let Some(index) = nested.and_then(|location| {
                    self.submodule_rows
                        .iter()
                        .find_map(|(row, current)| (current == location).then_some(*row))
                }) {
                    self.show_cursor = index;
                }
            }
        }
        self.search_match = None;
        self.show_scroll = Some(ShowScroll::Cursor);
    }

    fn searchable_show_lines(&self) -> Vec<SearchableShowLine<'_>> {
        let mut result = Vec::new();
        let children: HashMap<_, _> = self
            .show_files
            .iter()
            .filter_map(|file| {
                self.submodules
                    .get(&file.key)
                    .map(|child| (file.end, (&file.key, child)))
            })
            .collect();
        let mut files = self.show_files.iter().enumerate().peekable();
        for (source, line) in self.show_text.lines().enumerate() {
            while files.peek().is_some_and(|(_, file)| file.end <= source) {
                files.next();
            }
            let mut text = line;
            let mut unresolved_file = None;
            let file_entry = files.peek().filter(|(_, file)| file.start <= source);
            if let Some(&(index, file)) = file_entry {
                if self.file_filters.hides(file) {
                    continue;
                }
                if let Some(scopes) = self.hunk_scopes.get(&index) {
                    if let Some(header) = scopes.get(&(source - file.start)) {
                        text = header;
                    }
                } else if file.submodule.is_none() && file.lazy_untracked_path.is_none() {
                    unresolved_file = Some((index, file.path_bytes.as_slice()));
                }
            }
            // The placeholder for unloaded untracked contents is internal.
            if !(text.contains("glog-lazy-untracked:")
                && crate::ansi::plain(text).starts_with("glog-lazy-untracked:"))
            {
                result.push(SearchableShowLine {
                    route: Vec::new(),
                    source,
                    text: diff::stash_section(text).map_or(text, |layer| layer.label()),
                    unresolved_file,
                    file: file_entry.map(|(_, file)| *file),
                });
            }
            if let Some((path, child)) = children.get(&(source + 1)) {
                for mut line in child.searchable_show_lines() {
                    line.route.insert(0, (*path).clone());
                    result.push(line);
                }
            }
        }
        result
    }

    pub(crate) fn show_search_offset(
        &self,
        index: usize,
        query: &crate::search::Query,
    ) -> Option<usize> {
        if !query.is_patch() {
            return Some(0);
        }
        if let Some((path, child_index)) = self.submodule_rows.get(&index) {
            // Nested patch rows gain two columns of indentation per level.
            return self.submodules[path]
                .show_search_offset(*child_index, query)
                .map(|offset| offset + 2);
        }
        let row = self.show_rows.get(index)?;
        self.show_files[row.patch_file()?].change_offset(row.source, &crate::ansi::plain(&row.text))
    }

    fn show_location(&self, row: usize) -> (Vec<Vec<u8>>, usize) {
        if let Some((path, index)) = self.submodule_rows.get(&row) {
            let (mut route, source) = self.submodules[path].show_location(*index);
            route.insert(0, path.clone());
            (route, source)
        } else {
            (
                Vec::new(),
                self.show_rows.get(row).map_or(0, |row| row.source),
            )
        }
    }

    fn reveal_show_location(&mut self, route: &[Vec<u8>], source: usize) -> Option<usize> {
        self.summary_cursor = crate::path_groups::Cursor::default();
        let file = self.show_files.iter().find(|file| match route.first() {
            Some(path) => file.key == *path,
            None => (file.start..file.end).contains(&source),
        });
        if let Some(file) = file {
            // Reveal ancestors in every repository along the search route,
            // including folders enclosing an already loaded submodule.
            for directory in crate::path_groups::directories(&file.path_bytes) {
                self.collapsed_directories
                    .remove(&crate::summary_paths::key(directory, file.stash_layer));
            }
        }
        if let Some((path, rest)) = route.split_first() {
            let index = self
                .submodules
                .get_mut(path)?
                .reveal_show_location(rest, source)?;
            self.expanded_folds.insert(path.clone());
            self.rebuild_show_rows();
            return self
                .submodule_rows
                .iter()
                .find_map(|(row, (p, i))| (p == path && *i == index).then_some(*row));
        }
        // Searching gitlink metadata selects its summary without loading
        // history, and unloaded untracked headers select their folded row.
        let unloaded = |f: &&crate::diff::FileSection| {
            f.submodule.is_some() || f.lazy_untracked_path.is_some()
        };
        let folded_start = file.filter(unloaded).map(|f| f.start);
        if let Some(file) = file.filter(|f| !unloaded(f)) {
            // Reveal the match in both stat and patch views.
            self.collapsed_patches.remove(&file.key);
            self.expanded_folds.insert(file.key.clone());
        }
        // Revealing ancestor folders also changes rows for files whose
        // contents stay unloaded, including submodule summaries.
        self.rebuild_show_rows();
        self.show_rows.iter().enumerate().position(|(index, row)| {
            !self.submodule_rows.contains_key(&index)
                && if let Some(start) = folded_start {
                    row.source == start && (row.summary || row.folded)
                } else {
                    row.source == source && !row.summary
                }
        })
    }

    pub(crate) fn submodule_diff(
        repository: git::Repository,
        old: &str,
        new: &str,
        text: String,
        images_enabled: bool,
    ) -> Self {
        let mut child = Self::new(Vec::new());
        child.images.enabled = images_enabled;
        child.submodule_patch = Some(SubmodulePatch {
            repository,
            old: old.to_owned(),
            new: new.to_owned(),
        });
        child.show_stat = true;
        child.show_text = if text.is_empty() {
            "No file changes between these commits.\n".to_owned()
        } else {
            text
        };
        child.ensure_show_rows();
        child
    }

    pub fn toggle_show_file(&mut self) {
        // Loading an untracked file shifts the source lines a pending
        // search continues from.
        self.cancel_hunk_search();
        if let Some(crate::summary_paths::Target::Directory(path)) = self
            .show_rows
            .get(self.show_cursor)
            .and_then(|row| row.path.as_ref())
            .and_then(|path| path.focused(&self.summary_cursor))
            .cloned()
        {
            self.activate_summary_path(
                self.show_cursor,
                crate::summary_paths::Target::Directory(path),
            );
            return;
        }
        if let Some((path, index)) = self.submodule_rows.get(&self.show_cursor).cloned() {
            let child = self.submodules.get_mut(&path).unwrap();
            child.show_cursor = index;
            child.toggle_show_file();
            self.status = child.status.clone();
            // Menus draw from the outermost view.
            self.show_link_menu = child.show_link_menu.take();
            let cursor = child.show_cursor;
            self.rebuild_show_rows();
            // Collapsing a child changes the flattened row indices. Follow its
            // selected summary instead of retaining the old patch's row number.
            if let Some(row) = self
                .submodule_rows
                .iter()
                .find_map(|(row, (p, index))| (p == &path && *index == cursor).then_some(*row))
            {
                self.show_cursor = row;
            }
            self.search_match = None;
            self.show_scroll = Some(ShowScroll::Cursor);
            return;
        }
        let Some(file_index) = self
            .show_rows
            .get(self.show_cursor)
            .and_then(|row| row.file)
        else {
            return;
        };
        let file = &self.show_files[file_index];
        let ordinary_patch = self.ordinary_patch(file);
        let path = file.key.clone();
        let source = file.start;
        if let Some((old, new)) = &file.submodule {
            if !self.submodules.contains_key(&path) {
                match git::show_submodule(
                    self.show_repository(),
                    git::raw_path(&file.path_bytes),
                    old,
                    new,
                ) {
                    Ok((repository, text)) => {
                        let child =
                            Self::submodule_diff(repository, old, new, text, self.images.enabled);
                        self.submodules.insert(path.clone(), Box::new(child));
                        self.status = None;
                    }
                    Err(error) => {
                        // Offer GitHub instead, without launching a browser
                        // unannounced from a key meant to expand.
                        let target = self.submodule_comparison(file, old, new);
                        self.status = Some(error);
                        if let Some(target) = target {
                            self.choose_show_link([(String::new(), target)]);
                        }
                        return;
                    }
                }
            }
        }
        let loaded = if let Some(untracked_path) = file.lazy_untracked_path.clone() {
            match git::show_untracked(&git::raw_path(&untracked_path)) {
                Ok(text) => {
                    let mut lines: Vec<_> = self.show_text.lines().map(str::to_owned).collect();
                    lines.splice(file.start..file.end, text.lines().map(str::to_owned));
                    self.show_text = lines.join("\n");
                    self.show_text.push('\n');
                    self.show_files = diff::file_sections(&self.show_text);
                    self.hunk_scopes.clear();
                    self.pin_links.clear();
                    self.text_counts = Default::default();
                    self.code_counts = Default::default();
                    self.expanded_folds.insert(path.clone());
                    self.status = None;
                    true
                }
                Err(error) => {
                    self.status = Some(error);
                    return;
                }
            }
        } else {
            false
        };
        if ordinary_patch {
            if !self.collapsed_patches.remove(&path) {
                self.collapsed_patches.insert(path);
            }
        } else if loaded || !self.expanded_folds.remove(&path) {
            // A file unfolded in the summary stays unfolded in patch view.
            self.collapsed_patches.remove(&path);
            self.expanded_folds.insert(path);
        }
        self.search_match = None;
        self.rebuild_show_rows();
        self.show_cursor = self
            .show_rows
            .iter()
            .enumerate()
            .position(|(index, row)| {
                row.source == source && row.folded && !self.submodule_rows.contains_key(&index)
            })
            .or_else(|| self.show_rows.iter().position(|row| row.source == source))
            .unwrap_or(self.show_cursor);
        self.show_scroll = Some(ShowScroll::Cursor);
    }

    pub fn jump_show_file(&mut self, delta: isize) {
        let Some(source) = self.show_rows.get(self.show_cursor).map(|row| row.source) else {
            return;
        };
        let candidates = || {
            self.show_rows.iter().enumerate().filter(|(index, row)| {
                !self.submodule_rows.contains_key(index)
                    && row
                        .file
                        .is_some_and(|file| row.source == self.show_files[file].start)
            })
        };
        let target = if delta < 0 {
            candidates().rfind(|(_, row)| row.source < source)
        } else {
            candidates().find(|(_, row)| row.source > source)
        };
        // An expanded file's patch starts at its summary row's source; land
        // on the file's first row, as a forward jump would.
        let target = target
            .and_then(|(_, target)| candidates().find(|(_, row)| row.source == target.source));
        if let Some((index, _)) = target {
            self.show_cursor = index;
        }
    }

    fn show_row_at_screen(&self, screen: usize) -> usize {
        if self.show_row_starts.is_empty() {
            return screen.min(self.show_rows.len().saturating_sub(1));
        }
        self.show_row_starts
            .partition_point(|&start| start <= screen)
            .saturating_sub(1)
            .min(self.show_rows.len().saturating_sub(1))
    }

    pub fn open_branch(&mut self) {
        let Some(node) = self.commits.get(self.selected) else {
            return;
        };
        let args = crate::branches::log_args(node, &self.commits);
        let branch = node.branch().and_then(|node| {
            node.branches
                .iter()
                .find(|branch| branch.current)
                .or_else(|| node.branches.first())
        });
        let label = branch.map_or_else(|| node.short_hash.clone(), |branch| branch.name.clone());
        // Follow the chosen branch when watching, as a fresh picker would
        // open it. Shared ancestors name only fixed hashes, which no refresh
        // could change.
        let watch_source = match (branch, &self.watch_source) {
            (Some(branch), Some(WatchSource::Branches(picker))) => Some(WatchSource::BranchLog {
                picker: picker.clone(),
                branch: branch.clone(),
            }),
            _ => None,
        };
        // A restart watches the branch itself, rather than the hash it was at.
        let restart_args = match &watch_source {
            Some(WatchSource::BranchLog { branch, .. }) => {
                let revisions = std::iter::once(branch.refname()).chain(args[1..].iter().cloned());
                command_line(
                    "log",
                    std::iter::once("--watch".to_owned()).chain(revisions),
                )
            }
            _ => command_line("log", args.clone()),
        };
        let loaded = git::load_log_at(&args, self.repository.as_ref()).and_then(|commits| {
            if commits.is_empty() {
                return Err("No commits between this node and its shared ancestors".into());
            }
            let mut target = App::new(commits);
            self.prepare_followed(&mut target);
            target.context = format!("log {label}").into();
            target.title_revision = Some(label);
            target.watch_source = watch_source;
            target.refresh_log_folds();
            Ok(target)
        });
        self.enter_followed(loaded, Some(restart_args));
    }

    /// Open the commits of a branch leaving the history, as the Branches
    /// picker opens a branch since its shared ancestor.
    pub fn open_fork(&mut self, fork: &git::Fork) {
        let args = [
            fork.refname.clone(),
            format!("^{}", fork.anchor),
            "--".to_owned(),
        ];
        let loaded = git::load_log_at(&args, self.repository.as_ref()).and_then(|commits| {
            if commits.is_empty() {
                return Err(format!("{} has no commits of its own", fork.name));
            }
            let mut target = App::new(commits);
            self.prepare_followed(&mut target);
            target.context = format!("log {}", fork.name).into();
            target.title_revision = Some(fork.name.clone());
            target.refresh_log_folds();
            Ok(target)
        });
        self.enter_followed(loaded, Some(command_line("log", args)));
    }

    pub fn selected_branch_for_diff(&self) -> Result<&crate::branches::Branch, String> {
        let commit = self
            .commits
            .get(self.selected)
            .ok_or("No branch selected")?;
        let node = commit.branch().ok_or("No branch selected")?;
        let mut candidates = node
            .by_preference()
            .filter(|branch| branch.remote_name().is_some())
            .peekable();
        let first = *candidates
            .peek()
            .ok_or("No stored remote counterpart for the selected branch")?;
        // Another branch at this tip may still have a diverged counterpart.
        candidates
            .find(|branch| branch.remote_diff_name().is_ok())
            .ok_or_else(|| first.remote_diff_name().unwrap_err())
    }

    pub fn request_branch_diff(&mut self) {
        match self.selected_branch_for_diff().cloned() {
            Ok(branch) => self.request_range_diff_of(&branch),
            Err(error) => self.status = Some(error),
        }
    }

    /// Compare a branch at the selected node with where it is pushed.
    pub(crate) fn request_range_diff_of(&mut self, branch: &crate::branches::Branch) {
        if self.history != History::Branches {
            let repository = self.repository.clone();
            match repository.map_or_else(git::Repository::main, Ok) {
                Ok(repository) => {
                    self.pending_branch_diff = Some(
                        crate::branches::remote_diff::start_unresolved(branch.clone(), repository),
                    );
                    self.status = Some(format!("Loading range-diff…{}", self.keys.cancels()));
                }
                Err(error) => self.status = Some(error),
            }
            return;
        }
        // Watching may have updated the branch since it was offered.
        let node = self.commits.get(self.selected).and_then(Commit::branch);
        let Some(branch) = node
            .and_then(|node| node.branches.iter().find(|other| other.same_ref(branch)))
            .cloned()
        else {
            self.notice = Some(format!("{} is no longer selected", branch.name));
            return;
        };
        let repository = self
            .repository
            .clone()
            .map(Ok)
            .unwrap_or_else(git::Repository::main);
        let pending = repository.and_then(|repository| {
            crate::branches::remote_diff::start(
                &self.commits[self.selected],
                &branch,
                &self.commits,
                repository,
            )
        });
        match pending {
            Ok(pending) => {
                self.pending_branch_diff = Some(pending);
                self.status = Some(format!("Loading range-diff…{}", self.keys.cancels()));
            }
            Err(error) => self.status = Some(error),
        }
    }

    fn range_diff_pair(&mut self) -> Option<crate::range_diff::Pair> {
        let pair = (self.range_diff_view.as_ref()).and_then(|view| view.selected_pair());
        if pair.is_none() {
            self.notice = Some("Select a commit".into());
        }
        pair
    }

    pub(crate) fn open_range_diff_commit(&mut self) {
        if let Some(hash) =
            (self.range_diff_pair()).and_then(|pair| Some(pair.preferred()?.to_owned()))
        {
            self.follow_range_diff_commit(&hash);
        }
    }

    /// Show a commit that Range-diff names.
    pub(crate) fn follow_range_diff_commit(&mut self, hash: &str) {
        if let Some(full) = self.full_hash(hash) {
            self.follow_reference(&full);
        }
    }

    /// Act on Range-diff, clearing what earlier actions left.
    pub(crate) fn range_diff_action(&mut self, action: impl FnOnce(&mut crate::range_diff::View)) {
        self.search_match = None;
        self.status = None;
        if let Some(view) = &mut self.range_diff_view {
            action(view);
        }
    }

    pub(crate) fn fold_range_diff_changes(&mut self) {
        let mut folded = false;
        self.range_diff_action(|view| folded = view.toggle_fold());
        if !folded {
            self.notice = Some("No changes to fold".into());
        }
    }

    pub(crate) fn copy_range_diff_hash(&mut self) {
        if let Some(hash) =
            (self.range_diff_pair()).and_then(|pair| Some(pair.preferred()?.to_owned()))
        {
            self.pending_copy = self.full_hash(&hash);
        }
    }

    /// Range-diff only names commits by abbreviated hashes, which refs can
    /// share. Reports when there is no such commit.
    fn full_hash(&mut self, hash: &str) -> Option<String> {
        let full = git::resolve_commits([hash], self.repository.as_ref()).remove(hash);
        if full.is_none() {
            self.notice = Some(format!("Commit {hash} was not found"));
        }
        full
    }

    /// The pair selected in Range-diff, for its menu.
    pub(crate) fn range_diff_item(&mut self) -> Option<crate::item_actions::Item> {
        use crate::item_actions::{Item, Kind};
        let pair = self.range_diff_pair()?;
        let mut item = Item::new(format!("Commit {}", pair.preferred()?), Kind::Other);
        item.commit = true;
        item.fold = (self.range_diff_view.as_ref()).and_then(|view| view.fold_label());
        // Commits that didn't change have only one version.
        if let Some(old) = (pair.old).filter(|old| pair.new.as_ref().is_some_and(|new| new != old))
        {
            if let Some(old) = self.full_hash(&old) {
                item.texts.push(("old hash".into(), old.clone()));
                item.old_version = Some(old);
            }
        }
        Some(item)
    }

    pub fn cancel_branch_diff(&mut self) -> bool {
        if self.pending_branch_diff.take().is_some() {
            self.status = None;
            true
        } else {
            false
        }
    }

    pub fn poll_branch_diff(&mut self) -> bool {
        use std::sync::mpsc::TryRecvError;
        // The commit opened meanwhile must not be replaced.
        if self.mode != Mode::Log {
            return self.cancel_branch_diff();
        }
        // As in `poll_command`.
        if self.overlay_open() {
            return false;
        }
        let Some(pending) = &self.pending_branch_diff else {
            return false;
        };
        let result = match pending.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err("Could not load range-diff".into()),
        };
        self.pending_branch_diff = None;
        self.status = None;
        let loaded = result.map(|loaded| {
            let mut target = App::range_diff(loaded.view);
            self.prepare_followed(&mut target);
            target.context = loaded.context.into();
            target
        });
        self.enter_followed(loaded, None);
        true
    }

    pub fn grep_action(&mut self, action: crate::grep::Action) {
        if let Some(view) = &mut self.grep_view {
            view.action(action);
        }
        self.search_match = None;
        self.status = None;
    }

    pub(crate) fn is_file_list(&self) -> bool {
        self.grep_view.as_ref().is_some_and(|view| view.file_list)
    }

    pub(crate) fn open_path_history(&mut self) {
        if let Some(view) = &self.grep_view {
            let loaded = view.path_history().and_then(|history| history.load());
            self.enter_followed(loaded, None);
        }
    }

    pub fn open_grep_match(&mut self) {
        if self.history == History::GithubSearch
            && self
                .grep_view
                .as_ref()
                .and_then(crate::grep::View::github_match_target)
                .is_some()
        {
            self.request_github_file(crate::github_search::Action::Open);
            return;
        }
        match self.grep_view.as_ref().and_then(crate::grep::View::open) {
            Some(loaded) => self.enter_grep_match(loaded),
            None => self.grep_action(crate::grep::Action::Fold),
        }
    }

    pub fn blame_grep_match(&mut self) {
        let date = self.blame_date.as_deref();
        let loaded = self.grep_view.as_ref().and_then(|view| view.blame(date));
        let prompt = if self.is_file_list() {
            "Select a file to blame"
        } else {
            "Select a match to blame"
        };
        self.enter_grep_match(loaded.unwrap_or_else(|| Err(prompt.into())));
    }

    fn enter_grep_match(&mut self, loaded: Result<App, String>) {
        let loaded = loaded.map(|mut target| {
            target.search.clone_from(&self.search);
            target.search_reverse = self.search_reverse;
            target
        });
        self.enter_followed(loaded, None);
    }

    fn request_github_file(&mut self, action: crate::github_search::Action) {
        let target = self
            .grep_view
            .as_ref()
            .and_then(crate::grep::View::github_target);
        match target {
            Some(target) => {
                self.pending_github_file =
                    Some(crate::github_search::Pending::start(target, action));
                self.status = Some(format!("Loading GitHub file…{}", self.keys.cancels()));
            }
            None => self.status = Some("No file selected".into()),
        }
    }

    pub fn cancel_github_file(&mut self) -> bool {
        if self.pending_github_file.take().is_some() {
            self.status = None;
            true
        } else {
            false
        }
    }

    pub fn poll_github_file(&mut self) -> bool {
        use std::sync::mpsc::TryRecvError;
        let Some(pending) = self.pending_github_file.take() else {
            return false;
        };
        let loaded = match pending.receiver.try_recv() {
            Ok(loaded) => loaded,
            Err(TryRecvError::Empty) => {
                self.pending_github_file = Some(pending);
                return false;
            }
            Err(TryRecvError::Disconnected) => Err("Could not load GitHub file".into()),
        };
        match loaded {
            Err(error) => self.status = Some(error),
            Ok(crate::github_search::Outcome::Open(preview)) => {
                self.status = None;
                self.enter_followed(Ok(preview.into_app()), None)
            }
            Ok(crate::github_search::Outcome::Browse(url)) => {
                self.follow_link(&crate::commit_links::Target::Url(url));
            }
        }
        true
    }

    /// Retain the last picker snapshot even when quitting from a followed view.
    pub fn branch_picker(&self) -> Option<&App> {
        if self.history == History::Branches {
            Some(self)
        } else {
            self.reference_back
                .as_deref()
                .and_then(App::branch_picker)
                .or_else(|| {
                    self.views
                        .saved
                        .get(&crate::views::View::Branches)
                        .and_then(|app| app.branch_picker())
                })
        }
    }

    /// The view this one was followed from, if any.
    pub(crate) fn followed_from(&self) -> Option<&App> {
        self.reference_back.as_deref()
    }

    /// The command line that reopens this followed view, if it has one.
    pub(crate) fn followed_args(&self) -> Option<&[String]> {
        self.followed_args.as_deref()
    }

    pub fn has_reference_back(&self) -> bool {
        !self.log_back.is_empty() || self.reference_back.is_some()
    }

    /// Whether Escape in Status returns along followed references rather
    /// than switching to Log, as Tab does. Only callers that exit on Escape
    /// want it to unwind instead.
    pub fn status_escape_goes_back(&self) -> bool {
        self.exit_on_esc && self.has_reference_back()
    }

    pub fn has_show_reference_back(&self) -> bool {
        self.followed_show_reference
    }

    fn reference_log(&self, hash: &str) -> Option<git::LoadedLog> {
        let origin = self.reference_back.as_deref()?;
        if !self.followed_show_reference || origin.history != History::Log {
            return None;
        }
        let contains_target = |commits: &[Commit]| commits.iter().any(|commit| commit.hash == hash);
        if let Some(args) = &origin.pending_history {
            // Standalone Show loads its log lazily. Try that scope before
            // falling back to history rooted at the linked commit.
            origin.reference_log(hash).or_else(|| {
                git::load_log_at(args, origin.repository.as_ref())
                    .ok()
                    .filter(|log| contains_target(log))
            })
        } else {
            contains_target(&origin.commits).then(|| origin.commits.clone().into())
        }
    }

    /// Follow a fixup within this Log, opening any fold hiding its target.
    /// Returning goes back to the fixup, whichever row was selected.
    pub fn follow_fixup(&mut self, link: LogLink) {
        let LogLink {
            from,
            target: index,
        } = link;
        if self.history != History::Log || from.max(index) >= self.commits.len() {
            return;
        }
        let mut bookmark = LogBookmark {
            hash: self.commits[from].hash.clone(),
            offset: self.log_offset,
            shown_type: None,
            shown_merges: false,
        };
        let target = &self.commits[index];
        if self.log_folds.filter_hidden(index, target) {
            let kind = self.log_folds.hiding_type(index, target);
            let merge = target.parents.len() > 1;
            let shown = self
                .log_folds
                .change_filters(&self.commits, |types, merges| {
                    bookmark.shown_type = kind.filter(|kind| types.remove(kind));
                    bookmark.shown_merges = merge && std::mem::take(merges);
                });
            if let Err(error) = shown {
                self.status = Some(error);
            }
        }
        self.log_back.push(bookmark);
        self.log_folds.reveal(index, &self.commits);
        self.selected = index;
        self.center_selection = true;
        self.search_match = None;
    }

    /// Whether Enter on this row toggles its file. In patch view,
    /// only the header folds, so Enter never moves the reading position.
    fn enter_folds_at(&self, cursor: usize) -> bool {
        if let Some((path, index)) = self.submodule_rows.get(&cursor) {
            return self
                .submodules
                .get(path)
                .is_some_and(|child| child.enter_folds_at(*index));
        }
        // Image previews sit inside the patch, so they don't fold it either.
        self.show_rows.get(cursor).is_some_and(|row| {
            row.file
                .filter(|_| !row.folded && !row.summary)
                .is_none_or(|index| {
                    self.show_stat
                        || (row.preview.is_none() && row.source == self.show_files[index].start)
                })
        })
    }

    pub(crate) fn open_show_link_or_toggle_file(&mut self) {
        let Some(row) = self.show_rows.get(self.show_cursor) else {
            return;
        };
        let Some(links) = row
            .message_entry(&self.show_links)
            .filter(|links| !links.is_empty())
        else {
            if self.enter_folds_at(self.show_cursor) {
                self.toggle_show_file();
            }
            return;
        };
        let text = crate::ansi::plain(&row.text);
        let links: Vec<_> = links
            .iter()
            .map(|link| {
                let label = text.get(link.range.clone()).unwrap_or_default();
                (label.to_owned(), link.target.clone())
            })
            .collect();
        self.choose_show_link(links);
    }

    pub(crate) fn click_show_link(&mut self, target: crate::commit_links::Target) {
        self.choose_show_link([(String::new(), target)]);
    }

    fn choose_show_link(
        &mut self,
        links: impl IntoIterator<Item = (String, crate::commit_links::Target)>,
    ) {
        use crate::commit_links::Target;
        // A new link choice supersedes a link still loading.
        self.cancel_message_link();
        let mut options: Vec<(String, Option<Target>)> = Vec::new();
        let mut pull_request = None;
        let mut confirm = false;
        for (label, target) in links {
            if options
                .iter()
                .any(|(_, existing)| existing.as_ref() == Some(&target))
            {
                continue;
            }
            if let Target::PullRequest {
                repository,
                number,
                issue_number,
            } = &target
            {
                if let Some(commit) = self.commits.get(self.selected) {
                    let (url, number, merge) = (repository.clone(), *number, commit.hash.clone());
                    let local = self.repository.clone();
                    self.status = None;
                    pull_request = Some(PullRequestCheck {
                        option: options.len(),
                        number,
                        has_issue: issue_number.is_some(),
                        read: git::BackgroundRead::start(move |cancel| {
                            crate::github_pull_request::check(
                                &url,
                                number,
                                &merge,
                                local.as_ref(),
                                cancel,
                            )
                        }),
                    });
                }
                options.push((format!("Checking if #{number} is an issue or a PR"), None));
                if let Some(issue) = issue_number {
                    options.push((
                        format!("Open issue #{number} on GitHub"),
                        Some(Target::Url(format!("{repository}/issues/{issue}"))),
                    ));
                }
            } else if let Target::Browse { label, url } = target {
                confirm = true;
                options.push((label, Some(Target::Url(url))));
            } else {
                options.push((label, Some(target)));
            }
        }
        if let ([(_, Some(target))], false) = (options.as_slice(), confirm) {
            self.follow_link(target);
        } else {
            self.show_link_menu = Some(ShowLinkMenu {
                options,
                selected: 0,
                pull_request,
            });
        }
    }

    pub(crate) fn select_show_link(&mut self) {
        if let Some(menu) = self
            .show_link_menu
            .take_if(|menu| !menu.disabled(menu.selected))
        {
            if let Some(target) = &menu.options[menu.selected].1 {
                self.follow_link(target);
            }
        }
    }

    pub(crate) fn poll_show_link_menu(&mut self) -> bool {
        self.show_link_menu
            .as_mut()
            .is_some_and(|menu| menu.poll(&mut self.status))
    }

    pub(crate) fn checking_show_link(&self) -> bool {
        self.show_link_menu
            .as_ref()
            .is_some_and(ShowLinkMenu::checking)
    }

    pub fn follow_link(&mut self, target: &crate::commit_links::Target) {
        use crate::commit_links::Target;
        self.cancel_message_link();
        match target {
            Target::Commit(hash) => self.follow_reference(hash),
            Target::Range(range) => self.follow_range(range),
            Target::File { path, line } => {
                let Some(revision) = self
                    .commits
                    .get(self.selected)
                    .map(|commit| commit.hash.clone())
                else {
                    return;
                };
                let loaded = self
                    .repository
                    .clone()
                    .map_or_else(git::Repository::main, Ok)
                    .and_then(|repository| {
                        crate::blame::load_file_at(
                            revision,
                            path.as_bytes().to_vec(),
                            repository,
                            *line,
                            true,
                        )
                    });
                self.enter_followed(loaded, None);
            }
            Target::Quote(phrase) => {
                let phrase = phrase.clone();
                self.load_message_link(
                    crate::activity::Task::QuoteSearch,
                    move |repository, revision, cancel| {
                        let repository = repository.map_or_else(git::Repository::main, Ok)?;
                        crate::grep::load_quote(repository, &phrase, revision, cancel)
                            .map(crate::grep::LoadedQuote::into_app)
                    },
                );
            }
            Target::PullRequest {
                repository, number, ..
            } => {
                let url = repository.clone();
                let number = *number;
                self.load_message_link(
                    crate::activity::Task::PullRequestCommits,
                    move |repository, revision, cancel| {
                        let (url, commits) = crate::github_pull_request::commits(
                            &url,
                            number,
                            revision,
                            repository.as_ref(),
                            cancel,
                        )?;
                        let mut target = App::new(commits);
                        target.context = format!("{url}/pull/{number}").into();
                        target.title_revision = Some(format!("PR #{number}"));
                        Ok(target)
                    },
                );
            }
            Target::Url(url) => match crate::commit_links::open_url(url) {
                Ok(result) => {
                    self.browser_results.push(result);
                    self.status = None;
                }
                Err(error) => self.status = Some(error),
            },
            Target::Browse { .. } => self.choose_show_link([(String::new(), target.clone())]),
        }
    }

    fn load_message_link(
        &mut self,
        task: crate::activity::Task,
        load: impl FnOnce(Option<git::Repository>, &str, &git::Cancel) -> Result<App, String>
            + Send
            + 'static,
    ) {
        let Some(commit) = self.commits.get(self.selected) else {
            return;
        };
        let revision = commit.hash.clone();
        let repository = self.repository.clone();
        let source = revision.clone();
        self.pending_message_link = Some(PendingMessageLink {
            revision,
            task,
            read: git::BackgroundRead::start(move |cancel| {
                load(repository, &source, cancel).map(Box::new)
            }),
        });
    }

    pub fn cancel_message_link(&mut self) -> bool {
        self.pending_message_link.take().is_some()
    }

    pub fn loading_message_link(&self) -> bool {
        self.pending_message_link.is_some()
    }

    pub(crate) fn diagnosing_editor_path(&self) -> bool {
        self.editor_diagnosis.is_some()
    }

    pub(crate) fn cancel_stale_message_link(&mut self) -> bool {
        let stale = self.pending_message_link.as_ref().is_some_and(|pending| {
            self.mode != Mode::Show
                || self
                    .commits
                    .get(self.selected)
                    .is_none_or(|commit| commit.hash != pending.revision)
        });
        stale && self.cancel_message_link()
    }

    pub fn poll_message_link(&mut self) -> bool {
        use std::sync::mpsc::TryRecvError;
        if self.cancel_stale_message_link() {
            return true;
        }
        if self.overlay_open() {
            return false;
        }
        let Some(pending) = &self.pending_message_link else {
            return false;
        };
        let result = match pending.read.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err("Could not load commit message link".into()),
        };
        self.pending_message_link = None;
        let loaded = result.map(|app| {
            let mut target = *app;
            // A loaded Log, such as a PR's commits, follows like any other.
            if target.history == History::Log {
                self.prepare_followed(&mut target);
                target.refresh_log_folds();
                // Filters carried over may hide the newest commit.
                target.top();
            }
            target
        });
        self.enter_followed(loaded, None);
        true
    }

    pub fn open_github_commit(&mut self) {
        match self.github_commit_url() {
            Ok(url) => self.follow_link(&crate::commit_links::Target::Url(url)),
            Err(error) => self.set_external_error(Some(error)),
        }
    }

    fn github_commit_url(&mut self) -> Result<String, String> {
        let commit = self
            .commits
            .get(self.selected)
            .ok_or("No commit selected")?;
        if commit.kind != CommitKind::Revision {
            return Err("These changes have no GitHub commit page".into());
        }
        if matches!(commit.annotation, Some(git::Annotation::Stash(_))) {
            return Err("Stashes have no GitHub commit page".into());
        }
        let hash = commit.hash.clone();
        if self.github_repository.is_none() {
            self.github_repository = Some(git::github_repository_at(self.show_repository()));
        }
        let repository = self
            .github_repository
            .as_ref()
            .and_then(Option::as_ref)
            .ok_or("No GitHub repository found in Git remotes")?;
        let mut url = format!("{repository}/commit/{hash}");
        if self.mode == Mode::Show {
            // Expanded submodules compare two revisions, not the enclosing
            // commit. Keep those rows on that commit's gitlink diff instead.
            let anchor = match self.cursor_file(self.show_cursor) {
                Some(CursorFile::Submodule { gitlink, .. }) => {
                    Some(crate::commit_links::diff_anchor(&gitlink.path_bytes, None))
                }
                Some(CursorFile::Own { file, line }) => Some(crate::commit_links::diff_anchor(
                    &file.path_bytes,
                    crate::hunk::position(&self.file_patch(file), line),
                )),
                None => None,
            };
            url.extend(anchor);
        }
        Ok(url)
    }

    /// Report browser failures, returning whether one was reported.
    pub fn poll_browser(&mut self) -> bool {
        use std::sync::mpsc::TryRecvError;
        let mut failure = None;
        self.browser_results
            .retain(|receiver| match receiver.try_recv() {
                Ok(Err(error)) => {
                    failure = Some(error);
                    false
                }
                Ok(Ok(())) | Err(TryRecvError::Disconnected) => false,
                Err(TryRecvError::Empty) => true,
            });
        let failed = failure.is_some();
        if failed {
            self.status = failure;
        }
        failed
    }

    /// Show the full linked commit, even when the current log omits it.
    pub fn follow_reference(&mut self, hash: &str) {
        let args = if self.show_stat {
            vec!["--stat".to_owned(), hash.to_owned()]
        } else {
            vec![hash.to_owned()]
        };
        let loaded = git::load_show_app_with(&args, self.repository.as_ref(), |target| {
            self.prepare_followed(target);
            target.followed_show_reference = matches!(self.mode, Mode::Show | Mode::RangeDiff);
            let commit = &target.commits[target.selected];
            if target.followed_show_reference {
                if let Some(kind) = crate::log_folds::commit_type(commit) {
                    target.log_folds.hidden_types.remove(kind.as_ref());
                }
                if commit.parents.len() > 1 {
                    target.log_folds.hide_merges = false;
                }
            }
        })
        .and_then(|mut target| match target.status.take() {
            Some(error) => Err(error),
            None => {
                let short = &target.commits[target.selected].short_hash;
                target.context = format!("show {short}").into();
                Ok(target)
            }
        });
        self.enter_followed(loaded, Some(command_line("show", args)));
    }

    /// Browse the commits of a `base..head` range of full hashes as a Log.
    fn follow_range(&mut self, range: &str) {
        let label = range
            .split("..")
            .map(|hash| &hash[..hash.len().min(7)])
            .collect::<Vec<_>>()
            .join("..");
        let args = [range.to_owned(), "--".to_owned()];
        let loaded = git::load_log_at(&args, self.repository.as_ref()).and_then(|commits| {
            if commits.is_empty() {
                return Err(format!("no commits in {label}"));
            }
            let mut target = App::new(commits);
            self.prepare_followed(&mut target);
            target.context = format!("log {label}").into();
            target.title_revision = Some(label);
            target.refresh_log_folds();
            // Filters carried over may hide the newest commit.
            target.top();
            Ok(target)
        });
        self.enter_followed(loaded, Some(command_line("log", args)));
    }

    fn prepare_followed(&self, target: &mut App) {
        // Followed references stay in the same repository.
        target.set_repository(self.repository.clone());
        target.github_repository = self.github_repository.clone();
        target.file_filters = self.file_filters.clone();
        // Followed views start unwatched; branch Logs may opt in with W.
        // Leave watch on the saved origin so returning resumes its refreshes.
        // Reflog, stash, and blame views have their own formats and no type
        // filters; only a Log's settings carry over to the followed history.
        if self.history == History::Log {
            target.log_format = self.log_format.clone();
            target.log_folds.ascii_graph = self.log_folds.ascii_graph;
            target.log_folds.start_collapsed = self.log_folds.start_collapsed;
            target.log_folds.hidden_types = self.log_folds.hidden_types.clone();
            target.log_folds.hide_merges = self.log_folds.hide_merges;
        }
    }

    /// Replace this view with a followed one, keeping it to return to.
    /// Failed loads leave the current view and its return path intact.
    /// `args` is the command line that reopens it, if any.
    fn enter_followed(&mut self, loaded: Result<App, String>, args: Option<Vec<String>>) {
        let mut target = match loaded {
            Ok(target) => target,
            Err(error) => {
                self.status = Some(error);
                return;
            }
        };
        target.blame_date.clone_from(&self.blame_date);
        target.followed_args = args;
        self.hand_over(&mut target);
        target.rebuild_show_rows();
        let mut origin = std::mem::replace(self, target);
        origin.suspend();
        // Keep the views behind a chain of references small. Returning
        // restores the displayed text; only other commits reload.
        origin.cache.clear();
        origin.cache_order.clear();
        self.reference_back = Some(Box::new(origin));
    }

    pub fn reference_back(&mut self) {
        if let Some(bookmark) = self.log_back.pop() {
            self.mode = Mode::Log;
            // Hide only what following showed, keeping later filter changes.
            if bookmark.shown_type.is_some() || bookmark.shown_merges {
                let hidden = self
                    .log_folds
                    .change_filters(&self.commits, |types, merges| {
                        types.extend(bookmark.shown_type);
                        *merges |= bookmark.shown_merges;
                    });
                if let Err(error) = hidden {
                    self.status = Some(error);
                }
            }
            if let Some(index) = self
                .commits
                .iter()
                .position(|commit| commit.hash == bookmark.hash)
            {
                self.log_folds.reveal(index, &self.commits);
                self.selected = index;
            }
            self.ensure_log_selection();
            self.log_offset = bookmark.offset;
            self.center_selection = false;
            self.search_match = None;
            return;
        }
        if let Some(mut origin) = self.reference_back.take() {
            // Saved views discard their cache. Restore the displayed commit's
            // entry on return so switching tabs keeps its folds and viewport.
            if let Some(commit) = origin
                .commits
                .get(origin.selected)
                .filter(|commit| commit.kind == CommitKind::Revision)
            {
                let key = commit.show_cache_key();
                origin.cache_order.push_back(key.clone());
                origin.cache.insert(
                    key,
                    CachedShow {
                        text: origin.show_text.clone(),
                        links: Some(origin.show_links.clone()),
                        context: origin.show_context,
                    },
                );
            }
            self.hand_over(&mut origin);
            // Filters persist while browsing, including changes made after
            // following.
            let filters = std::mem::take(&mut self.file_filters);
            *self = *origin;
            if self.file_filters != filters {
                self.set_file_filters(filters);
            }
            self.redraw = true;
        }
    }

    /// Saved views are not polled, so a request they started would otherwise
    /// complete unseen and take over the view when the user returns to it.
    fn suspend(&mut self) {
        self.cancel_command();
        self.cancel_hunk_search();
        self.cancel_editor_diagnosis();
        self.cancel_branch_diff();
        self.cancel_github_file();
        self.cancel_message_link();
    }

    /// Move state that belongs to the session, rather than to a view, into the
    /// view replacing this one. Only the active view is drawn and polled.
    fn hand_over(&mut self, view: &mut App) {
        view.exit_on_esc = self.exit_on_esc;
        view.keys = std::mem::take(&mut self.keys);
        view.pending_copy = self.pending_copy.take();
        view.notice = self.notice.take();
        if view.code_stats != self.code_stats || view.stat_unit != self.stat_unit {
            view.code_stats = self.code_stats;
            view.stat_unit = self.stat_unit;
            if let Some(status) = &mut view.status_view {
                status.set_code_stats(self.code_stats);
                status.set_stat_unit(self.stat_unit);
            }
            view.rebuild_show_rows_preserving_cursor();
        }
        view.set_show_wrap(self.show_wrap);
        view.set_blame_wrap(self.blame_wrap.enabled);
        view.hide_blame_line_numbers = self.hide_blame_line_numbers;
        view.views = std::mem::take(&mut self.views);
        self.transfer_terminal(view);
        // Patches loaded before context lines were adjusted elsewhere.
        if view.mode == Mode::Show
            && view.show_context != crate::patch_options::session_context()
            && view
                .commits
                .get(view.selected)
                .is_some_and(|commit| commit.kind != CommitKind::WorkingTree)
        {
            view.reload_show_context();
        }
    }

    fn transfer_terminal(&mut self, view: &mut App) {
        view.images = std::mem::take(&mut self.images);
        view.browser_results = std::mem::take(&mut self.browser_results);
        view.histories = std::mem::take(&mut self.histories);
        // A followed view may have looked up the repository its origin hasn't.
        if self.repository == view.repository && self.github_repository.is_some() {
            view.github_repository = self.github_repository.clone();
        }
    }

    /// A view's label, then what was opened from it, up to what it shows.
    pub(crate) fn view_trail(&self, view: crate::views::View) -> Vec<&str> {
        let mut trail = Vec::new();
        let mut shown = if view == self.views.active() {
            Some(self)
        } else {
            self.views.saved.get(&view).map(Box::as_ref)
        };
        while let Some((app, origin)) =
            shown.and_then(|app| Some((app, app.reference_back.as_deref()?)))
        {
            trail.push(&*app.context);
            shown = Some(origin);
        }
        trail.push(self.views.label(view));
        trail.reverse();
        trail
    }

    pub fn open_view_menu(&mut self) {
        self.cancel_editor_diagnosis();
        self.cancel_message_link();
        self.help = None;
        self.views.refresh_options();
        self.view_menu = self
            .views
            .options()
            .iter()
            .position(|view| *view == self.views.active());
    }

    pub fn open_help(&mut self) {
        self.cancel_editor_diagnosis();
        self.cancel_message_link();
        self.help_scroll = crate::ui::HelpScroll::default();
        self.help = Some(crate::ui::Help::Keys(Default::default()));
    }

    pub fn select_view(&mut self) {
        let Some(index) = self.view_menu.take() else {
            return;
        };
        let Some(view) = self.views.options().get(index).copied() else {
            return;
        };
        let branches_from_blame =
            view == crate::views::View::Branches && self.history == History::Blame;
        if view == self.views.active() {
            // A followed Blame can itself occupy the Branches slot.
            if branches_from_blame {
                let loaded = view.load().map(|mut target| {
                    self.focus_blamed_commit(&mut target);
                    target
                });
                self.enter_followed(loaded, None);
            }
            return;
        }
        use std::collections::hash_map::Entry;
        // Views loaded afresh are opened from this one; saved views keep
        // their own settings.
        let load = || {
            view.load().map(|mut app| {
                app.blame_date.clone_from(&self.blame_date);
                app
            })
        };
        let target = match self.views.saved.entry(view) {
            Entry::Occupied(saved)
                if branches_from_blame
                    && (saved.get().history != History::Branches
                        || saved.get().mode != Mode::Log) =>
            {
                // Load first so an error leaves the saved drill-down available.
                load().map(|graph| {
                    let mut review = *saved.remove();
                    review.enter_followed(Ok(graph), None);
                    review
                })
            }
            Entry::Occupied(saved) => Ok(*saved.remove()),
            Entry::Vacant(_) => load(),
        };
        let mut target = match target {
            Ok(app) => app,
            Err(error) => {
                self.set_external_error(Some(error));
                return;
            }
        };
        if branches_from_blame {
            self.focus_blamed_commit(&mut target);
        } else if self.mode == Mode::Log
            && matches!(
                (self.history, target.history),
                (History::Log, History::Branches) | (History::Branches, History::Log)
            )
            && matches!(target.mode, Mode::Log | Mode::Status)
        {
            target.load_history();
            if let Some(index) = self
                .commits
                .get(self.selected)
                .filter(|commit| commit.kind == CommitKind::Revision)
                .and_then(|selected| {
                    target
                        .commits
                        .iter()
                        .position(|commit| commit.hash == selected.hash)
                })
            {
                target.log_folds.reveal(index, &target.commits);
                if target.log_folds.visible(index) {
                    target.selected = index;
                    target.mode = Mode::Log;
                    target.center_selection = true;
                    target.search_match = None;
                }
            }
        }
        self.hand_over(&mut target);
        let previous = target.views.activate(view);
        let mut origin = std::mem::replace(self, target);
        origin.suspend();
        self.views.saved.insert(previous, Box::new(origin));
        if let Some(status) = &mut self.status_view {
            status.enable_images(self.images.enabled);
        }
        self.rebuild_show_rows_preserving_cursor();
        self.redraw = true;
    }

    fn focus_blamed_commit(&self, graph: &mut App) {
        if let Some(index) = self
            .commits
            .get(self.selected)
            .filter(|commit| commit.kind == CommitKind::Revision)
            .and_then(|commit| {
                crate::branches::containing_node(
                    &graph.commits,
                    &commit.hash,
                    graph.repository.as_ref(),
                )
            })
        {
            graph.selected = index;
            graph.center_selection = true;
            graph.search_match = None;
        }
    }

    pub fn click_show_row(&mut self, visible_row: usize) {
        let screen = self.show_offset.saturating_add(visible_row);
        if self
            .show_row_starts
            .last()
            .is_some_and(|&total| screen >= total)
        {
            return;
        }
        let clicked = self.show_row_at_screen(screen);
        // Deliberately two-step: a first click only focuses a folded row, and
        // clicking the focused row unfolds it.
        let already_focused = self.show_cursor_screen() == screen;
        self.set_show_cursor_screen(screen);
        self.summary_cursor = crate::path_groups::Cursor::default();
        if already_focused && self.show_rows.get(clicked).is_some_and(|row| row.folded) {
            self.toggle_show_file();
        }
    }

    fn insert_cache(&mut self, key: String, text: String) {
        if self.cache.len() >= 8 {
            if let Some(old) = self.cache_order.pop_front() {
                self.cache.remove(&old);
            }
        }
        self.cache_order.push_back(key.clone());
        self.cache.insert(
            key,
            CachedShow {
                text,
                links: None,
                context: crate::patch_options::session_context(),
            },
        );
    }

    pub fn load_histories(&mut self) {
        self.histories = crate::prompt_history::Histories::load();
    }

    pub fn load_keys(&mut self) {
        let (keys, problem) = Keymap::load();
        self.keys = keys;
        if problem.is_some() {
            self.status = problem;
        }
    }

    #[cfg(test)]
    pub fn search_query(&self) -> Option<&str> {
        self.search_input.as_ref().map(Input::value)
    }

    /// Resolve navigation within this command before returning to its caller.
    pub fn escape(&mut self) {
        if self.cancel_command()
            || self.cancel_hunk_search()
            || self.cancel_editor_diagnosis()
            || self.cancel_message_link()
            || self.cancel_branch_diff()
            || (self.mode == Mode::Grep && self.cancel_github_file())
        {
            return;
        }
        // Status leads to its Log, whatever the Log was reached through.
        if self.mode == Mode::Status && !self.status_escape_goes_back() {
            self.switch_mode();
        } else if self.has_show_reference_back() {
            self.reference_back();
        } else if self.mode == Mode::Show && self.has_log_view() {
            self.switch_mode();
        } else if self.history == History::Blame && self.has_blame_back() {
            self.blame_back();
        } else if self.has_reference_back() {
            self.reference_back();
        } else if self.close_command() {
            self.redraw = true;
        } else if self.exit_on_esc {
            self.quit = true;
        }
    }

    /// Completions for the colon prompt, and which one Tab inserted.
    pub fn prompt_completions(
        &self,
    ) -> Option<(Cow<'_, [crate::help::Completion]>, Option<usize>)> {
        let input = self.command_input.as_ref()?;
        Some(match &self.completing {
            Some((completions, index)) => (completions.into(), Some(*index)),
            None => (
                prompt_completions(input, &self.prompt_candidates, &self.views).into(),
                None,
            ),
        })
    }

    /// The usage of the command at the colon prompt, including one that Tab
    /// inserted, so cycling through commands shows each one's arguments.
    pub fn prompt_usage(&self) -> Vec<&'static str> {
        self.command_input
            .as_ref()
            .map_or_else(Vec::new, |input| crate::help::usage(input.value()))
    }

    /// Insert the next or previous completion. A sole completion is accepted
    /// outright, so the next Tab completes what follows it.
    pub fn complete(&mut self, forward: bool) {
        let Some(input) = &mut self.command_input else {
            return;
        };
        let (completions, previous) = match self.completing.take() {
            Some((completions, index)) => (completions, Some(index)),
            None => (
                prompt_completions(input, &self.prompt_candidates, &self.views),
                None,
            ),
        };
        let count = completions.len();
        if count == 0 {
            return;
        }
        let index = match (previous, forward) {
            (Some(index), true) => (index + 1) % count,
            (Some(index), false) => (index + count - 1) % count,
            (None, true) => 0,
            (None, false) => count - 1,
        };
        let (before, rest) = crate::input::split_at_cursor(input);
        let rest = if previous.is_none() {
            crate::help::after_completion_word(input.value(), before.len())
        } else {
            rest
        };
        let completed = completions[index].value.as_str();
        let completed = if rest.starts_with([' ', '\t', '\n']) {
            completed.strip_suffix(' ').unwrap_or(completed)
        } else {
            completed
        };
        *input = Input::new(format!("{completed}{rest}")).with_cursor(completed.chars().count());
        if count > 1 {
            self.completing = Some((completions, index));
        }
    }

    pub fn stop_completing(&mut self) {
        self.completing = None;
    }

    /// Accept a directory that Tab inserted, whose value already ends with
    /// the slash being typed, so that what it contains completes next.
    pub fn accept_directory(&mut self) -> bool {
        let accepted = self
            .completing
            .as_ref()
            .is_some_and(|(completions, index)| completions[*index].value.ends_with('/'));
        if accepted {
            self.completing = None;
        }
        accepted
    }

    /// Take candidates that are ready, looking up a hash being typed. While
    /// Tab cycles completions, the prompt shows one rather than typed text.
    pub fn poll_prompt_candidates(&mut self) -> bool {
        let Some(input) = &self.command_input else {
            return false;
        };
        let prefix = if self.completing.is_none() {
            let (value, rest) = crate::input::split_at_cursor(input);
            if crate::help::takes_comparison(value, rest) {
                self.prompt_candidates.load_comparisons();
            }
            crate::help::hash_prefix(value, rest)
        } else {
            None
        };
        self.prompt_candidates.poll(prefix.as_deref())
    }

    pub fn loading_prompt_candidates(&self) -> bool {
        self.command_input.is_some() && self.prompt_candidates.loading()
    }

    pub fn begin_command(&mut self) {
        self.completing = None;
        self.prompt_candidates.reload();
        self.command_input = Some(Input::default());
        self.history_index = self.histories.commands.entries.len();
        self.history_draft.reset();
    }

    pub fn submit_command(&mut self) {
        let Some(input) = self.command_input.take() else {
            return;
        };
        let value = crate::help::trim_command(input.value());
        if value.is_empty() {
            return;
        }
        if self.prompt_jumps_to_lines() && value.bytes().all(|b| b.is_ascii_digit()) {
            self.jump_to_line(value);
            return;
        }
        if matches!(value, "q" | "quit") {
            self.quit = true;
            return;
        }
        if value == "restart" {
            self.restart = true;
            self.quit = true;
            return;
        }
        self.histories.commands.record(value);
        match crate::prompt_help(value) {
            Some(Ok(text)) => {
                self.cancel_command();
                self.help_scroll = crate::ui::HelpScroll::default();
                self.help = Some(crate::ui::Help::Command(text));
                return;
            }
            Some(Err(error)) => return self.set_external_error(Some(error)),
            None => {}
        }
        let value = value.to_owned();
        let blame_date = self.blame_date.clone();
        // Loading may wait on the network or a large repository; keep the
        // current view responsive, and replace any command still loading.
        self.pending_command = Some(crate::git::BackgroundRead::start(move |cancel| {
            crate::prompt_command(&value, blame_date.as_deref(), cancel)
        }));
    }

    /// Whether a number at the colon prompt jumps to a source line.
    pub fn prompt_jumps_to_lines(&self) -> bool {
        self.mode == Mode::GithubFile || (self.mode == Mode::Log && self.history == History::Blame)
    }

    pub fn loading_command(&self) -> bool {
        self.pending_command.is_some()
    }

    pub fn cancel_command(&mut self) -> bool {
        self.pending_command.take().is_some()
    }

    /// Whether a prompt, menu, or help is taking input over the view.
    pub(crate) fn overlay_open(&self) -> bool {
        self.command_input.is_some()
            || self.search_input.is_some()
            || self.help.is_some()
            || self.view_menu.is_some()
            || self.show_link_menu.is_some()
            || self.item_menu.is_some()
    }

    /// Enter a loaded command, once no overlay is open: replacing the view
    /// would discard the overlay's input, and leave it open on the caller.
    pub fn poll_command(&mut self) -> bool {
        use std::sync::mpsc::TryRecvError;
        if self.overlay_open() {
            return false;
        }
        let Some(pending) = self.pending_command.take() else {
            return false;
        };
        let loaded = match pending.try_recv() {
            Ok(loaded) => loaded,
            Err(TryRecvError::Empty) => {
                self.pending_command = Some(pending);
                return false;
            }
            Err(TryRecvError::Disconnected) => Err("Could not load command".into()),
        };
        match loaded {
            Ok(target) => self.enter_command(target),
            Err(error) => self.set_external_error(Some(error)),
        }
        true
    }

    /// Show a command typed in this view in a view of its own.
    fn enter_command(&mut self, mut target: Box<App>) {
        self.suspend();
        self.hand_over(&mut target);
        let label = target.context.to_string();
        if let Some(status) = &mut target.status_view {
            status.enable_images(target.images.enabled);
        }
        target.rebuild_show_rows();
        let args = std::mem::take(&mut target.prompt_launch_args);
        std::mem::swap(self, &mut target);
        self.views.open_command(label, args, target);
        self.redraw = true;
    }

    /// Return from a command to the view it was typed in.
    fn close_command(&mut self) -> bool {
        let Some(mut previous) = self.views.close_command() else {
            return false;
        };
        self.hand_over(&mut previous);
        *self = *previous;
        true
    }

    fn jump_to_line(&mut self, value: &str) {
        match value.parse::<usize>() {
            Ok(line) if line > 0 => {
                if self.mode == Mode::GithubFile {
                    if let Some(view) = &mut self.github_file_view {
                        view.select_line(line);
                    }
                } else {
                    self.selected = crate::blame::line_index(line, self.commits.len());
                    self.blame_wrap.cursor = (self.selected, 0);
                    self.blame_wrap.reveal_search = false;
                    self.center_selection = true;
                }
                self.search_match = None;
                self.status = None;
            }
            _ => self.status = Some("Enter a positive line number".to_owned()),
        }
    }

    pub fn begin_search(&mut self, reverse: bool) {
        self.cancel_hunk_search();
        self.cancel_editor_diagnosis();
        self.cancel_message_link();
        self.search_input = Some(Input::default());
        self.history_index = self.histories.searches.entries.len();
        self.history_draft.reset();
        self.search_input_reverse = reverse;
        self.search_input_regex = false;
    }

    pub fn recall_input(&mut self, older: bool) {
        let end = if self.command_input.is_some() {
            self.histories.commands.entries.len()
        } else if self.search_input.is_some() {
            self.histories.searches.entries.len()
        } else {
            return;
        };
        let index = if older {
            self.history_index.saturating_sub(1)
        } else {
            (self.history_index + 1).min(end)
        };
        if index == self.history_index {
            return;
        }
        let leaving_draft = self.history_index == end;
        self.history_index = index;
        let recalled = (index < end).then_some(index);
        if let Some(input) = &mut self.command_input {
            if leaving_draft {
                self.history_draft.clone_from(input);
            }
            *input = match recalled {
                Some(index) => self.histories.commands.entries[index].as_str().into(),
                None => self.history_draft.clone(),
            };
        } else if let Some(input) = &mut self.search_input {
            if leaving_draft {
                self.history_draft.clone_from(input);
                self.history_draft_regex = self.search_input_regex;
            }
            (*input, self.search_input_regex) = match recalled {
                Some(index) => {
                    let entry = &self.histories.searches.entries[index];
                    (entry.pattern.as_str().into(), entry.regex)
                }
                None => (self.history_draft.clone(), self.history_draft_regex),
            };
        }
    }

    /// An invalid regex keeps the prompt open, where it shows the error.
    pub fn submit_search(&mut self) {
        let Some(input) = &self.search_input else {
            return;
        };
        let pattern = input.value().to_owned();
        if pattern.is_empty() {
            self.search_input = None;
            return;
        }
        let Ok(query) = crate::search::Query::compile(
            pattern,
            self.search_input_regex,
            crate::search::Case::Smart,
        ) else {
            return;
        };
        self.search_input = None;
        self.histories.searches.record(query.saved());
        self.search = Some(query);
        self.search_reverse = self.search_input_reverse;
        self.search_match = None;
        self.next_match(self.search_reverse);
    }
    pub fn repeat_search(&mut self, opposite: bool) {
        // Git already selected every hit, even for expressions the pager
        // cannot repeat outside Grep.
        if self.mode == Mode::Grep
            && self.history == History::Grep
            && !self.is_file_list()
            && self.search.is_none()
        {
            if let Some(view) = &mut self.grep_view {
                if view.find_row(None, opposite) {
                    self.search_match = Some((Mode::Grep, view.cursor));
                    self.status = None;
                }
            }
            return;
        }
        self.next_match(self.search_reverse ^ opposite);
    }
    pub fn next_match(&mut self, reverse: bool) {
        self.cancel_message_link();
        if self.mode == Mode::Show && self.search.is_some() {
            if self.pending_hunk_search.is_none() {
                let previous = self.search_match.filter(|(mode, _)| *mode == Mode::Show);
                let origin = previous
                    .and(self.show_search_location.clone())
                    .unwrap_or_else(|| {
                        self.show_location(previous.map_or(self.show_cursor, |(_, index)| index))
                    });
                self.pending_hunk_search = Some(HunkSearch {
                    reverse,
                    cached_scopes: false,
                    origin,
                    resume: None,
                });
            }
            let pending = self.pending_hunk_search.as_mut().unwrap();
            if pending.reverse != reverse {
                pending.reverse = reverse;
                pending.resume = None;
            }
            self.poll_hunk_search();
        } else {
            self.find_match(reverse);
        }
    }

    pub fn searching_hunks(&self) -> bool {
        self.pending_hunk_search.is_some()
    }

    pub(crate) fn cancel_hunk_search(&mut self) -> bool {
        let Some(search) = self.pending_hunk_search.take() else {
            return false;
        };
        if search.cached_scopes {
            self.update_search_scope_rows();
        }
        true
    }

    pub fn poll_hunk_search(&mut self) -> bool {
        let Some(mut search) = self.pending_hunk_search.take() else {
            return false;
        };
        if self.mode != Mode::Show {
            return search.cached_scopes && self.update_search_scope_rows();
        }
        let Some(query) = self.search.clone() else {
            return false;
        };
        // Resolving breadcrumbs spawns Git and parses sources, so a poll
        // stops after a few files or once its time runs out.
        const MAX_FILES_PER_POLL: usize = 16;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(30);
        // Breadcrumbs resolved during this poll by route and file, and
        // whether they are complete enough to cache.
        let mut resolved: HashMap<_, (HashMap<usize, String>, bool)> = HashMap::new();
        let outcome = {
            let lines = self.searchable_show_lines();
            let mut sources = HashMap::new();
            let find = |(route, source): &(Vec<Vec<u8>>, usize)| {
                lines
                    .iter()
                    .position(|line| line.route == *route && line.source == *source)
            };
            let start = find(&search.origin).unwrap_or(0);
            let resume = search.resume.as_ref().and_then(find);
            let mut outcome = None;
            for index in crate::pager::search_order(lines.len(), start, search.reverse)
                .skip_while(|&index| resume.is_some_and(|resume| index != resume))
            {
                let line = &lines[index];
                if query.is_patch() {
                    let text = crate::ansi::plain(line.text);
                    if line
                        .file
                        .and_then(|file| file.change_offset(line.source, &text))
                        .is_some_and(|offset| query.matches(&text[offset..]))
                    {
                        outcome = Some((line.route.clone(), line.source, true));
                        break;
                    }
                    continue;
                }
                let mut text = line.text;
                if let Some((file, _)) = line.unresolved_file.filter(|&(_, path)| {
                    crate::hunk_scopes::supports(path)
                        && crate::ansi::plain(line.text).starts_with("@@")
                }) {
                    let key = (line.route.clone(), file);
                    if !resolved.contains_key(&key) {
                        if resolved.len() == MAX_FILES_PER_POLL
                            || (!resolved.is_empty() && std::time::Instant::now() >= deadline)
                        {
                            // Continue from this header next time.
                            outcome = Some((line.route.clone(), line.source, false));
                            break;
                        }
                        let app = self.nested(&line.route);
                        let (show_lines, repository) =
                            sources.entry(line.route.clone()).or_insert_with(|| {
                                (
                                    app.show_text.lines().collect::<Vec<_>>(),
                                    app.scope_repository(),
                                )
                            });
                        // The breadcrumb prefilter only knows how to reject
                        // files using words from a literal query.
                        let scopes =
                            app.file_scopes(show_lines, repository.as_ref(), file, query.literal());
                        resolved.insert(key.clone(), scopes);
                    }
                    let row = line.source - self.nested(&line.route).show_files[file].start;
                    if let Some(header) = resolved[&key].0.get(&row) {
                        text = header;
                    }
                }
                if query.matches(&crate::ansi::plain(text)) {
                    outcome = Some((line.route.clone(), line.source, true));
                    break;
                }
            }
            outcome
        };
        for ((route, file), (scopes, complete)) in resolved {
            // Breadcrumbs skipped for not matching are left for drawing.
            if complete {
                self.nested_mut(&route).hunk_scopes.insert(file, scopes);
                search.cached_scopes = true;
            }
        }
        if let Some((route, source, false)) = outcome {
            search.resume = Some((route, source));
            self.pending_hunk_search = Some(search);
            return false;
        }
        if search.cached_scopes {
            self.update_search_scope_rows();
        }
        if let Some((route, source, _)) = outcome {
            if let Some(visible) = self.reveal_show_location(&route, source) {
                self.show_cursor = visible;
                self.search_match = Some((Mode::Show, visible));
                self.show_search_location = Some((route, source));
                self.show_scroll = Some(ShowScroll::Search);
            }
            self.status = None;
        } else {
            self.status = Some(format!("Pattern not found: {query}"));
        }
        true
    }

    fn find_match(&mut self, reverse: bool) {
        let Some(query) = self.search.clone() else {
            return;
        };
        match self.mode {
            Mode::Status => {}
            Mode::Grep | Mode::RangeDiff | Mode::GithubFile => {
                let mode = self.mode;
                if let Some(view) = self.pager_view() {
                    if view.find(&query, reverse) {
                        self.search_match = Some((mode, view.cursor()));
                        self.status = None;
                        return;
                    }
                }
            }
            Mode::Log => {
                let in_columns = self.log_date_column().is_some();
                let start = self
                    .search_match
                    .filter(|(mode, _)| *mode == Mode::Log)
                    .map_or(self.selected, |(_, index)| index);
                for i in crate::pager::search_order(self.commits.len(), start, reverse) {
                    let c = &self.commits[i];
                    if self.log_folds.filter_hidden(i, c) {
                        continue;
                    }
                    if self
                        .log_format
                        .matches(c, self.fixup_label(i).as_ref(), &query, in_columns)
                    {
                        self.log_folds.reveal(i, &self.commits);
                        self.selected = i;
                        self.search_match = Some((Mode::Log, i));
                        self.blame_wrap.reveal_search = self.history == History::Blame;
                        self.status = None;
                        return;
                    }
                }
            }
            Mode::Show => unreachable!("Show searches resolve breadcrumbs"),
        }
        self.status = Some(format!("Pattern not found: {query}"));
    }
}

/// Completions for the colon prompt, led by `restart` once a newly
/// installed glog can be restarted into.
fn prompt_completions(
    input: &Input,
    candidates: &crate::prompt_operands::Candidates,
    views: &crate::views::Session,
) -> Vec<crate::help::Completion> {
    let (value, rest) = crate::input::split_at_cursor(input);
    let mut completions = crate::help::completions(value, rest, candidates);
    if let Some(version) = &views.installed {
        if rest.trim().is_empty() && "restart".starts_with(value.trim_start()) {
            completions.insert(
                0,
                crate::help::Completion {
                    value: "restart".into(),
                    label: "restart".into(),
                    summary: format!("Reopen this view in glog {version}").into(),
                },
            );
        }
    }
    completions
}

/// A confirmed link to GitHub's comparison of two revisions of `repository`,
/// given as `OWNER/REPO`.
fn github_comparison(repository: &str, old: &str, new: &str) -> crate::commit_links::Target {
    let encode_revision = |revision: &str| {
        use std::fmt::Write;
        let mut encoded = String::with_capacity(revision.len());
        for byte in revision.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
                encoded.push(char::from(byte));
            } else {
                write!(encoded, "%{byte:02X}").expect("writing to a string succeeds");
            }
        }
        encoded
    };
    let short = |revision: &str| {
        let hash =
            matches!(revision.len(), 40 | 64) && revision.bytes().all(|b| b.is_ascii_hexdigit());
        revision[..if hash { 7 } else { revision.len() }].to_owned()
    };
    crate::commit_links::Target::Browse {
        label: format!(
            "Compare {repository} {}...{} on GitHub",
            short(old),
            short(new)
        ),
        url: format!(
            "https://github.com/{repository}/compare/{}...{}",
            encode_revision(old),
            encode_revision(new)
        ),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn copy_names_include_refs_named_like_git_decorations() {
        use crate::git::{
            self,
            tests::{git_command, succeed},
        };
        let directory = tempfile::tempdir().unwrap();
        for args in [
            &["init"][..],
            &["commit", "--allow-empty", "-m", "initial"],
            &["branch", "grafted"],
            &["tag", "replaced"],
        ] {
            succeed(git_command(args).current_dir(directory.path()));
        }
        let repository = git::Repository::checked_out(directory.path().to_owned());
        let log = git::load_log_at(&["HEAD".into()], Some(&repository)).unwrap();
        let commit = log
            .commits
            .iter()
            .find(|commit| commit.kind == git::CommitKind::Revision)
            .unwrap();
        let names = super::copied_names(commit, std::iter::empty(), Some(&repository));
        for name in ["grafted", "replaced"] {
            assert!(names.iter().any(|(label, _)| label == name), "{names:?}");
        }
    }

    #[test]
    fn github_comparison_encodes_revision_names() {
        use crate::commit_links::Target;

        assert_eq!(
            super::github_comparison("owner/dep", "release#1", "release#2"),
            Target::Browse {
                label: "Compare owner/dep release#1...release#2 on GitHub".into(),
                url: "https://github.com/owner/dep/compare/release%231...release%232".into(),
            }
        );
    }

    #[test]
    fn a_copy_requested_before_switching_views_is_not_left_behind() {
        let mut app = super::App::new(Vec::new());
        let mut next = super::App::new(Vec::new());
        app.pending_copy = Some("hash".into());
        app.hand_over(&mut next);
        assert_eq!(app.pending_copy, None);
        assert_eq!(next.pending_copy.as_deref(), Some("hash"));
    }

    #[test]
    fn activity_follows_pending_requests_through_cancel_failure_and_view_changes() {
        use super::*;
        use std::sync::mpsc;
        let mut app = App::new(Vec::new());
        app.history = History::GithubSearch;
        app.mode = Mode::Grep;
        let now = Instant::now();
        for failure in [false, true] {
            let (sender, receiver) = mpsc::channel();
            app.pending_github_file = Some(crate::github_search::Pending { receiver });
            assert!(!app.poll_activity(now));
            assert!(app.poll_activity(now + Duration::from_millis(200)));
            assert!(app
                .activity
                .text()
                .unwrap()
                .contains("Loading GitHub file…"));
            if failure {
                sender.send(Err("fixture request denied".into())).unwrap();
                assert!(app.poll_github_file());
                assert_eq!(app.status.as_deref(), Some("fixture request denied"));
            } else {
                assert!(app.cancel_github_file());
            }
            assert!(app.poll_activity(now + Duration::from_secs(1)));
            assert!(app.activity.text().is_none());
        }
        let (_sender, receiver) = mpsc::channel();
        app.pending_github_file = Some(crate::github_search::Pending { receiver });
        app.poll_activity(now);
        app.poll_activity(now + Duration::from_millis(200));
        let mut other = App::new(Vec::new());
        other
            .views
            .saved
            .insert(crate::views::View::Original, Box::new(app));
        other.poll_activity(now + Duration::from_secs(1));
        assert!(
            other.activity.text().is_none(),
            "a saved view must not make the current view busy"
        );
    }

    use super::*;
    use std::fmt::Write;

    fn commit(subject: &str) -> Commit {
        Commit {
            kind: CommitKind::Revision,
            annotation: None,
            parents: Vec::new(),
            diff_args: Vec::new(),
            hash: subject.repeat(40).chars().take(40).collect(),
            short_hash: subject.to_owned(),
            decorations: Default::default(),
            author: String::new(),
            author_email: String::new(),
            author_date: String::new(),
            collaborators: crate::git::Collaborators::default(),
            subject: subject.to_owned(),
            graph: vec!["* ".to_owned()],
            traversal: crate::git::Traversal::default(),
            graph_node: '*',
            forks: Vec::new(),
        }
    }

    /// A root that is the base of a side branch and its checked-out sibling.
    fn interchange_repository() -> (
        crate::git::tests::TestDirectory,
        crate::git::tests::CurrentDirGuard,
        String,
    ) {
        use crate::git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        git(&["commit", "--allow-empty", "-qm", "root"]);
        let root = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-qb", "side"]);
        git(&["commit", "--allow-empty", "-qm", "side tip"]);
        git(&["checkout", "-q", "main"]);
        git(&["commit", "--allow-empty", "-qm", "tip"]);
        (directory, cwd, root)
    }

    #[test]
    fn show_reads_no_interchanges() {
        let (_directory, _cwd, root) = interchange_repository();
        // A single commit has no graph to mark.
        let show = crate::git::load_show_app(std::slice::from_ref(&root)).unwrap();
        assert!(show.pending_interchanges.is_none());
    }

    #[test]
    fn refreshes_keep_interchanges_until_a_branch_moves() {
        let (_directory, _cwd, root) = interchange_repository();
        let node = |app: &App| {
            let commit = app
                .commits
                .iter()
                .find(|commit| commit.hash == root)
                .unwrap();
            (commit.graph_node, commit.graph.last().unwrap().clone())
        };
        let mut app = App::new(git::load_log_at(&[], None).unwrap());
        app.settle_log();
        let marked = node(&app);
        assert_eq!(marked.0, '@');
        let read = app.interchanges.clone().unwrap();

        // Refreshing keeps the markers, and reuses the read while no tip moves.
        app.replace_commits(git::load_log_at(&[], None).unwrap());
        assert_eq!(node(&app), marked);
        app.settle_log();
        assert_eq!(node(&app), marked);
        assert!(std::sync::Arc::ptr_eq(
            &read,
            app.interchanges.as_ref().unwrap()
        ));

        // A branch at the base exposes it, so its provisional marker reverts.
        crate::git::tests::git(&["branch", "-f", "side", &root]);
        let unmarked = node(&App::new(git::load_log_at(&[], None).unwrap()));
        app.replace_commits(git::load_log_at(&[], None).unwrap());
        assert_eq!(node(&app), marked);
        app.settle_log();
        assert_eq!(node(&app), unmarked);
        assert_eq!(unmarked.0, '.');
    }

    #[test]
    fn github_commit_links_keep_line_sides_and_renamed_paths() {
        let mut app = App::new(vec![commit("a")]);
        app.github_repository = Some(Some("https://github.com/owner/repo".into()));
        let base = format!("https://github.com/owner/repo/commit/{}", "a".repeat(40));
        let renamed = "#diff-b335630551682c19a781afebcf4d07bf978fb1f8ac04c6bf87428ed5106870f5";
        let deleted = "#diff-ae4f60a2c989c229789920130b7d0489c9477f2a59d7ed86efcf3156247b888d";
        app.mode = Mode::Show;
        app.show_text = "commit message\ndiff --git a/old.md b/README.md\nrename from old.md\nrename to README.md\n--- a/old.md\n+++ b/README.md\n@@ -10,2 +10,2 @@\n context\n-old\n+new\ndiff --git a/gone.rs b/gone.rs\ndeleted file mode 100644\n--- a/gone.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-gone\n".into();
        app.ensure_show_rows();
        for (text, anchor, suffix) in [
            ("commit message", "", ""),
            ("+++ b/README.md", renamed, ""),
            ("@@ -10,2 +10,2 @@", renamed, ""),
            (" context", renamed, "R10"),
            ("-old", renamed, "L11"),
            ("+new", renamed, "R11"),
            ("+++ /dev/null", deleted, ""),
            ("-gone", deleted, "L1"),
        ] {
            app.show_cursor = app
                .show_rows
                .iter()
                .position(|row| row.text == text)
                .unwrap();
            assert_eq!(
                app.github_commit_url().unwrap(),
                format!("{base}{anchor}{suffix}"),
                "{text}"
            );
        }
        app.toggle_show_stat();
        assert_eq!(app.github_commit_url().unwrap(), format!("{base}{deleted}"));
        app.mode = Mode::Log;
        assert_eq!(app.github_commit_url().unwrap(), base);
    }

    #[test]
    fn github_links_in_expanded_submodules_stay_on_the_enclosing_commit() {
        let mut child = App::new(Vec::new());
        child.show_text = "diff --git a/inner.rs b/inner.rs\n--- a/inner.rs\n+++ b/inner.rs\n@@ -1 +1 @@\n-before\n+after\n".into();
        child.ensure_show_rows();
        let mut app = App::new(vec![commit("a")]);
        app.github_repository = Some(Some("https://github.com/owner/repo".into()));
        app.mode = Mode::Show;
        app.show_text = format!(
            "diff --git a/module b/module\nindex {}..{} 160000\n",
            "1".repeat(40),
            "2".repeat(40)
        );
        app.ensure_show_rows();
        app.submodules.insert(b"module".to_vec(), Box::new(child));
        app.expanded_folds.insert(b"module".to_vec());
        app.rebuild_show_rows();
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.text.contains("+after"))
            .unwrap();
        assert_eq!(app.github_commit_url().unwrap(), format!("https://github.com/owner/repo/commit/{}#diff-120970d812836f19888625587a4606a5ad23cef31c8684e601771552548fc6b9", "a".repeat(40)));
    }

    #[test]
    fn github_commit_shortcut_reports_unavailable_pages_without_opening_a_browser() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new(vec![commit("a")]);
        app.github_repository = Some(None);
        crate::input::handle(
            Event::Key(KeyEvent::new(KeyCode::Char('O'), KeyModifiers::SHIFT)),
            &mut app,
        );
        assert_eq!(
            app.status.as_deref(),
            Some("No GitHub repository found in Git remotes")
        );
        app.commits[0].kind = CommitKind::Unstaged;
        assert_eq!(
            app.github_commit_url().unwrap_err(),
            "These changes have no GitHub commit page"
        );
        assert!(app.browser_results.is_empty());
    }

    #[test]
    fn selection_is_bounded() {
        let mut app = App::new(vec![commit("a"), commit("b")]);
        app.move_by(-1, 1);
        assert_eq!(app.selected, 0);
        app.move_by(2, 20);
        assert_eq!(app.selected, 1);
    }

    #[test]
    fn folding_inside_a_merged_branch_selects_the_innermost_merge() {
        let row = |name: &str, parents: &[&str]| {
            let mut row = commit(name);
            row.hash = name.into();
            row.parents = parents.iter().map(|hash| (*hash).into()).collect();
            row.decorations.clear();
            row
        };
        let mut app = App::new(vec![
            row("outer", &["main2", "topic2"]),
            row("topic2", &["inner"]),
            row("inner", &["topic1", "side2"]),
            row("side2", &["side1"]),
            row("side1", &["topic1"]),
            row("topic1", &["base"]),
            row("main2", &["main1"]),
            row("main1", &["base"]),
            row("base", &[]),
        ]);
        app.refresh_log_folds();
        app.selected = 4;
        app.apply_log_action(LogAction::Fold);
        assert_eq!(app.selected, 2);
        assert!(!app.log_folds.visible(3));
        assert!(!app.log_folds.visible(4));
        assert!(app.log_folds.visible(1));
        assert!(app.log_folds.visible(5));
        app.apply_log_action(LogAction::Fold);
        assert!((0..app.commits.len()).all(|index| app.log_folds.visible(index)));
        // The inner merge's mainline still belongs to the outer side branch.
        app.selected = 5;
        app.apply_log_action(LogAction::Fold);
        assert_eq!(app.selected, 0);
        assert!((1..=5).all(|index| !app.log_folds.visible(index)));
        assert!((6..=8).all(|index| app.log_folds.visible(index)));
        app.apply_log_action(LogAction::Fold);
        app.status = Some("Keep this message".into());
        for selected in [7, 8] {
            app.selected = selected;
            app.apply_log_action(LogAction::Fold);
            assert_eq!(app.selected, selected);
            assert_eq!(app.status.as_deref(), Some("Keep this message"));
            assert!((0..app.commits.len()).all(|index| app.log_folds.visible(index)));
        }
    }

    #[test]
    fn folding_a_commit_that_is_not_a_merge_keeps_the_status() {
        let mut app = App::new(vec![commit("a"), commit("b")]);
        app.status = Some("could not read ancestry for merge folding".to_owned());
        app.toggle_log_merge();
        assert_eq!(
            app.status.as_deref(),
            Some("could not read ancestry for merge folding")
        );
    }

    #[test]
    fn log_search_wraps() {
        let mut app = App::new(vec![commit("first"), commit("needle"), commit("last")]);
        app.selected = 2;
        app.search = Some("needle".into());
        app.next_match(false);
        assert_eq!(app.selected, 1);
        assert_eq!(app.search_match, Some((Mode::Log, 1)));
    }

    #[test]
    fn log_search_matches_full_and_partial_hashes_independently_of_display() {
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let mut target = commit("target");
        target.hash = hash.to_owned();
        target.short_hash = hash[..7].to_owned();
        for format in ["%h %s", "%s"] {
            for query in [hash.to_owned(), hash[..12].to_owned()] {
                for reverse in [false, true] {
                    let mut app = App::new(vec![commit("first"), target.clone(), commit("last")]);
                    app.log_format = crate::log_format::LogFormat::parse(format).unwrap();
                    app.selected = if reverse { 0 } else { 2 };
                    app.begin_search(reverse);
                    app.search_input = Some(query.clone().into());
                    app.submit_search();
                    assert_eq!(
                        app.selected, 1,
                        "format={format}, query={query}, reverse={reverse}"
                    );
                    assert_eq!(app.search_match, Some((Mode::Log, 1)));
                    assert_eq!(app.status, None);
                }
            }
        }
        // The short hash stands for the full one, so it is marked whole.
        let mut app = App::new(vec![commit("first"), target]);
        app.log_format = crate::log_format::LogFormat::parse("%h %s").unwrap();
        app.search_input = Some(hash.into());
        app.submit_search();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 6)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let y = app.log_row_origin
            + app
                .visible_log_rows
                .iter()
                .position(|index| *index == Some(1))
                .unwrap() as u16;
        let marked: String = (0..40)
            .map(|x| &buffer[(x, y)])
            .filter(|cell| cell.bg == ratatui::style::Color::Yellow)
            .map(|cell| cell.symbol())
            .collect();
        assert_eq!(marked, &hash[..7]);
    }

    #[test]
    fn adjacent_selection_stops_at_history_boundaries() {
        let mut app = App::new(vec![commit("newer"), commit("older")]);
        assert!(!app.move_selection(-1));
        assert!(app.move_selection(1));
        assert_eq!(app.selected, 1);
        assert!(!app.move_selection(1));
        assert!(app.move_selection(-1));
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn refresh_preserves_selected_commit_identity() {
        let mut app = App::new(vec![commit("head"), commit("selected")]);
        app.selected = 1;

        app.replace_commits(vec![commit("new-head"), commit("head"), commit("selected")]);

        assert_eq!(app.selected, 2);
        assert_eq!(app.commits[app.selected].subject, "selected");
    }

    #[test]
    fn watch_refresh_keeps_log_viewport_and_follows_the_selected_commit() {
        use ratatui::{backend::TestBackend, Terminal};

        let commits: Vec<_> = (0..12).map(|i| commit(&format!("commit {i}"))).collect();
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        // This is the same refresh entry point used by the watch event loop.
        let mut refresh = |selected: usize, offset: usize, refreshed: Vec<Commit>| {
            let mut app = App::new(commits.clone());
            app.watch = true;
            app.selected = selected;
            app.log_offset = offset;
            terminal
                .draw(|frame| crate::ui::draw(frame, &mut app))
                .unwrap();
            let selected_hash = app.commits[app.selected].hash.clone();
            app.replace_commits(refreshed);
            terminal
                .draw(|frame| crate::ui::draw(frame, &mut app))
                .unwrap();
            (app, selected_hash)
        };
        let prepended = [vec![commit("new head")], commits.clone()].concat();

        // At the top, new commits appear instead of hiding above the viewport.
        let (app, hash) = refresh(1, 0, prepended.clone());
        assert_eq!(app.commits[app.selected].hash, hash);
        assert_eq!(app.log_offset, 0);
        assert_eq!(app.visible_log_rows[0], Some(0));

        // Scrolled into history, the viewport also stays, so the refresh shows.
        let (app, hash) = refresh(5, 4, prepended.clone());
        assert_eq!(app.commits[app.selected].hash, hash);
        assert_eq!(app.log_offset, 4);

        // The viewport scrolls only as far as needed to keep the selection visible.
        let (app, _) = refresh(11, 0, commits.clone());
        let height = 12 - app.log_offset;
        let (app, hash) = refresh(height - 1, 0, prepended);
        assert_eq!(app.commits[app.selected].hash, hash);
        assert_eq!(app.log_offset, 1);

        // A vanished selection keeps the viewport instead of jumping to the top.
        let (app, _) = refresh(
            5,
            4,
            commits[..5].iter().chain(&commits[6..]).cloned().collect(),
        );
        assert_eq!(app.log_offset, 4);
    }

    #[test]
    fn watch_refresh_preserves_historical_show_viewport() {
        use ratatui::{backend::TestBackend, Terminal};

        let selected = commit("selected");
        let mut app = App::new(vec![selected.clone()]);
        app.watch = true;
        let mut patch = String::new();
        for i in 0..30 {
            writeln!(patch, "line {i}").unwrap();
        }
        app.insert_cache(selected.hash.clone(), patch);
        app.switch_mode();
        app.show_cursor = 10;
        app.show_offset = 8;
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let before = terminal.backend().buffer().clone();

        app.replace_commits(vec![commit("new head"), selected.clone()]);
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();

        assert_eq!(app.commits[app.selected].hash, selected.hash);
        assert_eq!(app.show_cursor, 10);
        assert_eq!(
            terminal.backend().buffer(),
            &before,
            "refresh must preserve the viewport of an unchanged historical patch"
        );
    }

    #[test]
    fn watch_refresh_clears_show_when_the_selected_entry_disappears() {
        use ratatui::{backend::TestBackend, Terminal};

        let selected = commit("selected");
        let mut app = App::new(vec![selected.clone()]);
        app.watch = true;
        app.insert_cache(selected.hash, "old patch".to_owned());
        app.switch_mode();
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        app.replace_commits(Vec::new());
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert_eq!(app.show_rows.len(), 1);
        assert_eq!(
            app.show_rows[0].text,
            "No commits matched the supplied arguments."
        );
        assert_eq!(app.show_cursor, 0);
        assert_eq!(app.show_offset, 0);
    }

    #[test]
    fn non_utf8_show_paths_keep_independent_summary_folds() {
        // Git's quoted output also works on filesystems that cannot create
        // these names. The third name contains a literal backslash.
        let paths = [r"deps-\377.txt", r"deps-\376.txt", r"deps-\\377.txt"];
        let mut text = String::new();
        for (index, path) in paths.iter().enumerate() {
            writeln!(
                text,
                "diff --git \"a/{path}\" \"b/{path}\"\n--- \"a/{path}\"\n+++ \"b/{path}\"\n@@ -1 +1 @@\n-old\n+new-{index}"
            )
            .unwrap();
        }
        let mut app = App::new(Vec::new());
        app.show_stat = true;
        app.show_text = text.clone();
        app.ensure_show_rows();
        assert_eq!(app.show_rows.iter().filter(|row| row.folded).count(), 3);
        assert!(!app
            .show_rows
            .iter()
            .any(|row| row.text.contains("changed file")));
        for index in 0..paths.len() {
            app.show_cursor = app
                .show_rows
                .iter()
                .position(|row| row.file == Some(index) && row.folded)
                .unwrap();
            app.toggle_show_file();
            for other in 0..paths.len() {
                assert_eq!(
                    app.show_rows
                        .iter()
                        .any(|row| row.text == format!("+new-{other}")),
                    other == index,
                    "expanded={index}, other={other}"
                );
            }
            app.toggle_show_file();
            assert_eq!(app.show_rows.iter().filter(|row| row.folded).count(), 3);
        }
    }

    #[test]
    fn stat_summaries_expand_collapse_and_search_regular_files() {
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_stat = true;
        app.show_text = "commit message\ndiff --git a/one.rs b/one.rs\n--- a/one.rs\n+++ b/one.rs\n-old\n+needle\ndiff --git a/two.rs b/two.rs\n--- a/two.rs\n+++ b/two.rs\n-other\n+replacement\n".to_owned();
        app.ensure_show_rows();
        assert_eq!(app.show_rows.len(), 4);
        let total = " 2 files changed, 2 insertions(+), 2 deletions(-)";
        assert_eq!(app.show_rows.last().unwrap().text, total);
        assert_eq!(app.show_rows[0].text, "commit message");
        assert_eq!(app.show_rows[1].text, "▶ one.rs | +1 −1");
        app.show_cursor = 1;
        app.toggle_show_file();
        assert!(app.show_rows[1].summary);
        assert!(!app.show_rows[1].folded);
        assert!(app.show_rows.iter().any(|row| row.text == "+needle"));
        assert_eq!(app.show_rows.last().unwrap().text, total);
        app.toggle_show_file();
        assert_eq!(app.show_rows.len(), 4);
        assert_eq!(app.show_rows.last().unwrap().text, total);
        app.search = Some("needle".into());
        app.next_match(false);
        assert_eq!(app.show_rows[app.show_cursor].text, "+needle");
        assert!(app
            .show_rows
            .iter()
            .any(|row| row.folded && row.text.contains("two.rs")));
    }

    #[test]
    fn hiding_a_submodule_counts_its_files_as_hidden() {
        use crate::file_filters::Category;
        let mut child = App::new(Vec::new());
        child.show_text = "diff --git a/inner.rs b/inner.rs\n--- a/inner.rs\n+++ b/inner.rs\n@@ -1 +1 @@\n-old\n+inner\n".into();
        child.ensure_show_rows();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = format!(
            "diff --git a/root.rs b/root.rs\n--- a/root.rs\n+++ b/root.rs\n@@ -1 +1 @@\n-old\n+root\ndiff --git a/module b/module\nindex {}..{} 160000\n",
            "1".repeat(40),
            "2".repeat(40)
        );
        app.ensure_show_rows();
        app.submodules.insert(b"module".to_vec(), Box::new(child));
        app.rebuild_show_rows();
        app.toggle_file_filter(Some(Category::Directory(b"module/".to_vec())));
        assert_eq!(
            app.file_filter_counts()[&Category::Extension(b"rs".to_vec())],
            2
        );
        assert_eq!(app.hidden_file_count(), 2);
    }

    #[test]
    fn hiding_a_submodule_entry_keeps_extensionless_files() {
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_stat = true;
        app.show_text = format!(
            "diff --git a/Makefile b/Makefile\n--- a/Makefile\n+++ b/Makefile\n@@ -1 +1 @@\n-old\n+new\ndiff --git a/module b/module\nindex {}..{} 160000\n",
            "1".repeat(40),
            "2".repeat(40)
        );
        app.ensure_show_rows();
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.summary && row.text.contains("module"))
            .unwrap();
        app.hide_selected_file_category();
        assert_eq!(app.hidden_file_count(), 1);
        assert!(app
            .show_rows
            .iter()
            .any(|row| row.summary && row.text.contains("Makefile")));
        assert!(!app
            .show_rows
            .iter()
            .any(|row| row.summary && row.text.contains("module")));
    }

    #[test]
    fn hiding_extensionless_files_keeps_submodules() {
        use crate::file_filters::Category;

        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_stat = true;
        app.show_text = format!(
            "diff --git a/Makefile b/Makefile\n--- a/Makefile\n+++ b/Makefile\n@@ -1 +1 @@\n-old\n+new\ndiff --git a/module b/module\nindex {}..{} 160000\n",
            "1".repeat(40),
            "2".repeat(40)
        );
        app.ensure_show_rows();
        assert_eq!(
            app.file_filter_counts()[&Category::Extension(Vec::new())],
            1
        );
        app.toggle_file_filter(Some(Category::Extension(Vec::new())));
        assert_eq!(app.hidden_file_count(), 1);
        assert!(app
            .show_rows
            .iter()
            .any(|row| row.summary && row.text.contains("module")));
    }

    #[test]
    fn single_file_summary_folders_can_be_selected_and_hidden() {
        use crate::{file_filters::Category, summary_paths::Target};

        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_stat = true;
        for path in [
            ".internal/util.sh",
            "bin/chopi.sh",
            "test/nested/integration.sh",
        ] {
            app.show_text.push_str(&format!(
                "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -0,0 +1 @@\n+added\n"
            ));
        }
        app.ensure_show_rows();
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.summary && row.text.contains("test/nested/integration.sh"))
            .unwrap();
        let path = app.show_rows[app.show_cursor].path.as_ref().unwrap();
        assert_eq!(
            path.components,
            vec![
                ("test/".into(), Target::Directory(b"test/".to_vec())),
                (
                    "nested/".into(),
                    Target::Directory(b"test/nested/".to_vec())
                ),
                ("integration.sh".into(), Target::File),
            ]
        );
        app.move_summary_path(false);
        app.move_summary_path(false);
        app.hide_selected_file_category();
        assert!(app
            .file_filters
            .hides_category(&Category::Directory(b"test/".to_vec())));
        assert_eq!(app.hidden_file_count(), 1);
        assert_eq!(app.show_rows.iter().filter(|row| row.summary).count(), 2);
        assert!(app
            .show_rows
            .iter()
            .any(|row| row.text.contains("bin/chopi.sh")));
        assert_eq!(
            app.show_rows.last().unwrap().text,
            " 2 files changed, 2 insertions(+) (filtered)"
        );
    }

    #[test]
    fn compact_folder_actions_stay_in_their_submodule_repository() {
        use crate::{file_filters::Category, summary_paths::Target};
        let mut child = App::new(Vec::new());
        child.show_stat = true;
        for path in ["test/a.go", "test/b.go"] {
            child.show_text.push_str(&format!(
                "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -0,0 +1 @@\n+child\n"
            ));
        }
        child.ensure_show_rows();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_stat = true;
        app.show_text = format!(
            "diff --git a/test/root.go b/test/root.go\n--- a/test/root.go\n+++ b/test/root.go\n@@ -0,0 +1 @@\n+root\ndiff --git a/module b/module\nindex {}..{} 160000\n",
            "1".repeat(40), "2".repeat(40)
        );
        app.ensure_show_rows();
        app.submodules.insert(b"module".to_vec(), Box::new(child));
        app.expanded_folds.insert(b"module".to_vec());
        app.rebuild_show_rows();
        let select_child = |app: &mut App| {
            app.show_cursor = app
                .show_rows
                .iter()
                .position(|row| row.summary && row.text.contains("test/a.go"))
                .unwrap();
        };
        select_child(&mut app);
        app.move_summary_path(false);
        app.hide_selected_file_category();
        assert!(app
            .file_filters
            .hides_category(&Category::Directory(b"module/test/".to_vec())));
        assert_eq!(app.hidden_file_count(), 2);
        assert_eq!(
            app.file_filter_counts()[&Category::Directory(b"module/test/".to_vec())],
            2
        );
        assert!(app
            .show_rows
            .iter()
            .any(|row| row.text.contains("test/root.go")));
        assert!(!app
            .show_rows
            .iter()
            .any(|row| row.text.contains("test/a.go")));
        app.toggle_file_filter(None);
        select_child(&mut app);
        app.activate_summary_path(app.show_cursor, Target::Directory(b"module/test/".to_vec()));
        assert_eq!(
            app.show_rows[app.show_cursor].text,
            "  ▶ test/ (2 files) | +2 −0"
        );
        app.toggle_show_file();
        assert!(app
            .show_rows
            .iter()
            .any(|row| row.text.contains("test/a.go")));
        assert!(app
            .show_rows
            .iter()
            .any(|row| row.text.contains("test/b.go")));
    }

    #[test]
    fn compact_folders_keep_stash_layers_separate_and_count_each_path_once() {
        use crate::{diff::StashLayer, summary_paths::Target};
        let mut app = App::new(Vec::new());
        app.show_stat = true;
        for layer in [StashLayer::Staged, StashLayer::Unstaged] {
            app.show_text.push_str(&format!("{}\n", layer.marker()));
            for path in ["test/a.go", "test/b.go"] {
                app.show_text.push_str(&format!(
                    "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -0,0 +1 @@\n+added\n"
                ));
            }
        }
        app.ensure_show_rows();
        app.show_cursor = app
            .show_rows
            .iter()
            .rposition(|row| row.summary && row.text.contains("test/a.go"))
            .unwrap();
        app.activate_summary_path(app.show_cursor, Target::Directory(b"test/".to_vec()));
        assert_eq!(app.show_rows.iter().filter(|row| row.summary).count(), 3);
        assert_eq!(
            app.show_files[app.show_rows[app.show_cursor].file.unwrap()].stash_layer,
            Some(StashLayer::Unstaged)
        );
        assert_eq!(
            app.show_rows.last().unwrap().text,
            " 2 files changed, 4 insertions(+)"
        );
        app.hide_selected_file_category();
        assert_eq!(app.hidden_file_count(), 2);
        assert_eq!(
            app.show_rows[app.show_rows.len() - 2].text,
            " 0 files changed, 0 insertions(+), 0 deletions(-) (filtered)"
        );
        assert!(app
            .show_rows
            .last()
            .unwrap()
            .text
            .starts_with("All files hidden."));
    }

    #[test]
    fn clicking_a_folded_file_focuses_it_before_expanding() {
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_stat = true;
        app.show_text = "metadata\ndiff --git a/new.txt b/new.txt\nnew file mode 100644\n--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+added\n".into();
        app.ensure_show_rows();
        let folded = app.show_rows.iter().position(|row| row.folded).unwrap();
        app.click_show_row(folded);
        assert_eq!(app.show_cursor, folded);
        assert!(app.show_rows[folded].folded);
        assert!(!app.show_rows.iter().any(|row| row.text == "+added"));
        app.click_show_row(folded);
        assert!(app.show_rows.iter().any(|row| row.text == "+added"));
    }

    #[test]
    fn compact_summary_folders_preserve_totals_and_filter_directory_boundaries() {
        use crate::{file_filters::Category, summary_paths::Target};
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_stat = true;
        for (path, count) in [
            (".internal/a.sh", 1),
            (".internal/proxy/main.go", 2),
            (".internal/proxy/supervise.rs", 3),
            ("test/a.sh", 4),
            ("test/sub/b.sh", 5),
            ("testing/c.sh", 6),
        ] {
            app.show_text.push_str(&format!(
                "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -0,0 +1,{count} @@\n{}",
                (0..count).map(|n| format!("+added_{path}_{n}\n")).collect::<String>()
            ));
        }
        app.ensure_show_rows();
        assert_eq!(app.show_rows.len(), 7, "expanded folders add no rows");
        let total = app.show_rows.last().unwrap().text.clone();
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.text.contains("proxy/main.go"))
            .unwrap();
        app.move_summary_path(false);
        assert_eq!(
            app.show_rows[app.show_cursor]
                .path
                .as_ref()
                .unwrap()
                .focused(&app.summary_cursor),
            Some(&Target::Directory(b".internal/proxy/".to_vec()))
        );
        app.toggle_show_file();
        assert_eq!(app.show_rows.len(), 6);
        assert_eq!(
            app.show_rows[app.show_cursor].text,
            "▶ .internal/proxy/ (2 files) | +5 −0"
        );
        assert_eq!(app.show_rows.last().unwrap().text, total);
        app.jump_show_file(1);
        assert!(app.show_rows[app.show_cursor].text.contains("test/a.sh"));
        app.toggle_file_filter(Some(Category::Extension(b"rs".to_vec())));
        let group = app
            .show_rows
            .iter()
            .position(|row| row.text.contains("proxy/ (1 file)"))
            .unwrap();
        app.show_cursor = group;
        app.toggle_show_file();
        assert!(!app.show_rows.iter().any(|row| row
            .path
            .as_ref()
            .is_some_and(|path| path.directory.is_some())));
        app.toggle_file_filter(None);
        assert_eq!(app.show_rows.len(), 7);

        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.text.contains("test/a.sh"))
            .unwrap();
        app.move_summary_path(false);
        app.hide_selected_file_category();
        assert_eq!(
            app.file_filter_counts()[&Category::Directory(b"test/".to_vec())],
            2
        );
        assert_eq!(app.hidden_file_count(), 2);
        assert_eq!(
            app.show_rows.last().unwrap().text,
            " 4 files changed, 12 insertions(+) (filtered)"
        );
        assert!(app
            .show_rows
            .iter()
            .any(|row| row.text.contains("testing/c.sh")));
        app.search = Some("added_test/sub/b.sh_0".into());
        app.next_match(false);
        assert_eq!(
            app.search_match, None,
            "search must respect directory filters"
        );
        app.toggle_file_filter(None);
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.text.contains("test/a.sh"))
            .unwrap();
        app.activate_summary_path(app.show_cursor, Target::Directory(b"test/".to_vec()));
        assert_eq!(
            app.show_rows[app.show_cursor].text,
            "▶ test/ (2 files) | +9 −0"
        );
        app.next_match(false);
        assert_eq!(
            app.show_rows[app.show_cursor].text,
            "+added_test/sub/b.sh_0"
        );
        assert_eq!(app.show_rows.last().unwrap().text, total);
    }

    #[test]
    fn search_reveals_submodule_metadata_inside_a_collapsed_summary_folder() {
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_stat = true;
        app.show_text = format!(
            "diff --git a/modules/one b/modules/one\nindex {}..{} 160000\n--- a/modules/one\n+++ b/modules/one\n@@ -1 +1 @@\n-Subproject commit {}\n+Subproject commit {}\ndiff --git a/modules/two.txt b/modules/two.txt\n--- a/modules/two.txt\n+++ b/modules/two.txt\n@@ -0,0 +1 @@\n+other\n",
            "1".repeat(40), "2".repeat(40), "1".repeat(40), "2".repeat(40)
        );
        app.ensure_show_rows();
        app.show_cursor = 0;
        app.activate_summary_path(
            0,
            crate::summary_paths::Target::Directory(b"modules/".to_vec()),
        );
        assert!(app.show_rows[app.show_cursor]
            .path
            .as_ref()
            .unwrap()
            .directory
            .is_some());
        app.search = Some("22222222".into());
        app.next_match(false);
        let row = &app.show_rows[app.show_cursor];
        assert!(
            row.text.contains("modules/one"),
            "cursor stayed on {}",
            row.text
        );
        assert!(row.summary && row.folded);
        assert!(row.path.as_ref().unwrap().directory.is_none());
        assert_eq!(app.search_match, Some((Mode::Show, app.show_cursor)));
        assert!(
            app.submodules.is_empty(),
            "search must not load submodule history"
        );
    }

    #[test]
    fn search_reveals_loaded_submodule_contents_inside_collapsed_summary_folders() {
        for depth in [1, 2] {
            let mut app = App::new(Vec::new());
            app.show_stat = true;
            app.show_text = "diff --git a/file.go b/file.go\n--- a/file.go\n+++ b/file.go\n@@ -0,0 +1 @@\n+unique_child_needle\n".into();
            app.ensure_show_rows();
            for _ in 0..depth {
                let mut parent = App::new(Vec::new());
                parent.show_stat = true;
                parent.show_text = format!(
                    "diff --git a/modules/one b/modules/one\nindex {}..{} 160000\ndiff --git a/modules/two.txt b/modules/two.txt\n--- a/modules/two.txt\n+++ b/modules/two.txt\n@@ -0,0 +1 @@\n+other\n",
                    "1".repeat(40), "2".repeat(40)
                );
                parent.ensure_show_rows();
                parent
                    .submodules
                    .insert(b"modules/one".to_vec(), Box::new(app));
                parent.expanded_folds.insert(b"modules/one".to_vec());
                parent.rebuild_show_rows();
                parent.activate_summary_path(
                    0,
                    crate::summary_paths::Target::Directory(b"modules/".to_vec()),
                );
                assert_eq!(
                    parent.show_rows[parent.show_cursor]
                        .path
                        .as_ref()
                        .unwrap()
                        .directory,
                    Some(b"modules/".to_vec())
                );
                app = parent;
            }
            app.mode = Mode::Show;
            app.search = Some("unique_child_needle".into());
            app.next_match(false);
            assert_eq!(
                app.show_rows[app.show_cursor].text.trim_start(),
                "+unique_child_needle",
                "depth={depth}"
            );
            assert_eq!(app.search_match, Some((Mode::Show, app.show_cursor)));
            assert_eq!(app.show_location(app.show_cursor).0.len(), depth);
            assert_eq!(app.status, None);
        }
    }

    #[test]
    fn overlapping_file_filters_keep_totals_search_and_folds_consistent() {
        use crate::file_filters::Category;
        let mut app = App::new(Vec::new());
        app.file_filters.clear();
        app.mode = Mode::Show;
        app.show_stat = true;
        for (path, count) in [
            ("main.go", 1),
            ("main_test.go", 2),
            ("Cargo.lock", 3),
            ("package-lock.json", 4),
            ("package.json", 5),
        ] {
            app.show_text.push_str(&format!(
                "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -0,0 +1,{count} @@\n{}",
                (0..count).map(|n| format!("+added_{path}_{n}\n")).collect::<String>()
            ));
        }
        app.ensure_show_rows();
        let total = |app: &App| app.show_rows.last().unwrap().text.clone();
        assert_eq!(total(&app), " 5 files changed, 15 insertions(+)");
        let counts = app.file_filter_counts();
        assert_eq!(counts[&Category::Extension(b"go".to_vec())], 2);
        assert_eq!(counts[&Category::GoTests], 1);
        assert_eq!(counts[&Category::Lockfiles], 2);
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.summary && row.text.contains("package.json"))
            .unwrap();
        app.toggle_show_file();
        assert!(app
            .show_rows
            .iter()
            .any(|row| row.text == "+added_package.json_0"));

        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.summary && row.text.contains("main_test.go"))
            .unwrap();
        app.hide_selected_file_category();
        assert!(app.file_filters.hides_category(&Category::GoTests));
        assert!(!app
            .file_filters
            .hides_category(&Category::Extension(b"go".to_vec())));
        assert_eq!(total(&app), " 4 files changed, 13 insertions(+) (filtered)");
        app.search = Some("added_main_test.go".into());
        app.next_match(false);
        assert_eq!(app.search_match, None);
        assert!(!app
            .show_rows
            .iter()
            .any(|row| row.text.contains("main_test.go")));
        app.search = None;
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.summary && row.text.contains("main.go"))
            .unwrap();
        app.jump_show_file(1);
        assert!(app.show_rows[app.show_cursor].text.contains("Cargo.lock"));

        assert!(app
            .show_rows
            .iter()
            .any(|row| row.text == "+added_package.json_0"));
        app.toggle_file_filter(Some(Category::Extension(b"go".to_vec())));
        assert_eq!(total(&app), " 3 files changed, 12 insertions(+) (filtered)");
        app.toggle_file_filter(Some(Category::GoTests));
        assert_eq!(total(&app), " 3 files changed, 12 insertions(+) (filtered)");
        app.toggle_file_filter(Some(Category::Lockfiles));
        assert_eq!(total(&app), " 1 file changed, 5 insertions(+) (filtered)");
        app.toggle_file_filter(Some(Category::Extension(b"json".to_vec())));
        assert_eq!(
            app.show_rows[app.show_rows.len() - 2].text,
            " 0 files changed, 0 insertions(+), 0 deletions(-) (filtered)"
        );
        assert!(app
            .show_rows
            .last()
            .unwrap()
            .text
            .starts_with("All files hidden."));
        app.toggle_show_stat();
        assert_eq!(app.show_rows.len(), 1);
        assert!(app.show_rows[0].text.starts_with("All files hidden."));
        app.ensure_show_rows();
        app.toggle_file_filter(None);
        app.toggle_show_stat();
        assert_eq!(total(&app), " 5 files changed, 15 insertions(+)");
    }

    #[test]
    fn stat_totals_include_metadata_only_files_and_match_git_line_counts() {
        for (patch, expected) in [
            ("", None),
            (
                "diff --git a/file b/file\nold mode 100644\nnew mode 100755\n",
                Some(" 1 file changed, 0 insertions(+), 0 deletions(-)"),
            ),
            (
                "diff --git a/file b/file\nBinary files a/file and b/file differ\n",
                Some(" 1 file changed, 0 insertions(+), 0 deletions(-)"),
            ),
            (
                "diff --git a/old b/new\nsimilarity index 100%\nrename from old\nrename to new\n",
                Some(" 1 file changed, 0 insertions(+), 0 deletions(-)"),
            ),
            (
                "diff --git a/file b/file\n--- a/file\n+++ b/file\n@@ -0,0 +1 @@\n+added\n",
                Some(" 1 file changed, 1 insertion(+)"),
            ),
            (
                "diff --git a/file b/file\n--- a/file\n+++ b/file\n@@ -1 +0,0 @@\n-deleted\n",
                Some(" 1 file changed, 1 deletion(-)"),
            ),
            (
                "diff --git a/file b/file\nglog-lazy-untracked:66696c65\n",
                Some(
                    " 1 file changed, 0 insertions(+), 0 deletions(-) (unloaded contents excluded)",
                ),
            ),
        ] {
            let mut app = App::new(Vec::new());
            app.show_stat = true;
            app.show_text = patch.to_owned();
            app.ensure_show_rows();
            assert_eq!(app.show_rows.last().map(|row| row.text.as_str()), expected);
            if let Some(row) = app.show_rows.last() {
                assert!(row.file.is_none());
                assert!(!row.summary);
                assert!(!row.folded);
            }
            app.toggle_show_stat();
            assert!(app.show_rows.iter().all(|row| row.file.is_some()));
        }
    }

    #[test]
    fn renamed_and_copied_file_summaries_keep_both_paths_and_destination_identity() {
        for (old, new, label) in [
            (
                "bin/chopi-proxy.sh",
                ".internal/chopi-proxy.sh",
                "{bin => .internal}/chopi-proxy.sh",
            ),
            ("src/old/file", "src/new/file", "src/{old => new}/file"),
            ("src/old.rs", "src/new.rs", "src/{old.rs => new.rs}"),
            ("old", "new", "old => new"),
            ("file", "dir/file", "file => dir/file"),
            ("dir/file", "file", "dir/file => file"),
            ("a/c", "a/b/c", "a/{ => b}/c"),
            ("x/y/f", "x/f", "x/{y => }/f"),
            ("q/s", "q/r/s2", "q/{s => r/s2}"),
            ("old/a b.txt", "new/a b.txt", "{old => new}/a b.txt"),
            (
                r#""old/a\377.txt""#,
                r#""new/a\377.txt""#,
                r"{old => new}/a\377.txt",
            ),
            (
                r#""old/a\t.txt""#,
                r#""new/a\t.txt""#,
                r"{old => new}/a\t.txt",
            ),
        ] {
            for operation in ["rename", "copy"] {
                let mut app = App::new(Vec::new());
                app.show_stat = true;
                app.show_text = format!(
                "diff --git a/old b/new\nsimilarity index 90%\n{operation} from {old}\n{operation} to {new}\n--- a/old\n+++ b/new\n@@ -1 +1 @@\n-before\n+after\n"
            );
                app.ensure_show_rows();
                assert_eq!(app.show_rows[0].text, format!("▶ {label} | +1 −1"));
                let destination = diff::unquote_path(new).unwrap().0;
                assert_eq!(app.show_files[0].path_bytes, destination);
                assert_eq!(app.show_files[0].key, destination);
                app.toggle_show_file();
                assert_eq!(app.show_rows[0].text, format!("▼ {label} | +1 −1"));
                assert!(app.show_rows.iter().any(|row| row.text == "+after"));
                app.toggle_show_file();
                assert_eq!(app.show_rows.len(), 2);
            }
        }
    }

    #[test]
    fn stat_summary_does_not_mistake_patch_text_for_a_binary_marker() {
        for (content, expected) in [
            (
                "+Binary files are labeled, and lazy untracked files show contents not loaded",
                "+1 −0",
            ),
            ("+Binary files a/example and b/example differ", "+1 −0"),
            ("-Binary files a/example and b/example differ", "+0 −1"),
            (" Binary files a/example and b/example differ", "+0 −0"),
            (
                "\x1b[1mBinary files a/README.md and b/README.md differ\x1b[m",
                "binary",
            ),
        ] {
            let mut app = App::new(Vec::new());
            app.show_stat = true;
            app.show_text = format!(
                "diff --git a/README.md b/README.md\n--- a/README.md\n+++ b/README.md\n{content}\n"
            );
            app.ensure_show_rows();
            assert_eq!(
                app.show_rows[0].text,
                format!("▶ README.md | {expected}"),
                "{content}"
            );
        }
    }

    #[test]
    fn repeated_search_advances_through_submodule_metadata() {
        for depth in [0, 1] {
            for summary in [false, true] {
                let mut app = App::new(Vec::new());
                app.show_stat = summary;
                app.show_text = format!(
                    "diff --git a/before b/before\n--- a/before\n+++ b/before\n@@ -1 +1 @@\n-old\n+Subproject before\ndiff --git a/module b/module\nindex {}..{} 160000\n--- a/module\n+++ b/module\n@@ -1 +1 @@\n-Subproject commit {}\n+Subproject commit {}\ndiff --git a/after b/after\n--- a/after\n+++ b/after\n@@ -1 +1 @@\n-old\n+Subproject after\n",
                    "1".repeat(40), "2".repeat(40), "1".repeat(40), "2".repeat(40)
                );
                app.ensure_show_rows();
                for _ in 0..depth {
                    let mut parent = App::new(Vec::new());
                    parent.show_text = format!(
                        "diff --git a/outer b/outer\nindex {}..{} 160000\n",
                        "3".repeat(40),
                        "4".repeat(40)
                    );
                    parent.ensure_show_rows();
                    parent.submodules.insert("outer".into(), Box::new(app));
                    parent.expanded_folds.insert("outer".into());
                    parent.rebuild_show_rows();
                    app = parent;
                }
                app.mode = Mode::Show;
                app.begin_search(false);
                app.search_input = Some("Subproject".into());
                app.submit_search();
                assert!(app.show_rows[app.show_cursor]
                    .text
                    .contains("Subproject before"));
                for reverse in [false, true] {
                    app.repeat_search(reverse);
                    assert!(app.show_rows[app.show_cursor].summary);
                    let summary_row = app.show_cursor;
                    app.repeat_search(reverse);
                    assert_eq!(app.show_cursor, summary_row);
                    app.repeat_search(reverse);
                    let expected = if reverse {
                        "Subproject before"
                    } else {
                        "Subproject after"
                    };
                    assert!(
                        app.show_rows[app.show_cursor].text.contains(expected),
                        "depth={depth}, summary={summary}, reverse={reverse}: expected {expected}"
                    );
                }
            }
        }
    }

    #[test]
    fn submodule_summary_preserves_worktree_dirty_marker() {
        let mut app = App::new(Vec::new());
        let old = "1".repeat(40);
        let new = "2".repeat(40);
        app.show_text = format!(
            "diff --git a/module b/module\nindex {old}..{new} 160000\n--- a/module\n+++ b/module\n@@ -1 +1 @@\n-Subproject commit {old}\n+Subproject commit {new}-dirty\n"
        );
        app.ensure_show_rows();
        assert!(app.show_rows[0].text.ends_with(" (dirty)"));
        app.toggle_show_stat();
        assert!(app.show_rows[0].text.ends_with(" (dirty)"));
    }

    #[test]
    fn z_folds_added_and_modified_files_in_patch_view() {
        use crossterm::event::{Event, KeyCode, KeyEvent};

        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = "diff --git a/new.txt b/new.txt\nnew file mode 100644\n--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+added text\ndiff --git a/old.txt b/old.txt\n--- a/old.txt\n+++ b/old.txt\n@@ -1 +1 @@\n-before\n+edited text\n".into();
        app.ensure_show_rows();

        for (path, body) in [("new.txt", "added text"), ("old.txt", "edited text")] {
            app.show_cursor = app
                .show_rows
                .iter()
                .position(|row| row.text.contains(body))
                .unwrap();
            crate::input::handle(Event::Key(KeyEvent::from(KeyCode::Char('z'))), &mut app);
            let folded = &app.show_rows[app.show_cursor];
            assert!(folded.folded && folded.text.contains(path));
            assert!(!app.show_rows.iter().any(|row| row.text.contains(body)));
            app.toggle_show_stat();
            app.toggle_show_stat();
            assert!(app.show_rows[app.show_cursor].folded);
            crate::input::handle(Event::Key(KeyEvent::from(KeyCode::Enter)), &mut app);
            assert!(app.show_rows.iter().any(|row| row.text.contains(body)));

            crate::input::handle(Event::Key(KeyEvent::from(KeyCode::Char('z'))), &mut app);
            app.search_input = Some(body.into());
            app.submit_search();
            assert!(app.show_rows[app.show_cursor].text.contains(body));
        }
    }

    #[test]
    fn enter_folds_patches_only_from_their_header() {
        use crossterm::event::{Event, KeyCode, KeyEvent};

        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = "diff --git a/file.txt b/file.txt\n--- a/file.txt\n+++ b/file.txt\n@@ -1 +1 @@\n-before\n+edited text\n".into();
        app.ensure_show_rows();
        let body = |app: &App| {
            app.show_rows
                .iter()
                .position(|row| row.text.contains("edited text"))
        };
        app.show_cursor = body(&app).unwrap();
        crate::input::handle(Event::Key(KeyEvent::from(KeyCode::Enter)), &mut app);
        assert_eq!(app.show_cursor, body(&app).unwrap());

        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.text.contains("diff --git"))
            .unwrap();
        crate::input::handle(Event::Key(KeyEvent::from(KeyCode::Enter)), &mut app);
        assert!(app.show_rows[app.show_cursor].folded);
        assert_eq!(body(&app), None);
    }

    #[test]
    fn file_unfolded_in_stat_view_stays_unfolded_in_patch_view() {
        use crossterm::event::{Event, KeyCode, KeyEvent};

        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = "diff --git a/file.txt b/file.txt\n--- a/file.txt\n+++ b/file.txt\n@@ -1 +1 @@\n-before\n+edited text\n".into();
        app.ensure_show_rows();
        crate::input::handle(Event::Key(KeyEvent::from(KeyCode::Char('z'))), &mut app);
        app.toggle_show_stat();
        crate::input::handle(Event::Key(KeyEvent::from(KeyCode::Enter)), &mut app);
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.text.contains("edited text"))
            .unwrap();
        app.toggle_show_stat();
        assert!(app.show_rows[app.show_cursor].text.contains("edited text"));
    }

    #[test]
    fn patch_folded_before_a_file_becomes_untracked_can_be_unfolded() {
        use crossterm::event::{Event, KeyCode, KeyEvent};

        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = "diff --git a/file.txt b/file.txt\n--- a/file.txt\n+++ b/file.txt\n@@ -1 +1 @@\n-before\n+edited text\n".into();
        app.ensure_show_rows();
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.text.contains("edited text"))
            .unwrap();
        crate::input::handle(Event::Key(KeyEvent::from(KeyCode::Char('z'))), &mut app);

        // As after `git rm --cached file.txt`, with the file's contents loaded.
        app.replace_show_text(
            "diff --git a/file.txt b/file.txt\nnew file mode 100644\n--- /dev/null\n+++ b/file.txt\n@@ -0,0 +1 @@\n+edited text\n".into(),
        );
        app.raw_untracked_files.insert(b"file.txt".to_vec());
        app.rebuild_show_rows();
        app.show_cursor = app.show_rows.iter().position(|row| row.folded).unwrap();
        crate::input::handle(Event::Key(KeyEvent::from(KeyCode::Enter)), &mut app);
        let body = app
            .show_rows
            .iter()
            .position(|row| row.text == "+edited text")
            .unwrap();
        app.show_cursor = body;
        crate::input::handle(Event::Key(KeyEvent::from(KeyCode::Enter)), &mut app);
        assert_eq!(app.show_cursor, body);
        assert_eq!(app.show_rows[body].text, "+edited text");

        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.text.contains("diff --git"))
            .unwrap();
        crate::input::handle(Event::Key(KeyEvent::from(KeyCode::Enter)), &mut app);
        assert!(app.show_rows[app.show_cursor].folded);
    }

    #[test]
    fn search_in_stat_view_keeps_the_match_revealed_in_patch_view() {
        use crossterm::event::{Event, KeyCode, KeyEvent};

        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text =
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-before\n+needle\n"
                .into();
        app.ensure_show_rows();
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.text == "+needle")
            .unwrap();
        crate::input::handle(Event::Key(KeyEvent::from(KeyCode::Char('z'))), &mut app);
        app.toggle_show_stat();
        app.search_input = Some("needle".into());
        app.submit_search();
        assert_eq!(app.show_rows[app.show_cursor].text, "+needle");
        app.toggle_show_stat();
        assert_eq!(app.show_rows[app.show_cursor].text, "+needle");
    }

    #[test]
    fn folded_patch_counts_words_outside_stat_view() {
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.set_stat_unit(crate::diff_stats::Unit::Words);
        app.show_text = "diff --git a/file.txt b/file.txt\n--- a/file.txt\n+++ b/file.txt\n@@ -1 +1 @@\n-one two\n+one two three\n".into();
        app.ensure_show_rows();
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.text.contains("three"))
            .unwrap();
        app.toggle_show_file();
        app.settle_code_counts();
        let folded = &app.show_rows[app.show_cursor];
        assert!(
            folded.folded && !folded.text.contains("counting"),
            "{folded:?}"
        );
    }

    #[test]
    fn collapsing_nested_patch_keeps_cursor_on_its_file_summary() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        for depth in [1, 2] {
            for summary in [false, true] {
                for key in [KeyCode::Enter, KeyCode::Char('z')] {
                    let mut app = App::new(Vec::new());
                    app.show_stat = true;
                    app.show_text = "diff --git a/first.txt b/first.txt\n--- a/first.txt\n+++ b/first.txt\n@@ -1 +1 @@\n-before\n+after\ndiff --git a/second.txt b/second.txt\n--- a/second.txt\n+++ b/second.txt\n@@ -1 +1 @@\n-old\n+new\n".into();
                    app.ensure_show_rows();
                    app.toggle_show_file();
                    for _ in 0..depth {
                        let mut parent = App::new(Vec::new());
                        parent.show_stat = summary;
                        parent.show_text = format!(
                            "diff --git a/module b/module\nindex {}..{} 160000\n",
                            "1".repeat(40),
                            "2".repeat(40)
                        );
                        parent.ensure_show_rows();
                        parent.submodules.insert("module".into(), Box::new(app));
                        parent.expanded_folds.insert("module".into());
                        parent.rebuild_show_rows();
                        app = parent;
                    }
                    app.mode = Mode::Show;
                    app.show_cursor = app
                        .show_rows
                        .iter()
                        .position(|row| row.text.contains("+after"))
                        .unwrap();
                    crate::input::handle(
                        Event::Key(KeyEvent::new(key, KeyModifiers::NONE)),
                        &mut app,
                    );
                    let row = &app.show_rows[app.show_cursor];
                    assert!(
                        row.summary && row.folded && row.text.contains("first.txt"),
                        "depth={depth}, summary={summary}, key={key:?}: selected {row:?}"
                    );
                    assert!(!app.show_rows.iter().any(|row| row.text.contains("+after")));

                    // The next press must reopen the same file, not its sibling.
                    crate::input::handle(
                        Event::Key(KeyEvent::new(key, KeyModifiers::NONE)),
                        &mut app,
                    );
                    let row = &app.show_rows[app.show_cursor];
                    assert!(row.summary && !row.folded && row.text.contains("first.txt"));
                    assert!(app.show_rows.iter().any(|row| row.text.contains("+after")));
                }
            }
        }
    }

    #[test]
    fn background_code_counts_refresh_expanded_submodule_rows() {
        for depth in [1, 2] {
            let mut app = App::new(Vec::new());
            app.show_stat = true;
            app.show_text = "diff --git a/file.rs b/file.rs\n--- /dev/null\n+++ b/file.rs\n@@ -0,0 +1,2 @@\n+// comment\n+fn main() {}\n".into();
            app.ensure_show_rows();
            app.code_stats = true;
            let key = app.show_files[0].key.clone();
            // Supply a completed count without depending on Git or worker timing.
            // It is applied only when the active outer view polls its children.
            app.code_counts.spawn(vec![key], |_| {
                vec![Some(crate::code_stats::Counts {
                    additions: 1,
                    deletions: 0,
                })]
            });
            for _ in 0..depth {
                let mut parent = App::new(Vec::new());
                parent.code_stats = true;
                parent.show_text = format!(
                    "diff --git a/module b/module\nindex {}..{} 160000\n",
                    "1".repeat(40),
                    "2".repeat(40)
                );
                parent.ensure_show_rows();
                parent.submodules.insert(b"module".to_vec(), Box::new(app));
                parent.expanded_folds.insert(b"module".to_vec());
                parent.rebuild_show_rows();
                app = parent;
            }
            assert!(app
                .show_rows
                .iter()
                .any(|row| row.text.contains("file.rs | +2 −0")));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while app.counting_code() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "code counts did not complete"
                );
                app.poll_code_counts();
                std::thread::yield_now();
            }
            assert!(
                app.show_rows
                    .iter()
                    .any(|row| row.text.contains("file.rs | +1 −0")),
                "depth={depth}: completed child counts must reach the displayed parent"
            );
            assert!(app
                .show_rows
                .iter()
                .any(|row| row.text.contains("1 insertion(+)")));
        }
    }

    #[test]
    fn background_code_counts_preserve_wrapped_cursor() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_stat = true;
        app.show_text = "diff --git a/file.rs b/file.rs\n--- /dev/null\n+++ b/file.rs\n@@ -0,0 +1 @@\n+fn long_function_name_for_wrapping() {}\n".into();
        app.ensure_show_rows();
        app.toggle_show_file();
        app.code_stats = true;
        let key = app.show_files[0].key.clone();
        app.code_counts.spawn(vec![key], |_| {
            vec![Some(crate::code_stats::Counts {
                additions: 1,
                deletions: 0,
            })]
        });
        let mut terminal = Terminal::new(TestBackend::new(12, 8)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let row = app
            .show_rows
            .iter()
            .position(|row| row.text.contains("+fn long"))
            .unwrap();
        app.set_show_cursor_screen(app.show_row_starts[row] + 1);
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let position = (app.show_cursor_screen(), app.show_offset);
        assert_eq!(app.show_cursor_continuation(), 1);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.counting_code() {
            assert!(
                std::time::Instant::now() < deadline,
                "code counts did not complete"
            );
            app.poll_code_counts();
            std::thread::yield_now();
        }
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert_eq!(app.show_cursor, row);
        assert_eq!(app.show_cursor_continuation(), 1);
        assert_eq!((app.show_cursor_screen(), app.show_offset), position);
    }

    #[test]
    fn code_stats_toggle_preserves_wrapped_cursor() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_stat = true;
        app.show_text = "diff --git a/file.rs b/file.rs\n--- /dev/null\n+++ b/file.rs\n@@ -0,0 +1 @@\n+fn long_function_name_for_wrapping() {}\n".into();
        app.ensure_show_rows();
        app.toggle_show_file();
        app.code_stats = true;
        let key = app.show_files[0].key.clone();
        // A count wider than the diff's own, so toggling rewraps the summary.
        app.code_counts.spawn(vec![key], |_| {
            vec![Some(crate::code_stats::Counts {
                additions: 10,
                deletions: 0,
            })]
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.counting_code() {
            assert!(
                std::time::Instant::now() < deadline,
                "code counts did not complete"
            );
            app.poll_code_counts();
            std::thread::yield_now();
        }
        let mut terminal = Terminal::new(TestBackend::new(12, 8)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let row = app
            .show_rows
            .iter()
            .position(|row| row.text.contains("+fn long"))
            .unwrap();
        app.set_show_cursor_screen(app.show_row_starts[row] + 1);
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let position = app.show_cursor_screen() - app.show_offset;
        assert_eq!(app.show_cursor_continuation(), 1);
        app.toggle_code_stats();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert_eq!(app.show_cursor, row);
        assert_eq!(app.show_cursor_continuation(), 1);
        assert_eq!(app.show_cursor_screen() - app.show_offset, position);
    }

    #[test]
    fn stat_hotkey_preserves_nested_submodule_reading_lines() {
        fn wrap(child: App) -> App {
            let mut app = App::new(Vec::new());
            app.show_text = format!(
                "diff --git a/module b/module\nindex {}..{} 160000\n",
                "1".repeat(40),
                "2".repeat(40)
            );
            app.ensure_show_rows();
            app.submodules.insert("module".into(), Box::new(child));
            app.expanded_folds.insert("module".into());
            app.rebuild_show_rows();
            app
        }

        for depth in [1, 2] {
            for summary in [false, true] {
                let mut app = App::new(Vec::new());
                app.show_stat = true;
                app.show_text = "diff --git a/file.txt b/file.txt\n--- a/file.txt\n+++ b/file.txt\n@@ -1 +1 @@\n-before\n+after\n".into();
                app.ensure_show_rows();
                app.toggle_show_file();
                for _ in 0..depth {
                    app = wrap(app);
                }
                app.show_cursor = app
                    .show_rows
                    .iter()
                    .position(|row| {
                        if summary {
                            row.summary && row.text.contains("file.txt")
                        } else {
                            row.text.contains("+after")
                        }
                    })
                    .unwrap();
                let expected = app.show_rows[app.show_cursor].text.clone();
                app.toggle_show_stat();
                assert!(app.show_rows[app.show_cursor].summary);
                assert_eq!(app.show_rows.len(), 2);
                app.toggle_show_stat();
                assert_eq!(
                    app.show_rows[app.show_cursor].text, expected,
                    "depth={depth}, summary={summary}"
                );
                // Leaving summary mode while already inside an expanded child
                // must also preserve that child's selection.
                app.show_stat = true;
                app.rebuild_show_rows();
                app.toggle_show_stat();
                assert_eq!(app.show_rows[app.show_cursor].text, expected);
            }
        }
    }

    #[test]
    fn previous_file_jump_lands_on_expanded_summary_row() {
        let mut app = App::new(Vec::new());
        app.show_stat = true;
        app.show_text = "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-old\n+a\ndiff --git a/b.txt b/b.txt\n--- a/b.txt\n+++ b/b.txt\n@@ -1 +1 @@\n-old\n+b\n".into();
        app.ensure_show_rows();
        app.toggle_show_file();
        let summary = |app: &App, name| {
            app.show_rows
                .iter()
                .position(|row| row.summary && row.text.contains(name))
                .unwrap()
        };
        assert!(app.show_rows[summary(&app, "a.txt")].text.starts_with('▼'));
        app.show_cursor = summary(&app, "b.txt");
        app.jump_show_file(-1);
        assert_eq!(app.show_cursor, summary(&app, "a.txt"));
    }

    #[test]
    fn file_jumps_and_filters_skip_expanded_submodule_rows() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        let mut child = App::new(Vec::new());
        child.show_text = "diff --git a/inner.txt b/inner.txt\n--- a/inner.txt\n+++ b/inner.txt\n@@ -1 +1 @@\n-old\n+inner\ndiff --git a/Cargo.lock b/Cargo.lock\n--- a/Cargo.lock\n+++ b/Cargo.lock\n@@ -1 +1 @@\n-old\n+child-lock\n".into();
        child.ensure_show_rows();
        let mut app = App::new(Vec::new());
        app.file_filters.clear();
        app.mode = Mode::Show;
        app.show_text = format!(
            "diff --git a/before.txt b/before.txt\n--- a/before.txt\n+++ b/before.txt\n@@ -1 +1 @@\n-old\n+before\ndiff --git a/module b/module\nindex {}..{} 160000\ndiff --git a/Cargo.lock b/Cargo.lock\n--- a/Cargo.lock\n+++ b/Cargo.lock\n@@ -1 +1 @@\n-old\n+parent-lock\n",
            "1".repeat(40),
            "2".repeat(40)
        );
        app.ensure_show_rows();
        app.submodules.insert("module".into(), Box::new(child));
        app.expanded_folds.insert("module".into());
        app.rebuild_show_rows();
        let press = |app: &mut App, key| {
            crate::input::handle(
                Event::Key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE)),
                app,
            )
        };
        let module = app
            .show_rows
            .iter()
            .position(|row| row.summary && row.text.contains("module"))
            .unwrap();

        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.text == "+before")
            .unwrap();
        press(&mut app, ']');
        assert_eq!(app.show_cursor, module);
        press(&mut app, ']');
        assert!(app.show_rows[app.show_cursor].text.contains("Cargo.lock"));
        assert!(!app.submodule_rows.contains_key(&app.show_cursor));
        press(&mut app, '[');
        assert_eq!(app.show_cursor, module);

        for selected in ["module", "+inner"] {
            app.show_cursor = app
                .show_rows
                .iter()
                .position(|row| row.text.contains(selected))
                .unwrap();
            let expected = app.show_rows[app.show_cursor].text.clone();
            for _ in 0..2 {
                app.toggle_file_filter(Some(crate::file_filters::Category::Lockfiles));
                assert_eq!(
                    app.show_rows[app.show_cursor].text, expected,
                    "selected={selected}"
                );
            }
        }
    }

    #[test]
    fn stat_hotkey_returns_to_the_line_being_read() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = "message\ndiff --git a/one.rs b/one.rs\n--- a/one.rs\n+++ b/one.rs\n-old\n+reading-here\n".to_owned();
        app.ensure_show_rows();
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.text == "+reading-here")
            .unwrap();
        for expected in [true, false] {
            crate::input::handle(
                Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE)),
                &mut app,
            );
            assert_eq!(app.show_stat, expected);
            if expected {
                assert!(app.show_rows[app.show_cursor].summary);
            }
        }
        assert_eq!(app.show_rows[app.show_cursor].text, "+reading-here");
    }

    #[test]
    fn summary_mode_changed_in_status_applies_when_returning_to_show() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let text = "message\ndiff --git a/one.rs b/one.rs\n--- a/one.rs\n+++ b/one.rs\n-old\n+reading-here\n";
        let mut app = App::new(vec![commit("x")]);
        app.insert_cache(app.commits[0].hash.clone(), text.to_owned());
        app.mode = Mode::Show;
        app.load_show();
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.text == "+reading-here")
            .unwrap();
        // Pressing `s` in Status updates the shared setting while Show is hidden.
        app.mode = Mode::Status;
        app.show_stat = true;
        app.mode = Mode::Show;
        app.load_show();
        assert!(app.show_rows[app.show_cursor].summary);
        assert!(!app.show_rows.iter().any(|row| row.text == "+reading-here"));
        crate::input::handle(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE)),
            &mut app,
        );
        assert!(!app.show_stat);
        assert_eq!(app.show_rows[app.show_cursor].text, "+reading-here");
    }

    #[test]
    fn lockfiles_start_hidden_by_a_filter_instead_of_folded() {
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = "diff --git a/Cargo.lock b/Cargo.lock\n--- a/Cargo.lock\n+++ b/Cargo.lock\n@@ -1 +1 @@\n-old dep\n+new dep\n".into();
        app.ensure_show_rows();
        assert!(app
            .file_filters
            .hides_category(&crate::file_filters::Category::Lockfiles));
        assert_eq!(app.hidden_file_count(), 1);
        assert!(app.show_rows[0].text.starts_with("All files hidden."));
        app.toggle_file_filter(None);
        assert!(app.show_rows.iter().any(|row| row.text == "+new dep"));
        assert!(app.show_rows.iter().all(|row| !row.folded));
    }

    #[test]
    fn notice_all_files_hidden_after_commit_message() {
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = "commit message\ndiff --git a/Cargo.lock b/Cargo.lock\n--- a/Cargo.lock\n+++ b/Cargo.lock\n@@ -1 +1 @@\n-old dep\n+new dep\n".into();
        app.ensure_show_rows();
        assert_eq!(app.show_rows[0].text, "commit message");
        assert!(app
            .show_rows
            .last()
            .unwrap()
            .text
            .starts_with("All files hidden."));
    }

    #[test]
    fn new_file_label_survives_summary_and_expanded_patch() {
        let mut app = App::new(Vec::new());
        app.show_text = "diff --git a/empty.txt b/empty.txt\nnew file mode 100644\nindex 0000000..e69de29\ndiff --git a/untracked.txt b/untracked.txt\nnew file mode 100644\nglog-lazy-untracked:756e747261636b65642e747874\n".into();
        app.ensure_show_rows();
        assert!(app.show_rows[0]
            .text
            .ends_with("empty.txt \x1b[32mnew\x1b[m"));
        assert!(app
            .show_rows
            .iter()
            .any(|row| row.text.contains("untracked.txt")
                && row.text.contains("contents not loaded")));
        app.toggle_show_stat();
        assert!(app.show_rows[0]
            .text
            .contains("empty.txt \x1b[32mnew\x1b[m |"));
        assert!(crate::ui::summary_line(&app.show_rows[0].text)
            .spans
            .iter()
            .any(
                |span| span.content == "new" && span.style.fg == Some(ratatui::style::Color::Green)
            ));

        app.toggle_show_file();
        assert!(app
            .show_rows
            .iter()
            .any(|row| row.text.starts_with("diff --git")
                && row.text.ends_with("empty.txt \x1b[32mnew\x1b[m")));
        assert!(!app.show_text.contains("\x1b[32mnew"));
    }

    #[test]
    fn only_untracked_files_start_folded() {
        let mut app = App::new(Vec::new());
        app.show_text = "diff --git a/added.txt b/added.txt\nnew file mode 100644\n--- /dev/null\n+++ b/added.txt\n@@ -0,0 +1 @@\n+added\ndiff --git a/one.txt b/one.txt\nnew file mode 100644\nglog-lazy-untracked:6f6e652e747874\ndiff --git a/two.txt b/two.txt\nnew file mode 100644\nglog-lazy-untracked:74776f2e747874\n"
            .to_owned();
        app.reset_show_folds();

        let folded: Vec<_> = app.show_rows.iter().filter(|row| row.folded).collect();
        assert_eq!(folded.len(), 2);
        assert!(folded.iter().any(|row| row.text.contains("one.txt")));
        assert!(folded.iter().any(|row| row.text.contains("two.txt")));
        assert!(app.show_rows.iter().any(|row| row.text == "+added"));
    }

    #[test]
    fn requests_waiting_for_omitted_history_apply_once_it_is_read() {
        use crate::git::{
            load_log,
            tests::{git, CurrentDirGuard, TestDirectory},
        };
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let commit = |subject: &str| {
            git(&["commit", "-q", "--allow-empty", "-m", subject]);
            git(&["rev-parse", "HEAD"])
        };
        commit("chore: keep base");
        git(&["checkout", "-q", "-b", "side"]);
        let side = commit("test: keep side");
        git(&["checkout", "-q", "-"]);
        commit("chore: drop main");
        git(&["merge", "-q", "--no-ff", "-m", "keep merge", "side"]);
        let merge = git(&["rev-parse", "HEAD"]);
        // Type filters leave decorated commits shown.
        git(&["branch", "-q", "-d", "side"]);
        // The filter omits main, so folds and filters wait for its ancestry.
        let commits = load_log(&["--grep=keep".into()]).unwrap();
        let index = |hash: &str| commits.iter().position(|c| c.hash == hash).unwrap();

        // A read completing under Show leaves its commit selected, until
        // the Log, which no longer shows it, is back.
        let mut app = App::new(commits.clone());
        app.selected = index(&side);
        app.apply_log_action(LogAction::HideSelectedType);
        assert_eq!(app.message(), Some("Reading omitted history…"));
        assert!(app.log_folds.visible(index(&side)));
        app.mode = Mode::Show;
        // Messages from meanwhile outlast the read.
        app.status = Some("Watch refresh failed".into());
        app.settle_log();
        assert_eq!(app.status.as_deref(), Some("Watch refresh failed"));
        assert!(!app.log_folds.visible(index(&side)));
        assert_eq!(app.selected, index(&side));
        app.switch_mode();
        assert_eq!(app.mode, Mode::Log);
        assert!(app.log_folds.visible(app.selected));

        // Pressing a key again while waiting undoes it.
        let mut app = App::new(commits.clone());
        app.selected = index(&side);
        app.apply_log_action(LogAction::HideSelectedType);
        app.apply_log_action(LogAction::Type("test".into()));
        app.settle_log();
        assert!(app.log_folds.hidden_types.is_empty());
        assert!(app.log_folds.visible(index(&side)));

        // Merges --fold-merges folds show so while waiting, and z acts on
        // what is shown. A toggle laying out a new Log waits as well.
        let mut app = App::new(commits.clone());
        app.log_folds.start_collapsed = true;
        app.refresh_log_folds();
        assert_eq!(app.message(), Some("Reading omitted history…"));
        assert_eq!(app.log_folds.marker(index(&merge)), Some("▶"));
        app.settle_log();
        assert!(app.status.is_none(), "{:?}", app.status);
        assert_eq!(app.log_folds.marker(index(&merge)), Some("▶"));
        for (action, start_collapsed, marker) in [
            (LogAction::Fold, true, "▼"),
            (LogAction::FoldAll, true, "▼"),
            (LogAction::FoldAll, false, "▶"),
        ] {
            let mut app = App::new(commits.clone());
            app.log_folds.start_collapsed = start_collapsed;
            app.selected = index(&merge);
            app.apply_log_action(action.clone());
            app.settle_log();
            assert!(app.status.is_none(), "{action:?}: {:?}", app.status);
            assert_eq!(
                app.log_folds.marker(index(&merge)),
                Some(marker),
                "{action:?}"
            );
        }
    }

    #[test]
    fn quit_from_the_colon_prompt() {
        for command in ["q", "quit"] {
            let mut app = App::new(Vec::new());
            app.command_input = Some(command.into());
            app.submit_command();
            assert!(app.quit, ":{command} quits");
            assert!(!app.loading_command());
        }
    }

    #[cfg(unix)]
    #[test]
    fn cancelling_a_loading_command_stops_its_git_process() {
        use crate::git::tests::{git, CurrentDirGuard, TestDirectory};
        use std::time::Duration;
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        // Git grep waits to read its patterns until the pipe has a writer.
        let patterns = directory.path().join(".git/patterns");
        assert!(std::process::Command::new("mkfifo")
            .arg(&patterns)
            .status()
            .unwrap()
            .success());

        let mut app = App::new(Vec::new());
        app.command_input = Some(format!("grep -f '{}'", patterns.display()).into());
        app.submit_command();
        std::thread::sleep(Duration::from_millis(200));
        assert!(app.cancel_command());
        std::thread::sleep(Duration::from_millis(200));

        // Opening the pipe to write waits for a reader, which only a
        // running git grep would be.
        let (opened, waiting) = std::sync::mpsc::channel();
        let writer = patterns.clone();
        std::thread::spawn(move || {
            let _ = opened.send(std::fs::OpenOptions::new().write(true).open(writer));
        });
        let still_running = waiting.recv_timeout(Duration::from_secs(1)).is_ok();
        if !still_running {
            // Release the waiting writer.
            drop(std::fs::File::open(&patterns));
        }
        assert!(!still_running, "git grep kept running after cancelling");
    }

    #[test]
    fn adjusting_context_keeps_untracked_files_loaded() {
        use crate::git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        std::fs::write("tracked.txt", "tracked\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        std::fs::write("tracked.txt", "changed\n").unwrap();
        std::fs::write("new file.txt", "untracked contents\n").unwrap();
        let mut app = crate::git::load_diff_app(&[]).unwrap();
        app.mode = Mode::Show;
        app.ensure_show_rows();
        let loaded = |app: &App| {
            app.show_rows
                .iter()
                .any(|row| crate::ansi::plain(&row.text) == "+untracked contents")
        };
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.folded && row.text.contains("new file.txt"))
            .unwrap();
        app.toggle_show_file();
        assert!(loaded(&app));
        app.adjust_show_context(0);
        crate::patch_options::reset_context();
        assert!(loaded(&app));
    }

    #[test]
    fn adjusting_context_keeps_the_cursor_on_screen() {
        use crate::git::tests::{git, CurrentDirGuard, TestDirectory};
        use ratatui::{backend::TestBackend, Terminal};
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        let lines = |changed: std::ops::Range<usize>| {
            (0..60)
                .map(|line| {
                    format!(
                        "{line} {}\n",
                        if changed.contains(&line) {
                            "changed"
                        } else {
                            "same"
                        }
                    )
                })
                .collect::<String>()
        };
        std::fs::write("file.txt", lines(0..0)).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        std::fs::write("file.txt", lines(20..40)).unwrap();
        git(&["commit", "-qam", "change"]);
        let mut app = App::new(crate::git::load_watch_log().unwrap());
        app.selected = 1;
        app.mode = Mode::Show;
        app.load_show();
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| crate::ansi::plain(&row.text) == "+30 changed")
            .unwrap();
        app.show_offset = app.show_cursor_screen() - 3;
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let position = |app: &App| app.show_cursor_screen() - app.show_offset;
        assert_eq!(position(&app), 3);
        // Unchanged context isolates the scroll from rows the reload adds.
        app.adjust_show_context(0);
        crate::patch_options::reset_context();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert_eq!(
            crate::ansi::plain(&app.show_rows[app.show_cursor].text),
            "+30 changed"
        );
        assert_eq!(position(&app), 3);
    }
}
