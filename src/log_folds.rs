//! Merge folds keep the full history available for search and patch loading.
//! Only the visible graph and navigation are projected onto the unfolded commits.
//!
//! A row is shown when an unfolded path from a branch tip reaches it: a
//! folded merge follows only its first parent. Everything the Log shows about
//! folds and filters (visibility, markers, counts, the redrawn graph) is a
//! `View` that `relayout` derives from the commits, the history a filter
//! omitted and the user's choices. Requests change only the choices, so
//! what is shown can never disagree with them.
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::git::{self, Commit, CommitKind};

mod reflog;
mod reflog_graph;

pub use reflog::rebase_stage;

type Ancestry = HashMap<String, Vec<String>>;
// Reads the history omitted around the revisions but a number of the
// oldest, whose history is already read.
type AncestrySource = Box<dyn Fn(&[&Commit], usize) -> git::AncestryRead + Send>;
// A loaded revision, its parents, and whether only its first is followed.
type Revision = (String, Vec<String>, bool);

/// A background read of omitted history, cancelled once dropped.
struct Reading {
    // The revisions it reads for, of which `known` covered the oldest.
    rows: Vec<Revision>,
    result: std::sync::mpsc::Receiver<Result<Ancestry, String>>,
    cancel: git::Cancel,
}

impl Drop for Reading {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// History a filter omitted, read for the oldest loaded revisions. It is
/// shared by folds, filters and the Unicode graph. Commits never change
/// their parents, so it stays exact as long as the revisions read keep
/// their place below any new ones.
struct Known {
    // A tail of the loaded revisions.
    rows: Vec<Revision>,
    // Only the omitted commits between rows. Shared with a read of newer
    // revisions, which extends it.
    ancestry: std::sync::Arc<Ancestry>,
}

impl Known {
    /// What remains exact for `revisions`: the rows read that are still
    /// the oldest loaded, without those that dropped off below them, as
    /// under a count limit. New revisions above them are unread.
    ///
    /// Since Git's graph order lists descendants first, new rows above
    /// can be no ancestors of those kept, and rows dropped below no
    /// descendants. So no omitted commit between rows is gained through
    /// those kept, or lost but for those leading only to dropped rows.
    fn within(self, revisions: &[Revision]) -> Option<Self> {
        let kept = kept_rows(&self.rows, revisions)?;
        let ancestry = if kept.len() == self.rows.len() {
            self.ancestry
        } else {
            let rows: HashSet<_> = kept.iter().map(|row| row.0.as_str()).collect();
            let ancestry = std::sync::Arc::unwrap_or_clone(self.ancestry);
            std::sync::Arc::new(leading_to_rows(ancestry, |hash| rows.contains(hash)))
        };
        Some(Self {
            rows: kept.to_vec(),
            ancestry,
        })
    }
}

/// The rows read that are still the oldest of `revisions`, if any.
fn kept_rows<'a>(rows: &[Revision], revisions: &'a [Revision]) -> Option<&'a [Revision]> {
    let new = revisions.iter().position(|row| Some(row) == rows.first())?;
    let kept = &revisions[new..];
    rows.starts_with(kept).then_some(kept)
}

/// Reading omitted history runs in the background, so a long walk does not
/// delay the Log or block input.
enum Read {
    Idle,
    Running(Reading),
    // Drawing falls back to Git's graph without retrying. Requests retry.
    Failed(String),
}

/// Shown while folds and filters wait for history a filter omitted. They
/// apply once `poll` reports the read.
pub const READING: &str = "Reading omitted history…";

pub(crate) struct PreparedReflog {
    folds: reflog::Folds,
    layout: Layout,
}

impl PreparedReflog {
    pub(crate) fn new(commits: &[Commit], recent: bool) -> Self {
        let folds = reflog::Folds::with_ancestry(commits, |pairs| {
            if recent {
                vec![false; pairs.len()]
            } else {
                git::ancestor_pairs(pairs, None)
            }
        });
        let layout = folds.layout(commits);
        Self { folds, layout }
    }
}

/// The Log's folds and filters. Its rows are indexed as the Log lists them,
/// which reverses Git's graph order under `--reverse`. Its graph is then
/// drawn upside down, each commit's node above the routes to its children.
#[derive(Default)]
pub struct LogFolds {
    folds: Folds,
}

/// The settings shared with the layout, which knows only Git's order.
#[cfg(test)]
impl From<Folds> for LogFolds {
    fn from(folds: Folds) -> Self {
        Self { folds }
    }
}

impl std::ops::Deref for LogFolds {
    type Target = Folds;
    fn deref(&self) -> &Folds {
        &self.folds
    }
}

impl std::ops::DerefMut for LogFolds {
    fn deref_mut(&mut self) -> &mut Folds {
        &mut self.folds
    }
}

impl LogFolds {
    fn row(&self, index: usize) -> usize {
        self.folds.view.order.row(index)
    }

    pub(crate) fn set_repository(&mut self, repository: Option<git::Repository>) {
        self.folds.set_repository(repository);
    }

    /// Whether the Log lists Git's graph upside down. Each commit's node
    /// is then the first of its graph rows, and the routes below it lead to
    /// the following commit's children rather than its own parents.
    pub fn reversed(&self) -> bool {
        self.folds.view.order.reversed
    }

    /// Whether a part of a shown commit's graph is its node, of `height`.
    pub fn node_part(&self, part: usize, height: usize) -> bool {
        part == if self.reversed() { 0 } else { height - 1 }
    }

    pub fn visible(&self, index: usize) -> bool {
        self.folds.visible(self.row(index))
    }

    /// Graph-only merge rows participate in layout, but not selection/search.
    pub fn graph_visible(&self, index: usize) -> bool {
        self.folds.graph_visible(self.row(index))
    }

    /// A filtered junction still generates outgoing edges, even if it
    /// occupies no rows of its own.
    pub fn hidden_junction(&self, index: usize) -> bool {
        self.folds.hidden_junction(self.row(index))
    }

    pub fn hidden_count(&self) -> usize {
        self.folds.hidden_count()
    }

    /// The ASCII graph, whichever style the Log shows.
    #[cfg(test)]
    pub fn graph<'a>(&'a self, index: usize, commit: &'a Commit) -> Cow<'a, [String]> {
        self.upright(self.folds.graph(self.row(index), commit))
    }

    pub fn display_graph<'a>(&'a self, index: usize, commit: &'a Commit) -> Cow<'a, [String]> {
        self.upright(self.folds.display_graph(self.row(index), commit))
    }

    /// The rows of a commit's graph as listed: upside down when reversed.
    fn upright<'a>(&self, rows: &'a [String]) -> Cow<'a, [String]> {
        if self.reversed() {
            Cow::Owned(rows.iter().rev().map(|row| flip(row)).collect())
        } else {
            Cow::Borrowed(rows)
        }
    }

    /// The number of rows `display_graph` returns, without drawing them.
    pub fn display_height(&self, index: usize, commit: &Commit) -> usize {
        self.folds.display_height(self.row(index), commit)
    }

    pub fn marker(&self, index: usize) -> Option<&'static str> {
        self.folds.marker(self.row(index))
    }

    /// Whether the commit stands for others folded under it.
    pub fn folded(&self, index: usize) -> bool {
        matches!(
            self.folds.fold(self.row(index)),
            Fold::Folded(_) | Fold::Pending
        )
    }

    /// Whether `toggle_at` would fold a merge around this commit, as far as
    /// the current layout tells.
    pub fn in_merge(&self, index: usize, commits: &[Commit]) -> bool {
        let rows = Rows::new(commits);
        commits
            .get(index)
            .is_some_and(|commit| commit.parents.len() < 2)
            && self.folds.view.graph.rows == commits.len()
            && (self.folds)
                .merge_around(rows.order().row(index), rows)
                .is_some()
    }

    pub fn label(&self, index: usize) -> String {
        self.folds.label(self.row(index))
    }

    /// What the fold key does next, where it isn't obvious.
    pub fn next_fold(&self, index: usize) -> Option<&'static str> {
        self.folds.reflog.as_ref()?.next_fold(self.row(index))
    }

    pub(crate) fn install_reflog(
        &mut self,
        prepared: PreparedReflog,
        commits: &[Commit],
        selected: Option<usize>,
    ) {
        self.folds
            .install_reflog(prepared, Rows::new(commits), selected);
    }

    /// Lay out new commits. Under --fold-merges, their new merges start
    /// folded.
    pub fn refresh(&mut self, commits: &[Commit]) -> Result<(), String> {
        self.folds.refresh(Rows::new(commits))
    }

    /// Whether the choices wait for omitted history being read.
    pub fn reading(&self) -> bool {
        self.folds.reading()
    }

    pub fn loading(&self) -> bool {
        self.folds.loading()
    }

    /// Whether a reflog row belongs to a fold that `toggle` can flip.
    pub fn in_reflog_fold(&self, index: usize) -> bool {
        self.folds.in_reflog_fold(self.row(index))
    }

    /// Toggle a merge, or fold the innermost merge hiding an interior row.
    pub fn toggle_at(&mut self, index: usize, commits: &[Commit]) -> Result<bool, String> {
        let rows = Rows::new(commits);
        self.folds.toggle_at(rows.order().row(index), rows)
    }

    /// Fold or expand a merge. While omitted history is read, what a fold
    /// hides is unknown, so this flips the choice its marker shows.
    pub fn toggle(&mut self, index: usize, commits: &[Commit]) -> Result<(), String> {
        let rows = Rows::new(commits);
        self.folds.toggle(rows.order().row(index), rows)
    }

    /// Fold every merge that hides something, or expand all if they already
    /// are. Returns the selection, moved to its fold if that hides it.
    pub fn toggle_all(&mut self, selected: usize, commits: &[Commit]) -> Result<usize, String> {
        let rows = Rows::new(commits);
        let order = rows.order();
        (self.folds.toggle_all(order.row(selected), rows)).map(|row| order.row(row))
    }

    /// The row itself if shown, or the fold that hides it.
    pub fn shown_or_containing(&self, index: usize) -> usize {
        self.row(self.folds.shown_or_containing(self.row(index)))
    }

    /// Expand the folds hiding a row, now and once the history being read
    /// is applied, which may fold it anew.
    pub fn reveal(&mut self, index: usize, commits: &[Commit]) {
        let rows = Rows::new(commits);
        self.folds.reveal(rows.order().row(index), rows);
    }

    /// Apply omitted history once a background read completes, returning
    /// whether the folds and filters asked for are now shown, or why not.
    pub fn poll(&mut self, commits: &[Commit]) -> Option<Result<(), String>> {
        self.folds.poll(Rows::new(commits))
    }

    /// Why the requested folds and filters are not shown, if reading the
    /// history they need failed.
    pub fn status(&self) -> Result<(), String> {
        self.folds.status()
    }

    /// Wait for a background read, as if `poll` ran once it completed.
    pub fn settle(&mut self, commits: &[Commit]) -> Option<Result<(), String>> {
        self.folds.settle(Rows::new(commits))
    }

    pub fn filter_hidden(&self, index: usize, commit: &Commit) -> bool {
        self.folds.filter_hidden(self.row(index), commit)
    }

    pub fn hiding_type(&self, index: usize, commit: &Commit) -> Option<String> {
        self.folds.hiding_type(self.row(index), commit)
    }

    pub fn toggle_type(&mut self, kind: Option<&str>, commits: &[Commit]) -> Result<(), String> {
        self.folds.toggle_type(kind, Rows::new(commits))
    }

    pub fn toggle_merges(&mut self, commits: &[Commit]) -> Result<(), String> {
        self.folds.toggle_merges(Rows::new(commits))
    }

    /// Change the hidden types and whether merges are hidden, as a request.
    pub fn change_filters(
        &mut self,
        commits: &[Commit],
        change: impl FnOnce(&mut BTreeSet<String>, &mut bool),
    ) -> Result<(), String> {
        self.folds.change_filters(Rows::new(commits), change)
    }
}

/// Where each listed row is in Git's graph order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Order {
    reversed: bool,
    rows: usize,
}

impl Order {
    /// The row in Git's order at a listed index, or the listed index of a
    /// row: reversing is its own inverse. Others are out of range either way.
    fn row(self, index: usize) -> usize {
        if self.reversed && index < self.rows {
            self.rows - 1 - index
        } else {
            index
        }
    }
}

/// The Log's commits in Git's graph order, children before parents,
/// however the Log lists them.
#[derive(Clone, Copy)]
struct Rows<'a> {
    listed: &'a [Commit],
    reversed: bool,
}

impl<'a> Rows<'a> {
    fn new(listed: &'a [Commit]) -> Self {
        Self {
            listed,
            reversed: listed.iter().any(|commit| commit.traversal.reversed),
        }
    }

    fn order(self) -> Order {
        Order {
            reversed: self.reversed,
            rows: self.listed.len(),
        }
    }

    /// The commits as listed, for reflogs, which Git never reverses.
    fn listed(self) -> &'a [Commit] {
        debug_assert!(!self.reversed);
        self.listed
    }

    fn len(self) -> usize {
        self.listed.len()
    }

    fn get(self, row: usize) -> Option<&'a Commit> {
        (row < self.len()).then(|| &self.listed[self.order().row(row)])
    }

    fn first(self) -> Option<&'a Commit> {
        self.get(0)
    }

    fn iter(self) -> impl DoubleEndedIterator<Item = &'a Commit> + ExactSizeIterator + Clone + 'a {
        (0..self.len()).map(move |row| &self.listed[self.order().row(row)])
    }
}

impl std::ops::Index<usize> for Rows<'_> {
    type Output = Commit;
    fn index(&self, row: usize) -> &Commit {
        self.get(row).expect("row out of range")
    }
}

impl<'a> From<&'a [Commit]> for Rows<'a> {
    fn from(listed: &'a [Commit]) -> Self {
        Self::new(listed)
    }
}

/// A graph row upside down, as a reversed Log draws it.
fn flip(row: &str) -> String {
    row.chars()
        .map(|symbol| match symbol {
            '/' => '\\',
            '\\' => '/',
            '╱' => '╲',
            '╲' => '╱',
            '╭' => '╰',
            '╰' => '╭',
            '╮' => '╯',
            '╯' => '╮',
            '┴' => '┬',
            '┬' => '┴',
            other => other,
        })
        .collect()
}

pub struct Folds {
    reflog: Option<reflog::Folds>,
    repository: Option<git::Repository>,
    pub start_collapsed: bool,
    pub ascii_graph: bool,
    load_ancestry: AncestrySource,
    // The loaded revisions, which the omitted history is read for.
    revisions: Vec<Revision>,
    // While it covers only older revisions, as after a refresh, the Log is
    // laid out through it, keeping folds and filters applied.
    known: Option<Known>,
    // Of the loaded revisions that `known` does not cover.
    read: Read,
    // A row to keep shown once the history being read is applied.
    keep_shown: Option<String>,
    // An interior fold request waits until omitted ancestry can identify
    // its innermost enclosing merge safely.
    pending_fold: Option<String>,
    // Merges already offered to --fold-merges.
    seen: HashSet<String>,
    // The user's choices, which requests change and nothing undoes.
    collapsed: HashSet<String>,
    // Folds chosen for many merges at once, by --fold-merges or folding
    // all, before a layout showed which hide anything. Those that hide
    // nothing are dropped once one does.
    tentative: HashSet<String>,
    pub hidden_types: BTreeSet<String>,
    pub hide_merges: bool,
    view: View,
}

impl Default for Folds {
    fn default() -> Self {
        Self {
            reflog: None,
            repository: None,
            start_collapsed: false,
            ascii_graph: false,
            load_ancestry: Box::new(git::log_ancestry),
            revisions: Vec::new(),
            known: None,
            read: Read::Idle,
            keep_shown: None,
            pending_fold: None,
            seen: HashSet::new(),
            collapsed: HashSet::new(),
            tentative: HashSet::new(),
            hidden_types: BTreeSet::new(),
            hide_merges: false,
            view: View::default(),
        }
    }
}

/// What the Log shows, derived by `relayout` and replaced as a whole.
#[derive(Default)]
struct View {
    // Through the omitted history once it is read, and Git's loaded rows
    // until then.
    graph: Graph,
    layout: Layout,
    filtered: Option<Layout>,
    // The rows `filtered` hides, and the type hiding each merge whose
    // merged commits it all hides.
    hidden: Vec<bool>,
    merged_types: HashMap<usize, String>,
    hidden_count: usize,
    // Whether the choices wait for omitted history, and are shown
    // unfolded and unfiltered meanwhile.
    pending: bool,
    order: Order,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fold {
    None,
    // Folding this merge would hide at least one commit.
    Foldable,
    // Folded, hiding this many commits, including those of nested folds.
    Folded(usize),
    // Folded once the omitted history is read.
    Pending,
}

impl Folds {
    fn set_repository(&mut self, repository: Option<git::Repository>) {
        self.repository = repository.clone();
        self.load_ancestry = match repository {
            Some(repository) => Box::new(move |commits, known| {
                git::log_ancestry_at(commits, known, Some(&repository))
            }),
            None => Box::new(git::log_ancestry),
        };
    }

    fn visible(&self, index: usize) -> bool {
        self.shown_layout()
            .visible
            .get(index)
            .copied()
            .unwrap_or(true)
    }

    fn shown_layout(&self) -> &Layout {
        self.view.filtered.as_ref().unwrap_or(&self.view.layout)
    }

    /// Graph-only merge rows participate in layout, but not selection/search.
    fn graph_visible(&self, index: usize) -> bool {
        self.visible(index)
            || self.view.filtered.as_ref().is_some_and(|layout| {
                let unicode = self.unicode_shown();
                layout
                    .graphs
                    .height(unicode, index)
                    .is_some_and(|rows| rows > 0)
            })
    }

    /// A filtered junction still generates outgoing edges, even if it
    /// occupies no rows of its own.
    fn hidden_junction(&self, index: usize) -> bool {
        matches!(
            self.view.filtered.as_ref().map(|layout| &layout.graphs),
            Some(Drawing::Plan(plan))
                if plan.visible.get(index) == Some(&true)
                    && plan.trimmed.get(index) == Some(&true)
        )
    }

    fn hidden_count(&self) -> usize {
        self.view.hidden_count
    }

    /// The ASCII graph, whichever style the Log shows.
    #[cfg(test)]
    fn graph<'a>(&'a self, index: usize, commit: &'a Commit) -> &'a [String] {
        self.drawn(false, index).unwrap_or(&commit.graph)
    }

    fn display_graph<'a>(&'a self, index: usize, commit: &'a Commit) -> &'a [String] {
        self.drawn(self.unicode_shown(), index)
            .unwrap_or(&commit.graph)
    }

    /// The number of rows `display_graph` returns, without drawing them.
    fn display_height(&self, index: usize, commit: &Commit) -> usize {
        let unicode = self.unicode_shown();
        self.drawing(unicode)
            .and_then(|drawing| drawing.height(unicode, index))
            .unwrap_or(commit.graph.len())
    }

    fn unicode_shown(&self) -> bool {
        // Keep Git's connectivity until its omitted ancestry is read.
        !(self.ascii_graph || self.view.graph.unknown_below.is_some() || self.partly_read())
    }

    /// The redrawn graph, or `None` where Git's graph is shown unchanged.
    fn drawing(&self, unicode: bool) -> Option<&Drawing> {
        let layout = self.shown_layout();
        (unicode || !layout.git_ascii).then_some(&layout.graphs)
    }

    fn drawn(&self, unicode: bool, index: usize) -> Option<&[String]> {
        self.drawing(unicode)?.rows(unicode, index)
    }

    fn fold(&self, index: usize) -> Fold {
        self.view
            .layout
            .folds
            .get(index)
            .copied()
            .unwrap_or(Fold::None)
    }

    fn marker(&self, index: usize) -> Option<&'static str> {
        match self.fold(index) {
            Fold::None => None,
            Fold::Foldable => Some(
                self.reflog
                    .as_ref()
                    .map_or("▼", |folds| folds.expanded_marker(index)),
            ),
            Fold::Folded(_) | Fold::Pending => Some("▶"),
        }
    }

    fn label(&self, index: usize) -> String {
        if let Some(folds) = &self.reflog {
            return folds.label(index);
        }
        match self.fold(index) {
            Fold::Folded(count) => format!(
                " · {count} merged commit{}",
                if count == 1 { "" } else { "s" }
            ),
            _ => String::new(),
        }
    }

    fn install_reflog(
        &mut self,
        mut prepared: PreparedReflog,
        commits: Rows<'_>,
        selected: Option<usize>,
    ) {
        if let Some(previous) = &self.reflog {
            let mut changed = prepared
                .folds
                .inherit_expanded(previous, &self.view.layout.visible);
            if let Some(row) = selected.filter(|&row| !prepared.layout.visible[row]) {
                prepared.folds.reveal(row);
                changed = true;
            }
            if changed {
                prepared.layout = prepared.folds.layout(commits.listed());
            }
        }
        self.view = View {
            layout: prepared.layout,
            ..View::default()
        };
        self.reflog = Some(prepared.folds);
    }

    /// Lay out new commits. Under --fold-merges, their new merges start
    /// folded.
    fn refresh(&mut self, commits: Rows<'_>) -> Result<(), String> {
        if commits
            .first()
            .is_some_and(|c| matches!(c.annotation, Some(git::Annotation::Reflog(_))))
        {
            let folds = reflog::Folds::new(commits.listed(), self.repository.as_ref());
            self.view = View {
                layout: folds.layout(commits.listed()),
                ..View::default()
            };
            self.reflog = Some(folds);
            return Ok(());
        }
        self.reflog = None;
        self.relayout(commits);
        self.status()
    }

    /// Why the choices are not shown, unless they are or wait for `READING`.
    fn status(&self) -> Result<(), String> {
        match &self.read {
            Read::Failed(error) if self.view.pending => Err(error.clone()),
            _ => Ok(()),
        }
    }

    /// Whether the choices wait for omitted history being read.
    fn reading(&self) -> bool {
        self.view.pending && self.loading()
    }

    fn loading(&self) -> bool {
        matches!(self.read, Read::Running(_))
    }

    /// Whether only the history of older revisions is read, as after a
    /// refresh until newer ones are.
    fn partly_read(&self) -> bool {
        (self.known.as_ref()).is_some_and(|known| known.rows.len() < self.revisions.len())
    }

    /// Prepare a request: lay out commits that are not yet, and retry a
    /// failed read, as each request is explicit. A failure shows the Log
    /// unfolded, so folds start from that.
    fn prepare_request(&mut self, commits: Rows<'_>) {
        let failed = matches!(self.read, Read::Failed(_));
        if failed {
            self.collapsed.clear();
            self.tentative.clear();
            self.read = Read::Idle;
        }
        if failed || self.view.graph.rows != commits.len() {
            self.relayout(commits);
        }
    }

    /// Whether a reflog row belongs to a fold that `toggle` can flip.
    fn in_reflog_fold(&self, index: usize) -> bool {
        self.reflog
            .as_ref()
            .is_some_and(|folds| folds.contains(index))
    }

    /// Toggle a merge, or fold the innermost merge hiding an interior row.
    fn toggle_at(&mut self, index: usize, commits: Rows<'_>) -> Result<bool, String> {
        self.pending_fold = None;
        let Some(commit) = commits.get(index) else {
            return Ok(false);
        };
        if commit.parents.len() > 1 || self.reflog.is_some() {
            return self.toggle(index, commits).map(|()| true);
        }
        // Retry a failed read only once there is a merge to act on, so a
        // key that does nothing keeps the choices that a refresh may apply.
        if self.view.graph.rows != commits.len() {
            self.relayout(commits);
        }
        match self.merge_around(index, commits) {
            None => Ok(false),
            Some(MergeAround::Unread) => {
                self.prepare_request(commits);
                self.keep_shown = None;
                self.pending_fold = Some(commit.hash.clone());
                self.relayout(commits);
                self.status().map(|()| true)
            }
            Some(MergeAround::Row(merge)) => self.toggle(merge, commits).map(|()| true),
        }
    }

    /// The merge to fold from an interior row, given a current layout.
    fn merge_around(&self, index: usize, commits: Rows<'_>) -> Option<MergeAround> {
        let graph = &self.view.graph;
        if commits.get(index)?.kind != CommitKind::Revision || graph.on_trunk(index, commits) {
            return None;
        }
        if graph.unknown_below.is_some() {
            return merges(commits).next().map(|_| MergeAround::Unread);
        }
        self.enclosing_merge(index, commits).map(MergeAround::Row)
    }

    fn enclosing_merge(&self, index: usize, commits: Rows<'_>) -> Option<usize> {
        let graph = &self.view.graph;
        // Toggling clears the choices of a failed read, which it shows unfolded.
        let failed = matches!(self.read, Read::Failed(_));
        let mut descendants = vec![false; graph.parents.len()];
        *descendants.get_mut(index)? = true;
        // Parents before children visits an inner merge before any enclosing
        // merge, regardless of how Git interleaves their rows on screen.
        for &node in graph.order.iter().rev() {
            descendants[node] |= graph.parents[node]
                .iter()
                .any(|&(parent, _)| descendants[parent]);
            if node >= commits.len()
                || (!failed && self.collapsed.contains(&commits[node].hash))
                || commits[node].parents.len() < 2
            {
                continue;
            }
            let side = graph.parents[node]
                .iter()
                .any(|&(parent, side)| side && descendants[parent]);
            let mainline = graph.parents[node]
                .iter()
                .any(|&(parent, side)| !side && descendants[parent]);
            if side && !mainline {
                return Some(node);
            }
        }
        None
    }

    /// Fold or expand a merge. While omitted history is read, what a fold
    /// hides is unknown, so this flips the choice its marker shows.
    fn toggle(&mut self, index: usize, commits: Rows<'_>) -> Result<(), String> {
        self.pending_fold = None;
        if let Some(folds) = &mut self.reflog {
            folds.toggle(index);
            self.view.layout = folds.layout(commits.listed());
            return Ok(());
        }
        let Some(commit) = commits.get(index).filter(|c| c.parents.len() > 1) else {
            return Ok(());
        };
        self.prepare_request(commits);
        // Folding asks to hide rows, which a refresh may have asked to keep.
        self.keep_shown = None;
        let hash = &commit.hash;
        self.tentative.remove(hash);
        let fold = if self.view.pending {
            !self.collapsed.contains(hash)
        } else {
            !matches!(self.fold(index), Fold::Folded(_))
        };
        if !fold {
            self.collapsed.remove(hash);
            self.relayout(commits);
            return self.status();
        }
        self.collapsed.insert(hash.clone());
        self.relayout(commits);
        if self.view.pending || matches!(self.fold(index), Fold::Folded(_)) {
            return self.status();
        }
        self.collapsed.remove(hash);
        self.relayout(commits);
        Err(if self.view.graph.merged_rows(index) {
            "Nothing to fold: other shown history reaches this merge's commits".into()
        } else {
            "No merged commits in this history; revision and path filters still apply".into()
        })
    }

    /// Fold every merge that hides something, or expand all if they already
    /// are. Returns the selection, moved to its fold if that hides it.
    fn toggle_all(&mut self, selected: usize, commits: Rows<'_>) -> Result<usize, String> {
        self.pending_fold = None;
        self.prepare_request(commits);
        self.keep_shown = None;
        let all: HashSet<_> = merges(commits).map(str::to_owned).collect();
        // While waiting, which merges hide something is unknown, so this
        // expands only when every merge's marker shows it folded.
        if self.view.pending && self.collapsed == all {
            self.collapsed.clear();
            self.tentative.clear();
            self.relayout(commits);
            return self.status().map(|()| selected);
        }
        let previous = std::mem::replace(&mut self.collapsed, all);
        self.tentative.clone_from(&self.collapsed);
        self.relayout(commits);
        if self.view.pending {
            return self.status().map(|()| selected);
        }
        let folded = (self.view.layout.folds.iter()).any(|f| matches!(f, Fold::Folded(_)));
        if !folded || self.collapsed == previous {
            self.collapsed = if folded { HashSet::new() } else { previous };
            self.relayout(commits);
            if !folded {
                return Err(
                    "No foldable merges in this history; revision and path filters still apply"
                        .to_owned(),
                );
            }
            return self.status().map(|()| selected);
        }
        Ok(self.shown_or_containing(selected))
    }

    /// The row itself if shown, or the fold that hides it.
    fn shown_or_containing(&self, index: usize) -> usize {
        if self.visible(index) {
            index
        } else {
            self.containing_fold(index).unwrap_or(index)
        }
    }

    /// Expand the folds hiding a row, now and once the history being read
    /// is applied, which may fold it anew.
    fn reveal(&mut self, index: usize, commits: Rows<'_>) {
        self.pending_fold = None;
        if let Some(folds) = &mut self.reflog {
            folds.reveal(index);
            self.view.layout = folds.layout(commits.listed());
            return;
        }
        if matches!(self.read, Read::Running(_)) {
            self.keep_shown = commits.get(index).map(|commit| commit.hash.clone());
        }
        while let Some(fold) = (self.view.layout.visible.get(index) == Some(&false))
            .then(|| self.containing_fold(index))
            .flatten()
        {
            self.collapsed.remove(&commits[fold].hash);
            self.tentative.remove(&commits[fold].hash);
            self.relayout(commits);
        }
    }

    /// Start reading the omitted history of revisions that `known` does
    /// not cover, which `poll` applies once the read completes.
    fn read_omitted_in_background(&mut self, commits: Rows<'_>) {
        let revisions: Vec<_> = commits.iter().collect();
        let read =
            (self.load_ancestry)(&revisions, self.known.as_ref().map_or(0, |k| k.rows.len()));
        let rows: HashSet<_> = commits.iter().map(|c| c.hash.clone()).collect();
        let known = self.known.as_ref().map(|known| known.ancestry.clone());
        let (sender, result) = std::sync::mpsc::channel();
        let cancel = git::Cancel::default();
        std::thread::spawn({
            let cancel = cancel.clone();
            move || {
                let read = read(&cancel).map(|ancestry| {
                    leading_to_rows(ancestry, |hash| {
                        rows.contains(hash) || known.as_ref().is_some_and(|k| k.contains_key(hash))
                    })
                });
                // Leave `receive` the only owner of the history it extends.
                drop(known);
                sender.send(read)
            }
        });
        self.read = Read::Running(Reading {
            rows: self.revisions.clone(),
            result,
            cancel,
        });
    }

    /// Apply omitted history once a background read completes, returning
    /// whether the folds and filters asked for are now shown, or why not.
    fn poll(&mut self, commits: Rows<'_>) -> Option<Result<(), String>> {
        use std::sync::mpsc::{RecvError, TryRecvError};
        let Read::Running(reading) = &mut self.read else {
            return None;
        };
        let result = match reading.result.try_recv() {
            Err(TryRecvError::Empty) => return None,
            Ok(result) => Ok(result),
            Err(TryRecvError::Disconnected) => Err(RecvError),
        };
        let rows = std::mem::take(&mut reading.rows);
        Some(self.receive(commits, rows, received(result)))
    }

    /// Wait for a background read, as if `poll` ran once it completed.
    fn settle(&mut self, commits: Rows<'_>) -> Option<Result<(), String>> {
        let Read::Running(reading) = &mut self.read else {
            return None;
        };
        let result = received(reading.result.recv());
        let rows = std::mem::take(&mut reading.rows);
        Some(self.receive(commits, rows, result))
    }

    fn receive(
        &mut self,
        commits: Rows<'_>,
        rows: Vec<Revision>,
        result: Result<Ancestry, String>,
    ) -> Result<(), String> {
        self.read = Read::Idle;
        match result {
            Ok(ancestry) => {
                let mut known = self.known.take().unwrap_or_else(|| Known {
                    rows: Vec::new(),
                    ancestry: Default::default(),
                });
                std::sync::Arc::make_mut(&mut known.ancestry).extend(ancestry);
                known.rows = rows;
                // Revisions may have changed while it was read.
                self.known = known.within(&self.revisions);
            }
            Err(error) => {
                self.known = None;
                self.read = Read::Failed(error);
            }
        }
        let pending_fold = self.pending_fold.take();
        self.relayout(commits);
        if let Some(index) = (self.keep_shown.take())
            .and_then(|hash| commits.iter().position(|commit| commit.hash == hash))
        {
            self.reveal(index, commits);
        }
        if let Some(index) =
            pending_fold.and_then(|hash| commits.iter().position(|commit| commit.hash == hash))
        {
            if let Read::Failed(error) = &self.read {
                return Err(error.clone());
            }
            self.toggle_at(index, commits)?;
        }
        self.status()
    }

    /// Derive the view from the commits, the omitted history and the
    /// choices. Without the ancestry of commits a filter omitted, a fold
    /// could hide commits that other history reaches through them, so the
    /// choices wait for it before hiding anything.
    fn relayout(&mut self, commits: Rows<'_>) {
        let revisions: Vec<_> = commits
            .iter()
            .filter(|c| c.kind == CommitKind::Revision)
            .map(|c| {
                (
                    c.hash.clone(),
                    c.parents.clone(),
                    c.traversal.first_parent_only,
                )
            })
            .collect();
        if revisions != self.revisions {
            // A read whose revisions are still the oldest is extended once
            // it completes, so frequent refreshes cannot keep restarting
            // it. A read of other revisions is cancelled, and a failed one
            // retried once needed.
            if !matches!(&self.read, Read::Running(reading)
                if kept_rows(&reading.rows, &revisions).is_some())
            {
                self.read = Read::Idle;
            }
            self.known = self.known.take().and_then(|known| known.within(&revisions));
            self.revisions = revisions;
        }
        // Extend history that was read, as the same filter likely omits
        // some around new revisions too.
        if self.partly_read() && matches!(self.read, Read::Idle) {
            self.read_omitted_in_background(commits);
        }
        let hashes: HashSet<_> = commits.iter().map(|c| c.hash.as_str()).collect();
        if self
            .pending_fold
            .as_ref()
            .is_some_and(|hash| !hashes.contains(hash.as_str()))
        {
            self.pending_fold = None;
        }
        for chosen in [&mut self.collapsed, &mut self.tentative, &mut self.seen] {
            chosen.retain(|hash| hashes.contains(hash.as_str()));
        }
        if self.start_collapsed {
            for hash in merges(commits) {
                if self.seen.insert(hash.to_owned()) {
                    self.collapsed.insert(hash.to_owned());
                    self.tentative.insert(hash.to_owned());
                }
            }
        }

        let graph = Graph::new(commits, self.known.as_ref().map(|known| &*known.ancestry));
        let mut layout = Layout::new(&graph, commits, &self.collapsed);
        // Folds read omitted history, except those of many merges at once
        // whose side parents a filter omitted, as under --first-parent:
        // that could walk the whole repository.
        let pending = graph.unknown_below.is_some()
            && (self.pending_fold.is_some()
                || layout.visible.contains(&false)
                || !self.hidden_types.is_empty()
                || self.hide_merges
                || self
                    .collapsed
                    .iter()
                    .any(|hash| !self.tentative.contains(hash) || graph.loaded_side(hash)));
        let unicode = graph.unknown_below.is_some() && !self.ascii_graph;
        if (pending || unicode) && self.known.is_none() && matches!(self.read, Read::Idle) {
            self.read_omitted_in_background(commits);
        }
        if pending {
            layout = Layout::new(&graph, commits, &HashSet::new());
            // A failed read leaves nothing to wait for.
            if !matches!(self.read, Read::Failed(_)) {
                for hash in &self.collapsed {
                    if let Some(&row) = graph.index.get(hash) {
                        layout.folds[row] = Fold::Pending;
                    }
                }
            }
        } else if !self.partly_read() && !self.tentative.is_empty() {
            // Merges folded together stay so if hidden inside another fold.
            // What new merges hide may be unread, so keep their folds until
            // it is.
            let before = self.collapsed.len();
            self.collapsed.retain(|hash| {
                !self.tentative.contains(hash)
                    || !graph.index.get(hash).is_some_and(|&i| {
                        layout.visible[i] && !matches!(layout.folds[i], Fold::Folded(_))
                    })
            });
            self.tentative.clear();
            // Expanding a fold that hides nothing shows the same rows, but
            // can change which other merges are foldable.
            if self.collapsed.len() != before {
                layout = Layout::new(&graph, commits, &self.collapsed);
            }
        }
        self.view = View {
            graph,
            layout,
            filtered: None,
            hidden: Vec::new(),
            merged_types: HashMap::new(),
            hidden_count: 0,
            pending,
            order: commits.order(),
        };
        if !pending {
            self.apply_filter(commits);
        }
        if self.view.filtered.is_none() && (self.unicode_shown() || !self.view.layout.git_ascii) {
            self.view.layout.graphs = self.view.layout.draw_all(&self.view.graph, commits);
        }
    }

    fn filter_hidden(&self, index: usize, commit: &Commit) -> bool {
        if self.view.filtered.is_some() {
            return self.view.hidden.get(index) == Some(&true);
        }
        self.hidden_itself(index, commit)
    }

    /// The hidden type to show to reveal a row the filters hide.
    fn hiding_type(&self, index: usize, commit: &Commit) -> Option<String> {
        commit_type(commit)
            .filter(|kind| self.hidden_types.contains(kind.as_ref()))
            .map(Cow::into_owned)
            .or_else(|| self.view.merged_types.get(&index).cloned())
    }

    /// Whether the filters hide a row by its own subject or parents, until
    /// they are applied. Branch points stay as context meanwhile.
    fn hidden_itself(&self, index: usize, commit: &Commit) -> bool {
        self.reflog.is_none()
            && !self.stands_in(index)
            && (self.merge_filtered(commit)
                || (!self.view.graph.branch_point(index) && self.type_filtered(commit)))
    }

    /// A shown folded merge stands in for its hidden side history and is
    /// where `z` expands it, so filters leave it in place.
    fn stands_in(&self, index: usize) -> bool {
        self.view.layout.visible.get(index) == Some(&true)
            && matches!(self.fold(index), Fold::Folded(_))
    }

    fn merge_filtered(&self, commit: &Commit) -> bool {
        self.hide_merges && commit.kind == CommitKind::Revision && commit.parents.len() > 1
    }

    /// Commits labelled with refs stay as context.
    fn type_filtered(&self, commit: &Commit) -> bool {
        commit.decorations.is_empty()
            && commit_type(commit).is_some_and(|kind| self.hidden_types.contains(kind.as_ref()))
    }

    /// The type to hide a merge by when the filters hide every commit it
    /// merged, so it stands for nothing shown. Its own subject must have a
    /// hidden type or none, as merges often get Git's untyped subjects.
    /// Like other commits, it stays as context at refs.
    fn merged_type(&self, merge: usize, commits: Rows<'_>, hidden: &[bool]) -> Option<String> {
        let commit = &commits[merge];
        let graph = &self.view.graph;
        if commit.kind != CommitKind::Revision
            || commit.parents.len() < 2
            || !commit.decorations.is_empty()
            || commit_type(commit).is_some_and(|kind| !self.hidden_types.contains(kind.as_ref()))
        {
            return None;
        }
        // Stop where another part of the graph also reaches the side history.
        // A junction belongs to this merge if every incoming edge is one of
        // its side edges or comes from a commit already reached through them.
        let mut todo: Vec<_> = graph.parents[merge]
            .iter()
            .filter(|(_, side)| *side)
            .map(|&(parent, _)| parent)
            .collect();
        let mut side_edges = HashMap::new();
        let mut kind = None;
        while let Some(node) = todo.pop() {
            if graph.branch_point(node) {
                let reached = side_edges.entry(node).or_insert(0);
                *reached += 1;
                if *reached < graph.child_counts[node] {
                    continue;
                }
            }
            if node < graph.rows {
                if !hidden[node] {
                    return None;
                }
                kind = kind.or_else(|| {
                    commit_type(&commits[node])
                        .filter(|kind| self.hidden_types.contains(kind.as_ref()))
                        .map(Cow::into_owned)
                        .or_else(|| self.view.merged_types.get(&node).cloned())
                });
            }
            todo.extend(graph.parents[node].iter().map(|&(parent, _)| parent));
        }
        kind
    }

    fn toggle_type(&mut self, kind: Option<&str>, commits: Rows<'_>) -> Result<(), String> {
        let kind = kind
            .map(|kind| normalize_type(kind).ok_or_else(|| format!("invalid commit type {kind:?}")))
            .transpose()?;
        self.change_filters(commits, |types, merges| match kind {
            Some(kind) => {
                if !types.remove(kind.as_ref()) {
                    types.insert(kind.into_owned());
                }
            }
            None => {
                types.clear();
                *merges = false;
            }
        })
    }

    fn toggle_merges(&mut self, commits: Rows<'_>) -> Result<(), String> {
        self.change_filters(commits, |_, merges| *merges = !*merges)
    }

    /// Change the hidden types and whether merges are hidden, as a request.
    fn change_filters(
        &mut self,
        commits: Rows<'_>,
        change: impl FnOnce(&mut BTreeSet<String>, &mut bool),
    ) -> Result<(), String> {
        self.prepare_request(commits);
        change(&mut self.hidden_types, &mut self.hide_merges);
        self.relayout(commits);
        self.status()
    }

    fn apply_filter(&mut self, commits: Rows<'_>) {
        if self.hidden_types.is_empty() && !self.hide_merges {
            return;
        }
        let mut layout = self.view.layout.clone();
        let rows = commits.len();
        let mut hidden = vec![false; rows];
        let mut merge_filtered = vec![false; rows];
        if self.reflog.is_none() {
            // Parents first, so a merge sees which of its commits are hidden.
            let order = self.view.graph.order.iter().rev();
            for &index in order.filter(|&&node| node < rows) {
                let commit = &commits[index];
                if !self.stands_in(index) {
                    merge_filtered[index] = self.merge_filtered(commit);
                    hidden[index] = merge_filtered[index] || self.type_filtered(commit);
                }
                if hidden[index] {
                    continue;
                }
                if let Some(kind) = self.merged_type(index, commits, &hidden) {
                    hidden[index] = true;
                    self.view.merged_types.insert(index, kind);
                }
            }
            self.keep_shown_forks(&mut hidden, &merge_filtered);
            // Keep the newest commit rather than hide them all, so that there
            // is always one to select.
            let shown = || (0..rows).filter(|&index| layout.visible[index]);
            if shown().all(|index| hidden[index]) {
                if let Some(newest) = shown().next() {
                    hidden[newest] = false;
                    self.view.merged_types.remove(&newest);
                }
            }
        }
        for (index, commit) in commits.iter().enumerate() {
            self.view.hidden_count += usize::from(hidden[index]);
            if self.view.merged_types.contains_key(&index) {
                // Drawn without the lane of the commits it merged.
                layout.folded[index] = true;
                layout.visible[index] = false;
            }
            // Keep merge junctions in the drawing even when their text is
            // filtered out. Merge folds still control branch visibility.
            layout.visible[index] &= !hidden[index] || commit.parents.len() > 1;
        }
        // A filtered junction keeps only its incoming routing rows; outgoing
        // edges are attached to the next row.
        let graph = &self.view.graph;
        let reached = Layout::with_folds(graph, &layout.folded).1;
        layout.graphs = layout.draw(graph, commits, &layout.folded, &reached, &hidden);
        layout.git_ascii = false;
        for (visible, &hidden) in layout.visible.iter_mut().zip(&hidden) {
            *visible &= !hidden;
        }
        self.view.hidden = hidden;
        self.view.filtered = Some(layout);
    }

    /// Show the branch points hidden by type where shown lanes fork, as
    /// where they branch off. The lane of a merge drawn without its side
    /// history, as when folded, leads nowhere.
    fn keep_shown_forks(&mut self, hidden: &mut [bool], merge_filtered: &[bool]) {
        let graph = &self.view.graph;
        let mut children = vec![Vec::new(); graph.parents.len()];
        for (child, parents) in graph.parents.iter().enumerate() {
            for &(parent, side) in parents {
                children[parent].push((child, side));
            }
        }
        // Whether a node leads to a shown row, children first.
        let mut shown = vec![false; graph.parents.len()];
        for &node in &graph.order {
            let lanes = (children[node].iter())
                .filter(|&&(child, side)| {
                    shown[child]
                        && !(side
                            && (self.view.layout.folded.get(child) == Some(&true)
                                || self.view.merged_types.contains_key(&child)))
                })
                .count();
            if node < graph.rows
                && hidden[node]
                && !merge_filtered[node]
                && graph.branch_point(node)
                && lanes > 1
            {
                hidden[node] = false;
                self.view.merged_types.remove(&node);
            }
            shown[node] =
                lanes > 0 || (node < graph.rows && self.view.layout.visible[node] && !hidden[node]);
        }
    }

    /// The nearest shown fold whose side history leads to a hidden row.
    fn containing_fold(&self, index: usize) -> Option<usize> {
        self.view.layout.owners.get(index).copied().flatten()
    }
}

/// Conventional Commit prefix, taken only from the subject of a revision.
/// Custom ASCII types, consecutive scope groups, and preceding issue references
/// are supported, so any one-word prefix, such as `Note:` or `WIP:`, counts as a type.
pub fn commit_type(commit: &Commit) -> Option<std::borrow::Cow<'_, str>> {
    commit_type_prefix(commit).and_then(normalize_type)
}

/// The recognized type as written in the subject, before alias normalization.
pub fn commit_type_prefix(commit: &Commit) -> Option<&str> {
    if commit.kind != CommitKind::Revision {
        return None;
    }
    subject_type_prefix(&commit.subject)
}

/// Recognize a type in a subject, including subjects carried by reflog actions.
pub fn subject_type_prefix(subject: &str) -> Option<&str> {
    let (prefix, description) = subject.split_once(": ")?;
    if description.is_empty() || prefix.contains(['\n', '\r']) {
        return None;
    }
    let prefix = prefix.strip_suffix('!').unwrap_or(prefix);
    let kind = if let Some(scope_start) = prefix.find('(') {
        let (kind, mut scopes) = prefix.split_at(scope_start);
        while !scopes.is_empty() {
            let (scope, rest) = scopes.strip_prefix('(')?.split_once(')')?;
            if scope.is_empty() || scope.contains('(') {
                return None;
            }
            scopes = rest;
        }
        kind
    } else {
        prefix
    };
    let kind = if let Some((kind, issues)) = kind.split_once(' ') {
        // Accept project extensions such as `test #234(failing):` and
        // `fix #233 #234:` without treating arbitrary prose as a type.
        if issues.is_empty()
            || !issues.split(' ').all(|issue| {
                issue.strip_prefix('#').is_some_and(|number| {
                    !number.is_empty() && number.bytes().all(|c| c.is_ascii_digit())
                })
            })
        {
            return None;
        }
        kind
    } else {
        kind
    };
    normalize_type(kind).map(|_| kind)
}

/// Validate a filter type and use the same aliases in the CLI and TUI.
pub fn normalize_type(kind: &str) -> Option<std::borrow::Cow<'_, str>> {
    use std::borrow::Cow;
    if !kind.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        || !kind.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return None;
    }
    let lowercase = if kind.bytes().any(|c| c.is_ascii_uppercase()) {
        Cow::Owned(kind.to_ascii_lowercase())
    } else {
        Cow::Borrowed(kind)
    };
    Some(match lowercase.as_ref() {
        "doc" => Cow::Borrowed("docs"),
        "tests" => Cow::Borrowed("test"),
        "feature" => Cow::Borrowed("feat"),
        _ => lowercase,
    })
}

/// The byte position of a Conventional Commit's explicit breaking-change marker.
pub fn subject_breaking_marker(subject: &str) -> Option<usize> {
    subject_type_prefix(subject)?;
    let prefix = subject.split_once(": ")?.0;
    prefix.ends_with('!').then(|| prefix.len() - 1)
}

fn received(
    result: Result<Result<Ancestry, String>, std::sync::mpsc::RecvError>,
) -> Result<Ancestry, String> {
    result.unwrap_or_else(|_| Err("could not read ancestry for merge folding".into()))
}

/// The omitted commits that lead to a row, or to a commit `leads` says
/// does. The rest, such as the history of a branch that diverged before the
/// oldest row, connect no rows, and would otherwise enlarge every layout.
fn leading_to_rows(mut ancestry: Ancestry, leads: impl Fn(&str) -> bool) -> Ancestry {
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    for (hash, parents) in &ancestry {
        for parent in parents {
            children.entry(parent).or_default().push(hash);
        }
    }
    let mut todo: Vec<_> = children
        .keys()
        .copied()
        .filter(|&hash| leads(hash))
        .collect();
    let mut leading = HashSet::new();
    while let Some(hash) = todo.pop() {
        for &child in children.get(hash).into_iter().flatten() {
            if leading.insert(child) {
                todo.push(child);
            }
        }
    }
    let leading: HashSet<String> = leading.into_iter().map(str::to_owned).collect();
    ancestry.retain(|hash, _| leading.contains(hash));
    ancestry
}

/// Whether Git's graph has lanes besides the node on the last row's line.
/// Those lead to parents Git would show but did not load, as under a count
/// limit: once every shown commit is loaded, every lane has ended.
fn lanes_open_below(commits: Rows<'_>) -> bool {
    let Some(last) = commits.iter().rfind(|c| c.kind == CommitKind::Revision) else {
        return false;
    };
    last.graph.last().is_some_and(|line| {
        cells(line)
            .iter()
            .any(|&(symbol, _)| matches!(symbol, '|' | '/' | '\\'))
    })
}

/// Which merge folding an interior row would fold.
enum MergeAround {
    Row(usize),
    /// Finding it, if there is one, takes reading omitted history.
    Unread,
}

fn merges(commits: Rows<'_>) -> impl Iterator<Item = &str> {
    commits
        .iter()
        .filter(|c| c.kind == CommitKind::Revision && c.parents.len() > 1)
        .map(|c| c.hash.as_str())
}

/// The loaded rows, then the commits a filter omitted between them, whose
/// parent links come from the ancestry walk.
#[derive(Default)]
struct Graph {
    rows: usize,
    index: HashMap<String, usize>,
    // Each parent, and whether it is a side parent.
    parents: Vec<Vec<(usize, bool)>>,
    // Children before parents.
    order: Vec<usize>,
    tips: Vec<bool>,
    // Nodes with multiple children anchor the points where history forks.
    child_counts: Vec<usize>,
    // The first row with a parent that is neither loaded nor known to be
    // irrelevant. Omitted commits may connect it to any row below it.
    unknown_below: Option<usize>,
    // Nodes from here on are parents Git left unloaded below a count limit.
    // Their lanes continue past the last row, as in Git's graph.
    open_from: usize,
}

impl Graph {
    fn new(commits: Rows<'_>, ancestry: Option<&Ancestry>) -> Self {
        let mut index: HashMap<String, usize> = commits
            .iter()
            .enumerate()
            .map(|(i, c)| (c.hash.clone(), i))
            .collect();
        let rows = commits.len();
        let mut nodes = rows;
        for hash in ancestry.into_iter().flat_map(|a| a.keys()) {
            index.entry(hash.clone()).or_insert_with(|| {
                nodes += 1;
                nodes - 1
            });
        }
        // The ancestry walk stops below the oldest row, whose parents
        // cannot lead back to any row.
        let boundary: HashSet<_> = commits
            .iter()
            .rfind(|c| c.kind == CommitKind::Revision)
            .into_iter()
            .flat_map(|c| c.graph_parents())
            .collect();
        let open_below = lanes_open_below(commits);
        let open_from = nodes;
        // Kept apart from `index`, so omitted commits do not link to them.
        let mut open: HashMap<&str, usize> = HashMap::new();
        let mut unknown_below = None;
        let mut parents = vec![Vec::new(); nodes];
        for (row, commit) in commits.iter().enumerate() {
            for (slot, parent) in commit.graph_parents().iter().enumerate() {
                if let Some(&node) = index.get(parent) {
                    parents[row].push((node, slot > 0));
                    continue;
                }
                if ancestry.is_none() && !boundary.contains(parent) {
                    unknown_below = unknown_below.or(Some(row));
                }
                if open_below {
                    let node = *open.entry(parent).or_insert_with(|| {
                        parents.push(Vec::new());
                        parents.len() - 1
                    });
                    parents[row].push((node, slot > 0));
                }
            }
        }
        let nodes = parents.len();
        let first_parent_only = commits
            .iter()
            .any(|commit| commit.traversal.first_parent_only);
        for (hash, links) in ancestry.into_iter().flatten() {
            let node = index[hash];
            if node >= rows {
                let links = if first_parent_only {
                    &links[..links.len().min(1)]
                } else {
                    links.as_slice()
                };
                // Mark side parents before dropping those that lead to no
                // row, which may include the first parent.
                parents[node] = links
                    .iter()
                    .enumerate()
                    .filter_map(|(slot, parent)| Some((*index.get(parent)?, slot > 0)))
                    .collect();
            }
        }
        // Tips are the rows no other row reaches.
        let below = reachable(&parents, parents[..rows].iter().flatten().map(|&(p, _)| p));
        let tips = below[..rows].iter().map(|&below| !below).collect();
        let mut incoming = vec![0usize; nodes];
        for &(parent, _) in parents.iter().flatten() {
            incoming[parent] += 1;
        }
        let child_counts = incoming.clone();
        let mut todo: Vec<_> = (0..nodes).filter(|&n| incoming[n] == 0).collect();
        let mut order = Vec::with_capacity(nodes);
        while let Some(node) = todo.pop() {
            order.push(node);
            for &(parent, _) in &parents[node] {
                incoming[parent] -= 1;
                if incoming[parent] == 0 {
                    todo.push(parent);
                }
            }
        }
        Self {
            rows,
            index,
            parents,
            order,
            tips,
            child_counts,
            unknown_below,
            open_from,
        }
    }

    /// The trunk follows first parents from the first revision in the log.
    fn on_trunk(&self, index: usize, commits: Rows<'_>) -> bool {
        let Some(mut node) = commits
            .iter()
            .position(|commit| commit.kind == CommitKind::Revision)
        else {
            return false;
        };
        loop {
            if node == index {
                return true;
            }
            let Some(&(parent, _)) = self.parents[node].iter().find(|&&(_, side)| !side) else {
                return false;
            };
            node = parent;
        }
    }

    /// Colour whole first-parent chains before projecting folds and filters.
    /// Earlier tips claim shared ancestors first; side histories keep their own
    /// colour until joining a chain that already owns the ancestor.
    fn first_parent_colours(&self, commits: Rows<'_>, git: &[Option<usize>]) -> Vec<usize> {
        let mut colours = vec![None; self.parents.len()];
        let mut used = HashSet::new();
        let mut fallback = 0;
        let starts = commits
            .iter()
            .enumerate()
            .filter(|(_, commit)| commit.kind == CommitKind::Revision)
            .map(|(row, _)| row)
            .chain(self.order.iter().copied());
        for start in starts {
            let mut chain = Vec::new();
            let mut node = start;
            while colours[node].is_none() {
                chain.push(node);
                let Some(&(parent, _)) = self.parents[node].iter().find(|&&(_, side)| !side) else {
                    break;
                };
                node = parent;
            }
            if chain.is_empty() {
                continue;
            }
            // Retain Git's colour choices when they do not break continuity
            // or give two chains the same colour. Cycle once the palette fills.
            let colour = chain
                .iter()
                .filter_map(|&row| git.get(row).copied().flatten())
                .find(|colour| !used.contains(colour))
                .unwrap_or_else(|| {
                    for _ in 0..PALETTE.len() {
                        let colour = fallback % PALETTE.len();
                        fallback += 1;
                        if !used.contains(&colour) {
                            return colour;
                        }
                    }
                    let colour = fallback % PALETTE.len();
                    fallback += 1;
                    colour
                });
            used.insert(colour);
            for row in chain {
                colours[row] = Some(colour);
            }
        }
        colours.into_iter().map(Option::unwrap).collect()
    }

    /// Count distinct hidden rows reached through a merge's side history,
    /// including rows shared with other folds and inside nested folds.
    fn hidden_side_count(&self, merge: usize, reached: &[bool]) -> usize {
        let mut todo: Vec<_> = self.parents[merge]
            .iter()
            .filter(|(_, side)| *side)
            .map(|&(parent, _)| parent)
            .collect();
        let mut visited = HashSet::new();
        let mut rows = 0;
        while let Some(node) = todo.pop() {
            if reached[node] || !visited.insert(node) {
                continue;
            }
            if node < self.rows {
                rows += 1;
            }
            todo.extend(self.parents[node].iter().map(|&(parent, _)| parent));
        }
        rows
    }

    /// Whether a merge has a side parent among the loaded rows.
    fn loaded_side(&self, hash: &str) -> bool {
        self.index.get(hash).is_some_and(|&merge| {
            (self.parents[merge].iter()).any(|&(parent, side)| side && parent < self.rows)
        })
    }

    fn branch_point(&self, node: usize) -> bool {
        self.child_counts.get(node).is_some_and(|&count| count > 1)
    }

    /// Whether a merge brought in any row: one its side parents reach but
    /// its first parent does not.
    fn merged_rows(&self, merge: usize) -> bool {
        let reach = |side| {
            let starts = self.parents[merge].iter().filter(move |p| p.1 == side);
            reachable(&self.parents, starts.map(|&(parent, _)| parent))
        };
        let (mainline, side) = (reach(false), reach(true));
        (0..self.rows).any(|row| side[row] && !mainline[row])
    }
}

fn reachable(parents: &[Vec<(usize, bool)>], starts: impl Iterator<Item = usize>) -> Vec<bool> {
    let mut seen = vec![false; parents.len()];
    let mut todo: Vec<_> = starts.collect();
    while let Some(node) = todo.pop() {
        if !std::mem::replace(&mut seen[node], true) {
            todo.extend(parents[node].iter().map(|&(parent, _)| parent));
        }
    }
    seen
}

/// Which shown rows, if any, reach a node through unfolded edges. A row
/// reached only by one merge's side parents is hidden by folding it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    None,
    One { row: usize, side: bool },
    Many,
}

impl Reach {
    fn join(self, other: Reach) -> Reach {
        match (self, other) {
            (Reach::None, reach) | (reach, Reach::None) => reach,
            (a, b) if a == b => a,
            _ => Reach::Many,
        }
    }
}

#[derive(Clone, Default)]
struct GraphRows {
    ascii: Vec<String>,
    unicode: Vec<String>,
}

impl GraphRows {
    fn get(&self, unicode: bool) -> &Vec<String> {
        if unicode {
            &self.unicode
        } else {
            &self.ascii
        }
    }
}

#[derive(Clone, Default)]
struct Layout {
    visible: Vec<bool>,
    // The fold containing each hidden row.
    owners: Vec<Option<usize>>,
    folds: Vec<Fold>,
    // The folds drawn, without those that hide nothing.
    folded: Vec<bool>,
    graphs: Drawing,
    // Git's own graph is exact while every row is shown.
    git_ascii: bool,
}

impl Layout {
    fn new(graph: &Graph, commits: Rows<'_>, collapsed: &HashSet<String>) -> Self {
        let mut folded: Vec<_> = commits
            .iter()
            .map(|c| c.parents.len() > 1 && collapsed.contains(&c.hash))
            .collect();
        let mut layout = Self::with_folds(graph, &folded).0;
        layout.unfold_idle_merges(&mut folded);
        // The ASCII option retains Git's exact original layout.
        layout.git_ascii = !layout.visible.contains(&false);
        layout.folded = folded;
        layout
    }

    /// Normalize drawing choices without changing the saved merge folds.
    fn unfold_idle_merges(&self, folded: &mut [bool]) {
        // A shown fold that hides nothing, such as one inside a fold that
        // was since expanded, stays chosen: folding another merge could
        // make it hide something again. It is drawn as a merge, though.
        // Following its side parents reaches only shown rows.
        for (row, folded) in folded.iter_mut().enumerate() {
            if *folded && self.visible[row] && self.folds[row] == Fold::None {
                *folded = false;
            }
        }
    }

    /// The layout without its redrawn graph, and which nodes shown rows reach.
    fn with_folds(graph: &Graph, folded: &[bool]) -> (Self, Vec<bool>) {
        let rows = graph.rows;
        let mut reach = vec![Reach::None; graph.parents.len()];
        let mut visible = vec![false; rows];
        let mut foldable = vec![false; rows];
        for &node in &graph.order {
            let inherited = if node < rows {
                // Unless omitted commits could reach this row too.
                if let Reach::One { row, side: true } = reach[node] {
                    foldable[row] |= graph.unknown_below.is_none_or(|unknown| node <= unknown);
                }
                if !graph.tips[node] && reach[node] == Reach::None {
                    continue;
                }
                visible[node] = true;
                None
            } else if reach[node] == Reach::None {
                continue;
            } else {
                Some(reach[node])
            };
            for &(parent, side) in &graph.parents[node] {
                let incoming = match inherited {
                    Some(reach) => reach,
                    None if folded[node] && side => continue,
                    None => Reach::One { row: node, side },
                };
                reach[parent] = reach[parent].join(incoming);
            }
        }
        let reached: Vec<_> = (0..graph.parents.len())
            .map(|node| {
                if node < rows {
                    visible[node]
                } else {
                    reach[node] != Reach::None
                }
            })
            .collect();
        // Each hidden commit belongs to the nearest shown fold whose side
        // history leads to it. Expanding that fold reveals it, or the
        // nested fold that contains it.
        let mut owners = vec![None::<usize>; graph.parents.len()];
        for &node in &graph.order {
            // A shown fold claims its side history; hidden history passes
            // its owner on to all its parents.
            let (owner, side_only) = if reached[node] {
                if !folded.get(node).copied().unwrap_or(false) {
                    continue;
                }
                (Some(node), true)
            } else {
                (owners[node], false)
            };
            for &(parent, side) in &graph.parents[node] {
                if (side || !side_only) && !reached[parent] {
                    owners[parent] = owners[parent].max(owner);
                }
            }
        }
        let folds = (0..rows)
            .map(|row| {
                if !visible[row] {
                    Fold::None
                } else if !folded[row] {
                    if foldable[row] {
                        Fold::Foldable
                    } else {
                        Fold::None
                    }
                } else {
                    // A fold hides something when its side history reaches
                    // a hidden row. Count those another fold owns as well.
                    match graph.hidden_side_count(row, &reached) {
                        0 => Fold::None,
                        count => Fold::Folded(count),
                    }
                }
            })
            .collect();
        owners.truncate(rows);
        let layout = Self {
            visible,
            owners,
            folds,
            folded: folded.to_vec(),
            graphs: Drawing::default(),
            git_ascii: false,
        };
        (layout, reached)
    }

    /// Redraw the graph over every shown row.
    fn draw_all(&self, graph: &Graph, commits: Rows<'_>) -> Drawing {
        let reached = Self::with_folds(graph, &self.folded).1;
        self.draw(graph, commits, &self.folded, &reached, &[])
    }

    /// Redraw the graph over the shown rows. ASCII keeps Git's lane colours;
    /// Unicode keeps first-parent colours through folds and filters.
    /// `trimmed` rows keep their routing rows but not their node.
    fn draw(
        &self,
        graph: &Graph,
        commits: Rows<'_>,
        folded: &[bool],
        reached: &[bool],
        trimmed: &[bool],
    ) -> Drawing {
        // Compute destinations parents first. Type-hidden loaded commits
        // preserve every unfolded parent; ancestry omitted by Git follows
        // first parents, matching the existing merge-fold projection.
        let mut leads: Vec<Vec<usize>> = vec![Vec::new(); graph.parents.len()];
        for &node in graph.order.iter().rev() {
            if (node < graph.rows && self.visible[node]) || node >= graph.open_from {
                leads[node].push(node);
            } else if reached[node] {
                for &(parent, side) in &graph.parents[node] {
                    if side && (node >= graph.rows || folded[node]) {
                        continue;
                    }
                    let parents = leads[parent].clone();
                    for row in parents {
                        if !leads[node].contains(&row) {
                            leads[node].push(row);
                        }
                    }
                }
            }
        }
        // A folded merge follows its first parent. Other edges pass
        // through omitted commits to the shown row they lead to, except one
        // above, as `--boundary` can list a commit before a child that leads
        // to it: a lane never gets there.
        let projected: Vec<Vec<usize>> = (0..commits.len())
            .map(|index| {
                let mut projected = Vec::new();
                for &(parent, side) in &graph.parents[index] {
                    if folded[index] && side {
                        continue;
                    }
                    for &row in &leads[parent] {
                        if row > index && !projected.contains(&row) {
                            projected.push(row);
                        }
                    }
                }
                projected
            })
            .collect();
        // Git colours each edge after the commit it leads to, so a lane
        // takes its row's colour. Git draws no edge into the first row or a
        // row directly below its child; those lanes use the palette instead.
        let mut colours: Vec<String> = PALETTE.iter().map(|&c| c.to_owned()).collect();
        let git_colours: Vec<_> = (0..commits.len())
            .map(|row| {
                let colour = incoming_colour(commits, row)?;
                Some(colours.iter().position(|c| c == colour).unwrap_or_else(|| {
                    colours.push(colour.to_owned());
                    colours.len() - 1
                }))
            })
            .collect();
        let unicode_colours = graph.first_parent_colours(commits, &git_colours);
        let fixed = commits
            .iter()
            .enumerate()
            .filter(|&(index, commit)| self.visible[index] && commit.kind != CommitKind::Revision)
            .map(|(index, commit)| {
                let unicode = commit
                    .graph
                    .iter()
                    .map(|row| {
                        row.replacen(
                            commit.graph_node,
                            &unicode_node(commit.graph_node).to_string(),
                            1,
                        )
                    })
                    .collect();
                let rows = GraphRows {
                    ascii: commit.graph.clone(),
                    unicode,
                };
                (index, rows)
            })
            .collect();
        let shown = |row: usize| self.visible[row] && commits[row].kind == CommitKind::Revision;
        let chains = Chains::new(&projected, shown);
        Drawing::Plan(std::sync::Arc::new(Plan {
            chains,
            visible: self.visible.clone(),
            trimmed: trimmed.to_vec(),
            nodes: commits.iter().map(|c| c.graph_node).collect(),
            merges: commits.iter().map(|c| c.parents.len() > 1).collect(),
            projected,
            colours,
            git_colours,
            unicode_colours,
            fixed,
            ascii: std::sync::OnceLock::new(),
            unicode: std::sync::OnceLock::new(),
        }))
    }
}

/// Rows per checkpoint of the lane assignment.
const BLOCK: usize = 64;

/// The graph redrawn over the shown rows. Building the text of every row
/// took seconds in long histories, so only the lane assignment runs ahead,
/// recording each row's height and a checkpoint per block of rows. A block's
/// text is built when one of its rows is first displayed.
#[derive(Clone)]
enum Drawing {
    Plan(std::sync::Arc<Plan>),
    Reflog(std::sync::Arc<reflog_graph::Graph>),
}

impl Default for Drawing {
    fn default() -> Self {
        Self::Plan(Default::default())
    }
}

impl Drawing {
    /// The rows drawn for a shown row.
    fn rows(&self, unicode: bool, index: usize) -> Option<&[String]> {
        let plan = match self {
            Self::Plan(plan) => plan,
            Self::Reflog(graph) => return graph.rows(unicode, index),
        };
        let lanes = plan.lanes(unicode);
        let block = lanes.blocks.get(index / BLOCK)?;
        block.get_or_init(|| plan.draw_block(lanes, index / BLOCK))[index % BLOCK].as_deref()
    }

    /// The number of rows drawn for a shown row.
    fn height(&self, unicode: bool, index: usize) -> Option<usize> {
        let plan = match self {
            Self::Plan(plan) => plan,
            Self::Reflog(graph) => return graph.height(index),
        };
        plan.visible.get(index).filter(|&&visible| visible)?;
        Some(plan.lanes(unicode).heights[index])
    }

    #[cfg(test)]
    fn plan(&self) -> &Plan {
        match self {
            Self::Plan(plan) => plan,
            Self::Reflog(_) => panic!("expected a Log graph"),
        }
    }
}

#[derive(Default)]
struct Plan {
    visible: Vec<bool>,
    trimmed: Vec<bool>,
    nodes: Vec<char>,
    merges: Vec<bool>,
    // Each row's parent rows, past the commits it does not show.
    projected: Vec<Vec<usize>>,
    chains: Chains,
    // Lanes refer to colours by their index.
    colours: Vec<String>,
    git_colours: Vec<Option<usize>>,
    unicode_colours: Vec<usize>,
    // Rows Git drew without commits, such as the working tree.
    fixed: HashMap<usize, GraphRows>,
    // Each style's lanes, assigned when the style is first shown.
    ascii: std::sync::OnceLock<Lanes>,
    unicode: std::sync::OnceLock<Lanes>,
}

/// Rows to look ahead for the lanes that will open beside a new one.
const LOOKAHEAD: usize = 256;

/// The most gaps to leave for them, bounding how wide the graph grows.
const MAX_GAPS: usize = 2;

/// The shown commits split into first-parent chains, each named by its first
/// row, to tell how long a lane will last before drawing it.
#[derive(Default)]
struct Chains {
    // The chain of each shown row.
    of: Vec<Option<usize>>,
    // Where the chain starting at a row ends, unless it is still open.
    ends: HashMap<usize, End>,
    // Each row's lanes to side parents that no earlier row leads to.
    openings: Vec<Vec<usize>>,
    // The first row that leads to each row.
    first_child: Vec<usize>,
}

/// The row a lane leads to at its end, and whether it joins that row's lane.
#[derive(Clone, Copy)]
struct End {
    row: usize,
    joins: bool,
    // The last row the lane takes up a column for. When another lane already
    // leads to `row`, this one joins it right after its own last commit.
    until: usize,
}

impl Chains {
    fn new(projected: &[Vec<usize>], shown: impl Fn(usize) -> bool) -> Self {
        let rows = projected.len();
        let mut chains = Self {
            of: vec![None; rows],
            ends: HashMap::new(),
            openings: vec![Vec::new(); rows],
            first_child: vec![usize::MAX; rows],
        };
        for start in (0..rows).filter(|&row| shown(row)) {
            for (side, &parent) in projected[start].iter().enumerate() {
                if parent < rows && chains.first_child[parent] == usize::MAX {
                    chains.first_child[parent] = start;
                    if side > 0 {
                        chains.openings[start].push(parent);
                    }
                }
            }
            if chains.of[start].is_some() {
                continue;
            }
            let mut row = start;
            let end = loop {
                chains.of[row] = Some(start);
                match projected[row].first() {
                    None => {
                        break Some(End {
                            row: row + 1,
                            joins: false,
                            until: row + 1,
                        })
                    }
                    // Continues past the loaded commits.
                    Some(&parent) if parent >= rows => break None,
                    Some(&parent) if chains.of[parent].is_some() => {
                        break Some(End {
                            row: parent,
                            joins: true,
                            until: row,
                        })
                    }
                    Some(&parent) => row = parent,
                }
            };
            if let Some(end) = end {
                chains.ends.insert(start, end);
            }
        }
        for end in chains.ends.values_mut().filter(|end| end.joins) {
            if chains.first_child[end.row] == end.until {
                end.until = end.row;
            }
        }
        chains
    }

    fn chain(&self, row: usize) -> Option<usize> {
        self.of.get(row).copied().flatten()
    }

    /// Where a new lane leading to `parent` ends, or `None` when it is still
    /// open at the last loaded row.
    fn end(&self, parent: usize) -> Option<End> {
        let chain = self.chain(parent)?;
        if chain == parent {
            self.ends.get(&chain).copied()
        } else {
            // Leads into the middle of another lane's chain.
            Some(End {
                row: parent,
                joins: true,
                until: parent,
            })
        }
    }

    /// Whether the side parent `side` starts a chain that ends at `parent`.
    fn returns(&self, side: usize, parent: usize) -> bool {
        self.end(side)
            .is_some_and(|end| end.joins && end.row == parent)
    }

    /// The chain a lane ending at `end` joins.
    fn joined(&self, end: Option<End>) -> Option<usize> {
        end.filter(|end| end.joins)
            .and_then(|end| self.chain(end.row))
    }

    /// How many gaps to leave after `row` for lanes that open and end before
    /// `last`, connected to the chains in `left`, and the row where the first
    /// of them opens. Those ending with a chain in `together` need none.
    fn gaps(
        &self,
        projected: &[Vec<usize>],
        mut left: HashSet<usize>,
        mut together: HashSet<usize>,
        row: usize,
        last: usize,
    ) -> (usize, Option<usize>) {
        let mut open: Vec<usize> = Vec::new();
        let mut gaps = 0;
        let mut first = None;
        let ahead = (row + 1)..self.openings.len().min(last).min(row + 1 + LOOKAHEAD);
        for opening in ahead {
            for &side in &self.openings[opening] {
                let Some(side_end) = self.end(side).filter(|end| end.until <= last) else {
                    continue;
                };
                if side_end.row == last
                    && projected[opening].first() == Some(&last)
                    && self.chain(opening).is_some_and(|c| together.contains(&c))
                {
                    together.insert(side);
                    continue;
                }
                let connected = |chain: Option<usize>| chain.is_some_and(|c| left.contains(&c));
                if !connected(self.chain(opening)) && !connected(self.joined(Some(side_end))) {
                    continue;
                }
                if self.chain(side) == Some(side) {
                    left.insert(side);
                }
                // When the merge's first parent joins a lane on the left, the
                // merged branch continues in the merge's column.
                let parents = &projected[opening];
                let joins = self
                    .first_child
                    .get(parents[0])
                    .is_some_and(|&child| child < opening)
                    && self.chain(parents[0]).is_some_and(|c| left.contains(&c));
                if joins && parents[1] == side && !self.returns(side, parents[0]) {
                    continue;
                }
                first.get_or_insert(opening);
                open.retain(|&end| end > opening);
                open.push(side_end.until);
                gaps = gaps.max(open.len());
            }
        }
        (gaps.min(MAX_GAPS), first)
    }

    /// Whether the branch ending at `row` in `column` should join the lane to
    /// `parent` on its right where it is, rather than bring it to `column`,
    /// to leave room for later branches that would otherwise cross it.
    fn joins_right(
        &self,
        projected: &[Vec<usize>],
        lanes: &[Lane],
        row: usize,
        column: usize,
        parent: usize,
    ) -> bool {
        if projected[row].len() != 1 || self.chain(row) == self.chain(parent) {
            return false;
        }
        let left = lanes[..column]
            .iter()
            .flatten()
            .filter_map(|&(to, _)| self.chain(to.chain_row()))
            .collect();
        let (gaps, _) = self.gaps(projected, left, HashSet::new(), row, parent);
        gaps > lanes[..column].iter().filter(|lane| lane.is_none()).count()
    }

    /// The column for a new lane from the commit at `row` in `column` to
    /// `parent`. Lanes that will open and end during this one, connected to
    /// lanes on its left, would cross it, so leave gaps for them.
    fn place(
        &self,
        projected: &[Vec<usize>],
        lanes: &[Lane],
        row: usize,
        column: usize,
        parent: usize,
    ) -> usize {
        let end = self.end(parent);
        let joined = self.joined(end);
        // A lane that joins one further left goes between the two.
        let base = lanes[..column]
            .iter()
            .position(|lane| {
                joined.is_some() && lane.is_some_and(|(to, _)| self.chain(to.chain_row()) == joined)
            })
            .unwrap_or(column);
        let mut left: HashSet<usize> = lanes[..=base]
            .iter()
            .flatten()
            .filter_map(|&(to, _)| self.chain(to.chain_row()))
            .collect();
        left.extend(self.chain(row).filter(|_| base == column));
        // This lane and the branches merged at its last commit that end with
        // it, which open on its right.
        let together: HashSet<usize> = self
            .chain(parent)
            .filter(|&c| c == parent)
            .into_iter()
            .collect();
        let last = end.map_or(usize::MAX, |end| end.until);
        let (mut gaps, first) = self.gaps(projected, left, together, row, last);
        let mut lane = base + 1;
        while let Some(&occupant) = lanes.get(lane) {
            // A lane that ends before the first of them opens leaves its gap.
            let spare = occupant.is_none_or(|(to, _)| {
                let end = self
                    .chain(to.chain_row())
                    .and_then(|chain| self.ends.get(&chain));
                end.zip(first)
                    .is_some_and(|(end, first)| end.until <= first)
            });
            if occupant.is_none() && gaps == 0 {
                return lane;
            }
            gaps -= usize::from(spare && gaps > 0);
            lane += 1;
        }
        lane + gaps
    }
}

/// The lane assignment of one graph style.
#[derive(Default)]
struct Lanes {
    unicode: bool,
    heights: Vec<usize>,
    checkpoints: Vec<State>,
    blocks: Vec<std::sync::OnceLock<Vec<Option<Vec<String>>>>>,
}

/// Where a lane leads.
#[derive(Clone, Copy, PartialEq)]
enum Target {
    /// To a row, which at most one lane leads to.
    Row(usize),
    /// To the first parent of the merge at this row, beside the lane that
    /// already leads there.
    Beside(usize),
}

impl Target {
    /// A row in the chain that the lane draws.
    fn chain_row(self) -> usize {
        match self {
            Self::Row(row) | Self::Beside(row) => row,
        }
    }
}

/// Where each lane leads, and its colour, or `None` for a gap.
type Lane = Option<(Target, usize)>;

/// The lane assignment before a row.
#[derive(Clone, Default, PartialEq)]
struct State {
    lanes: Vec<Lane>,
    palette: usize,
    // The edges out of the previous shown commit, drawn above the next.
    edges: Vec<(usize, usize, usize)>,
    width: usize,
}

/// A shown commit's place in the lanes.
struct Row {
    column: usize,
    lanes: Vec<Lane>,
    above: Vec<(usize, usize, usize)>,
    above_width: usize,
    // Destination columns and colours of the forks drawn beside the node, on
    // either side.
    openings: Vec<(usize, usize)>,
}

fn lane_to(lanes: &[Lane], row: usize) -> Option<usize> {
    lanes
        .iter()
        .position(|lane| lane.is_some_and(|(target, _)| target == Target::Row(row)))
}

impl Plan {
    fn lanes(&self, unicode: bool) -> &Lanes {
        let lanes = if unicode { &self.unicode } else { &self.ascii };
        lanes.get_or_init(|| self.assign(unicode))
    }

    fn assign(&self, unicode: bool) -> Lanes {
        let mut lanes = Lanes {
            unicode,
            heights: Vec::with_capacity(self.visible.len()),
            ..Lanes::default()
        };
        let mut state = State::default();
        for index in 0..self.visible.len() {
            if index % BLOCK == 0 {
                lanes.checkpoints.push(state.clone());
                lanes.blocks.push(std::sync::OnceLock::new());
            }
            let height = if let Some(rows) = self.fixed.get(&index) {
                rows.get(unicode).len()
            } else if let Some(row) = self.step(&mut state, index, unicode) {
                let edges = self.edges(&row.above);
                let trim = usize::from(self.trimmed.get(index) == Some(&true));
                let transitions = if unicode {
                    route_count(&edges, row.above_width)
                } else {
                    transition_count(&edges)
                };
                transitions + 1 - trim
            } else {
                0
            };
            lanes.heights.push(height);
        }
        lanes
    }

    /// Whether to keep the lane of the merge at `index` beside the one on its
    /// left that already leads to its first parent: when a branch it merged
    /// starts at that parent, so both can end there together.
    fn keeps_lane(&self, lanes: &[Lane], index: usize, column: usize) -> bool {
        let Some((&first, sides)) = self.projected[index].split_first() else {
            return false;
        };
        lane_to(lanes, first).is_some_and(|lane| lane < column)
            && sides
                .iter()
                .any(|&side| lane_to(lanes, side).is_none() && self.chains.returns(side, first))
    }

    /// Whether to keep the lane at `right`, which leads to the first parent of
    /// the merge at `index`, beside the merge's own: when a branch it merged
    /// starts at that parent and fits between them, so all end there together.
    fn keeps_right_lane(&self, lanes: &[Lane], index: usize, column: usize, right: usize) -> bool {
        let (&first, sides) = self.projected[index].split_first().unwrap();
        lane_to(lanes, first) == Some(right)
            && lanes[column + 1..right].iter().any(Option::is_none)
            && sides
                .iter()
                .any(|&side| lane_to(lanes, side).is_none() && self.chains.returns(side, first))
    }

    /// Whether a branch that the merge at `merge` keeps a lane for is open.
    fn merged_open(&self, lanes: &[Lane], merge: usize) -> bool {
        let projected = &self.projected[merge];
        projected[1..]
            .iter()
            .filter(|&&side| self.chains.returns(side, projected[0]))
            .any(|&side| {
                lanes
                    .iter()
                    .flatten()
                    .any(|&(to, _)| self.chains.chain(to.chain_row()) == Some(side))
            })
    }

    fn palette(&self, state: &mut State) -> usize {
        state.palette += 1;
        (state.palette - 1) % PALETTE.len()
    }

    /// Assign a shown commit its lane and route its parents' lanes.
    ///
    /// Like Git, ASCII lanes close up when one ends. That shifts every lane
    /// to its right, which Unicode routes could draw only one per row, so
    /// Unicode lanes keep their columns instead: an ended lane leaves a gap
    /// for a later one, and the commit's column passes to the first of its
    /// parents without a lane to its left. That is usually the first parent,
    /// keeping the mainline straight, but when the first parent's lane is to
    /// the left, a side parent takes the column rather than leave a gap,
    /// unless `keeps_lane`. A parent's lane to the right moves to the column,
    /// unless `Chains::joins_right`. `Chains::place` picks the columns of the other
    /// parents.
    fn step(&self, state: &mut State, index: usize, unicode: bool) -> Option<Row> {
        if !self.visible[index] || self.fixed.contains_key(&index) {
            return None;
        }
        let column = match lane_to(&state.lanes, index) {
            Some(column) => column,
            None => {
                let colour = match self.git_colours[index] {
                    _ if unicode => self.unicode_colours[index],
                    Some(colour) => colour,
                    None => self.palette(state),
                };
                let gap = state.lanes.iter().position(Option::is_none);
                let column = gap.unwrap_or(state.lanes.len());
                if gap.is_none() {
                    state.lanes.push(None);
                }
                state.lanes[column] = Some((Target::Row(index), colour));
                column
            }
        };
        let projected = &self.projected[index];
        let mut next = state.lanes.clone();
        let (_, colour) = if unicode {
            next[column].take()
        } else {
            next.remove(column)
        }
        .unwrap();
        let mut insert = column;
        if unicode && self.keeps_lane(&next, index, column) {
            next[column] = Some((Target::Beside(index), colour));
            insert += 1;
        }
        for &parent in projected {
            let existing = lane_to(&next, parent);
            if let Some(lane) =
                existing.filter(|&lane| unicode && insert == column && lane > column)
            {
                if !self
                    .chains
                    .joins_right(&self.projected, &next, index, column, parent)
                {
                    let keeps = self.keeps_right_lane(&next, index, column, lane);
                    next.swap(column, lane);
                    if keeps {
                        next[lane] =
                            next[column].map(|(_, colour)| (Target::Beside(index), colour));
                    }
                }
                insert += 1;
            } else if existing.is_none() {
                // Without Git's colour, the first new parent continues
                // this lane's colour.
                let colour = match self.git_colours.get(parent).copied().flatten() {
                    _ if unicode => self.unicode_colours[parent],
                    Some(colour) => colour,
                    None if insert == column => colour,
                    None => self.palette(state),
                };
                if unicode {
                    let lane = if insert == column {
                        column
                    } else {
                        self.chains
                            .place(&self.projected, &next, index, column, parent)
                    };
                    if lane >= next.len() {
                        next.resize(lane + 1, None);
                    }
                    next[lane] = Some((Target::Row(parent), colour));
                } else {
                    next.insert(insert, Some((Target::Row(parent), colour)));
                }
                insert += 1;
            }
        }
        // Closing a kept lane can end the branch that another one waits for.
        while let Some(ended) = next.iter().position(|lane| {
            matches!(lane, Some((Target::Beside(merge), _)) if !self.merged_open(&next, *merge))
        }) {
            next[ended] = None;
        }
        while next.last() == Some(&None) {
            next.pop();
        }
        let destination = |to: Target| match to {
            Target::Row(row) => row,
            Target::Beside(merge) => self.projected[merge][0],
        };
        // The lanes as they were above this row.
        let lanes = std::mem::take(&mut state.lanes);
        let mut edges = Vec::new();
        for (from, lane) in lanes.iter().enumerate() {
            let Some((to, own)) = *lane else {
                continue;
            };
            let own_target = [destination(to)];
            let targets = if from == column {
                &projected[..]
            } else {
                &own_target
            };
            let ends: Vec<_> = targets
                .iter()
                .filter_map(|&target| {
                    let stays = next.get(from).copied().flatten();
                    if stays.is_some_and(|(to, _)| destination(to) == target) {
                        Some(from)
                    } else {
                        lane_to(&next, target)
                    }
                })
                .collect();
            for &to in &ends {
                // Like Git, an edge takes the colour of the lane it leads to.
                // A Unicode lane that joins another instead keeps its own
                // colour up to the junction, as a forked lane's starts there.
                let colour = if unicode && ends.len() == 1 && to != from {
                    own
                } else {
                    next[to].unwrap().1
                };
                edges.push((2 * from, 2 * to, colour));
            }
        }
        let openings = if unicode && self.merges[index] && self.trimmed.get(index) != Some(&true) {
            inline_openings(&mut edges, 2 * column, &lanes)
        } else {
            Vec::new()
        };
        let width = lanes.len().max(next.len());
        state.lanes = next;
        let above = std::mem::replace(&mut state.edges, edges);
        let above_width = std::mem::replace(&mut state.width, width);
        Some(Row {
            column,
            lanes,
            above,
            above_width,
            openings,
        })
    }

    fn edges(&self, edges: &[(usize, usize, usize)]) -> Vec<(usize, usize, &str)> {
        edges
            .iter()
            .map(|&(from, to, colour)| (from, to, self.colours[colour].as_str()))
            .collect()
    }

    fn draw_block(&self, lanes: &Lanes, block: usize) -> Vec<Option<Vec<String>>> {
        let unicode = lanes.unicode;
        let mut state = lanes.checkpoints[block].clone();
        let start = block * BLOCK;
        (start..self.visible.len().min(start + BLOCK))
            .map(|index| {
                if let Some(rows) = self.fixed.get(&index) {
                    return Some(rows.get(unicode).clone());
                }
                let row = self.step(&mut state, index, unicode)?;
                let edges = self.edges(&row.above);
                let mut rows = if unicode {
                    connected_transitions(&edges, row.above_width)
                } else {
                    transitions(&edges, row.above_width)
                };
                if self.trimmed.get(index) != Some(&true) {
                    rows.push(self.draw_node(&row, index, unicode));
                }
                Some(rows)
            })
            .collect()
    }

    fn draw_node(&self, row: &Row, index: usize, unicode: bool) -> String {
        let (node, line) = if unicode {
            (unicode_node(self.nodes[index]), '│')
        } else {
            (self.nodes[index], '|')
        };
        let mut cells = vec![(' ', ""); 2 * row.lanes.len()];
        for (column, lane) in row.lanes.iter().enumerate() {
            if let Some((_, colour)) = *lane {
                cells[2 * column] = (line, &self.colours[colour]);
            }
        }
        let column = 2 * row.column;
        cells[column] = (node, "");
        // The farthest first, so that nearer ones branch off its line.
        let mut openings = row.openings.clone();
        openings.sort_by_key(|&(to, _)| std::cmp::Reverse(to.abs_diff(column)));
        for (to, colour) in openings {
            let colour = &self.colours[colour];
            cells.resize(cells.len().max(to + 2), (' ', ""));
            for cell in &mut cells[column.min(to) + 1..column.max(to)] {
                *cell = if matches!(cell.0, '│' | '┼') {
                    ('┼', cell.1)
                } else {
                    ('─', colour)
                };
            }
            let turn = match cells[to].0 {
                '─' => '┬',
                _ if to > column => '╮',
                _ => '╭',
            };
            cells[to] = (turn, colour);
        }
        render_cells(&cells)
    }
}

/// Move the forks that open new Unicode lanes onto their merge node. The next
/// row receives those lanes vertically, so its route count and text agree, and
/// draws the forks that join existing lanes.
fn inline_openings(
    edges: &mut [(usize, usize, usize)],
    column: usize,
    lanes: &[Lane],
) -> Vec<(usize, usize)> {
    if !edges
        .iter()
        .any(|&(from, to, _)| from == column && to == column)
    {
        return Vec::new();
    }
    let mut openings = Vec::new();
    for (from, to, colour) in edges {
        let opens = !lanes.get(*to / 2).is_some_and(Option::is_some);
        if *from == column && opens {
            *from = *to;
            openings.push((*to, *colour));
        }
    }
    openings
}

fn render_cells(cells: &[(char, &str)]) -> String {
    let mut row = String::with_capacity(cells.len());
    for &(symbol, colour) in cells {
        if colour.is_empty() {
            row.push(symbol);
        } else {
            row.push_str(&paint(symbol, colour));
        }
    }
    row
}

// Git's default graph colours, cycled per lane.
const PALETTE: [&str; 12] = [
    "31", "32", "33", "34", "35", "36", "1;31", "1;32", "1;33", "1;34", "1;35", "1;36",
];

fn paint(symbol: char, colour: &str) -> String {
    format!("\x1b[{colour}m{symbol}\x1b[m")
}

/// The SGR colour of the edge Git drew into a row's node: the line above
/// it, or a diagonal ending beside it.
fn incoming_colour(commits: Rows<'_>, row: usize) -> Option<&str> {
    let graph = &commits.get(row)?.graph;
    let node = graph.last()?;
    let above = match graph.len() {
        0 | 1 => commits.get(row.checked_sub(1)?)?.graph.last()?,
        len => &graph[len - 2],
    };
    let marker = commits[row].graph_node;
    let column = cells(node)
        .iter()
        .position(|&(symbol, _)| symbol == marker)?;
    let above = cells(above);
    let edge = |at: Option<usize>, expected| {
        at.and_then(|at| above.get(at))
            .filter(|&&(symbol, _)| symbol == expected)
            .and_then(|&(_, colour)| colour)
    };
    edge(Some(column), '|')
        .or_else(|| edge(column.checked_sub(1), '\\'))
        .or_else(|| edge(Some(column + 1), '/'))
}

/// Each character of a graph line with the SGR colour it is drawn in.
fn cells(line: &str) -> Vec<(char, Option<&str>)> {
    let mut cells = Vec::new();
    let mut colour = None;
    let mut rest = line;
    while let Some(c) = rest.chars().next() {
        if let Some(sequence) = rest.strip_prefix("\x1b[") {
            let Some(end) = sequence.find('m') else {
                break;
            };
            colour = Some(&sequence[..end]).filter(|code| !matches!(*code, "" | "0"));
            rest = &sequence[end + 1..];
        } else {
            cells.push((c, colour));
            rest = &rest[c.len_utf8()..];
        }
    }
    cells
}

// Route edges between columns two characters apart, each in its target
// lane's colour. As in Git, each row moves a route one lane, drawn between
// the two. Crossings retain their independent targets; '+' joins routes to
// the same target, 'X' crosses routes to different targets.
fn transitions(edges: &[(usize, usize, &str)], width: usize) -> Vec<String> {
    let lanes = |from: usize, to: usize| from.abs_diff(to) / 2;
    let mut rows = Vec::new();
    for step in 1..=transition_count(edges) {
        let mut cells = vec![(' ', ""); width * 2];
        let mut targets = vec![None; width * 2];
        for &(from, to, colour) in edges {
            let (position, symbol) = if step > lanes(from, to) {
                (to, '|')
            } else if from < to {
                (from + 2 * step - 1, '\\')
            } else {
                (from + 1 - 2 * step, '/')
            };
            let symbol = match cells[position].0 {
                ' ' => symbol,
                existing if targets[position] == Some(to) && existing == symbol => symbol,
                _ if targets[position] == Some(to) => '+',
                _ => 'X',
            };
            cells[position] = (symbol, colour);
            targets[position] = Some(to);
        }
        let used = cells
            .iter()
            .rposition(|&(c, _)| c != ' ')
            .map_or(0, |i| i + 1);
        let row: String = cells[..used]
            .iter()
            .map(|&(symbol, colour)| {
                if symbol == ' ' {
                    " ".to_owned()
                } else {
                    paint(symbol, colour)
                }
            })
            .collect();
        rows.push(format!("{row} "));
    }
    rows
}

/// The number of rows `transitions` draws: one per lane of the longest move.
fn transition_count<C>(edges: &[(usize, usize, C)]) -> usize {
    edges
        .iter()
        .map(|&(from, to, _)| from.abs_diff(to) / 2)
        .max()
        .unwrap_or(0)
}

/// The Unicode symbol for one of Git's node markers.
pub fn unicode_node(node: char) -> char {
    match node {
        '*' => '●',
        '.' => '•',
        '@' => '⦵',
        'o' => '○',
        marker => marker,
    }
}

/// Route one connection per row, crossing independent vertical tracks at `┼`.
/// Lane starts and ends use rounded elbows. When both lanes continue, the
/// connection leaves the source at the top of the row and enters the
/// destination at the bottom: diagonally between adjacent lanes, otherwise
/// through elbows in the gaps beside them. Lanes that end by joining the same
/// one share a row, meeting at `┴`.
fn connected_transitions(edges: &[(usize, usize, &str)], width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    route_moves(edges, width, |tracks, step| {
        let Move {
            from,
            to,
            colour,
            continuing,
            occupant,
            ref joining,
        } = step;
        let size = (width.max(1) * 2)
            .max(to + 2)
            .max(tracks.last_key_value().map_or(0, |(&column, _)| column + 2));
        let mut cells = vec![(' ', ""); size];
        for (&column, routes) in tracks {
            cells[column] = ('│', routes[0].1);
        }
        cells[from] = continuing.map_or((' ', ""), |lane| ('│', lane));
        cells[to] = occupant.map_or((' ', ""), |lane| ('│', lane));
        let left = from.min(to);
        let right = from.max(to);
        if let Some((start, end)) = step.elbows() {
            let (start_glyph, end_glyph) = if from < to {
                ('╰', '╮')
            } else {
                ('╯', '╭')
            };
            cells[start] = (start_glyph, colour);
            cells[end] = (end_glyph, colour);
            for cell in &mut cells[left + 2..right - 1] {
                *cell = if cell.0 == '│' {
                    ('┼', cell.1)
                } else {
                    ('─', colour)
                };
            }
        } else if continuing.is_some() && occupant.is_some() {
            cells[left + 1] = (if from < to { '╲' } else { '╱' }, colour);
        } else {
            // Round off lane starts and ends. When both lanes continue,
            // the shapes above distinguish a top-of-row split from a
            // bottom-of-row join.
            cells[from] = match continuing {
                Some(lane) => (if from < to { '├' } else { '┤' }, lane),
                None => (if from < to { '╰' } else { '╯' }, colour),
            };
            cells[to] = match occupant {
                Some(lane) => (if from < to { '┤' } else { '├' }, lane),
                None => (if from < to { '╮' } else { '╭' }, colour),
            };
            for cell in &mut cells[left + 1..right] {
                *cell = if cell.0 == '│' {
                    ('┼', cell.1)
                } else {
                    ('─', colour)
                };
            }
            for &(lane, colour) in joining {
                cells[lane] = ('┴', colour);
                for cell in &mut cells[lane.min(to) + 1..lane.max(to)] {
                    if cell.0 == '─' {
                        cell.1 = colour;
                    }
                }
            }
        }
        let used = cells
            .iter()
            .rposition(|&(symbol, _)| symbol != ' ')
            .map_or(0, |i| i + 1);
        rows.push(format!("{} ", render_cells(&cells[..used])));
    });
    rows
}

/// The number of rows `connected_transitions` draws, without drawing them.
fn route_count(edges: &[(usize, usize, &str)], width: usize) -> usize {
    let mut rows = 0;
    route_moves(edges, width, |_, _| rows += 1);
    rows
}

/// Each track's routes: their target column and colour.
type Tracks<'a> = std::collections::BTreeMap<usize, Vec<(usize, &'a str)>>;

/// A connection the Unicode router moves in one row.
struct Move<'a> {
    from: usize,
    to: usize,
    colour: &'a str,
    // The colour of another route continuing down from `from`.
    continuing: Option<&'a str>,
    // The colour of a route already passing through `to`.
    occupant: Option<&'a str>,
    // Lanes in between that also end at `to`, farthest first, and their colours.
    joining: Vec<(usize, &'a str)>,
}

impl Move<'_> {
    /// The gap columns of the elbows that leave the source at the top of
    /// the row and enter the destination at the bottom, used when both lanes
    /// continue and a lane lies between them.
    ///
    /// An elbow leaving from the gap where the previous row's elbow entered
    /// would read as one connection. That cannot happen: only a commit's own
    /// lane forks, so consecutive elbows all leave the same lane, and their
    /// gaps could only meet for adjacent lanes, which use diagonals instead.
    fn elbows(&self) -> Option<(usize, usize)> {
        let both_continue = self.continuing.is_some() && self.occupant.is_some();
        (both_continue && self.from.abs_diff(self.to) > 2).then(|| {
            if self.from < self.to {
                (self.from + 1, self.to - 1)
            } else {
                (self.from - 1, self.to + 1)
            }
        })
    }
}

/// Visit the Unicode moves, one per row, each with the tracks before it.
fn route_moves<'a>(
    edges: &[(usize, usize, &'a str)],
    width: usize,
    mut visit: impl FnMut(&Tracks<'a>, Move<'a>),
) {
    if edges.iter().all(|&(from, to, _)| from == to) {
        return;
    }
    let mut tracks = Tracks::new();
    for &(from, to, colour) in edges {
        let routes = tracks.entry(from).or_default();
        if !routes.iter().any(|&(target, _)| target == to) {
            routes.push((to, colour));
        }
    }
    loop {
        let moving = || {
            tracks.iter().flat_map(|(&from, routes)| {
                routes
                    .iter()
                    .filter_map(move |&(to, colour)| (from != to).then_some((from, to, colour)))
            })
        };
        let Some(first) = moving().next() else {
            break;
        };
        let (from, target, colour, to) = moving()
            .find_map(|(from, to, colour)| {
                tracks
                    .get(&to)
                    .is_none_or(|routes| routes.iter().all(|&(target, _)| target == to))
                    .then_some((from, to, colour, to))
            })
            .unwrap_or_else(|| {
                let (from, target, colour) = first;
                let spare = width.max(1) * 2;
                let spare = spare.max(tracks.last_key_value().map_or(0, |(&column, _)| column + 2));
                (from, target, colour, spare)
            });
        let mut ending: Vec<_> = tracks
            .iter()
            .filter(|&(&lane, routes)| {
                (lane < to) == (from < to)
                    && lane != to
                    && routes.iter().all(|&(destination, _)| destination == to)
            })
            .map(|(&lane, routes)| (lane, routes[0].1))
            .collect();
        ending.sort_by_key(|&(lane, _)| std::cmp::Reverse(lane.abs_diff(to)));
        let (from, colour, joining) = if ending.iter().any(|&(lane, _)| lane == from) {
            let (farthest, colour) = ending.remove(0);
            (farthest, colour, ending)
        } else {
            (from, colour, Vec::new())
        };
        // Each track holds one route per target.
        let continuing = tracks[&from]
            .iter()
            .find(|&&(destination, _)| destination != target)
            .map(|&(_, colour)| colour);
        let occupant = tracks.get(&to).map(|routes| routes[0].1);
        visit(
            &tracks,
            Move {
                from,
                to,
                colour,
                continuing,
                occupant,
                joining: joining.clone(),
            },
        );
        for (lane, _) in joining {
            tracks.remove(&lane);
        }
        if continuing.is_some() {
            let routes = tracks.get_mut(&from).unwrap();
            routes.retain(|&(destination, _)| destination != target);
        } else {
            tracks.remove(&from);
        }
        let routes = tracks.entry(to).or_default();
        if !routes.iter().any(|&(destination, _)| destination == target) {
            routes.push((target, colour));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Style;

    fn plain(rows: &[String]) -> Vec<String> {
        rows.iter()
            .map(|row| {
                crate::ansi::parse_line(row)
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect()
    }

    fn commit(hash: &str, parents: &[&str]) -> Commit {
        let mut commit = crate::log_format::tests::commit();
        commit.hash = hash.into();
        commit.decorations.clear();
        commit.parents = parents.iter().map(|p| (*p).into()).collect();
        commit.graph = vec![format!("original graph {hash}")];
        commit
    }

    /// The Unicode graph as displayed, with each commit's hash beside its node.
    fn drawn(commits: &[Commit]) -> Vec<String> {
        let mut folds = LogFolds::default();
        folds.refresh(commits).unwrap();
        let mut drawn = Vec::new();
        for (index, commit) in commits.iter().enumerate() {
            drawn.extend(plain(&folds.display_graph(index, commit)));
            drawn.last_mut().unwrap().push_str(&commit.hash);
        }
        drawn.iter().map(|row| row.trim_end().to_owned()).collect()
    }

    /// Folds whose omitted history comes from `ancestry`, failing when unset.
    fn folds_with(ancestry: Option<Ancestry>) -> LogFolds {
        LogFolds {
            folds: Folds {
                load_ancestry: Box::new(move |_, _| {
                    let ancestry = ancestry.clone();
                    Box::new(move |_| ancestry.ok_or_else(|| "no Git".to_owned()))
                }),
                ..Folds::default()
            },
        }
    }

    #[test]
    fn settling_fails_when_filters_cannot_be_applied() {
        let commits = vec![commit("a", &["omitted"]), commit("b", &[])];
        for (ancestry, settled) in [
            (None, Err("no Git".to_owned())),
            (
                Some(Ancestry::from([("omitted".into(), vec!["b".into()])])),
                Ok(()),
            ),
        ] {
            let mut app = crate::app::App::new(commits.clone());
            app.log_folds = folds_with(ancestry);
            app.log_folds.hidden_types.insert("fix".into());
            app.refresh_log_folds();
            assert_eq!(app.settle(), settled);
        }
    }

    /// Make a request, then wait for the omitted history it reads, as if
    /// the App polled until the read completed.
    fn settled(
        folds: &mut LogFolds,
        commits: &[Commit],
        request: impl FnOnce(&mut LogFolds) -> Result<(), String>,
    ) -> Result<(), String> {
        let result = request(folds);
        if folds.reading() || folds.partly_read() {
            return folds.settle(commits).expect("a read in progress");
        }
        result
    }

    /// Read the omitted history up front, so no request waits for it.
    fn read_omitted(folds: &mut LogFolds, commits: &[Commit]) {
        folds.relayout(commits.into());
        if folds.known.is_none() && matches!(folds.read, Read::Idle) {
            folds.read_omitted_in_background(commits.into());
        }
        folds.settle(commits);
    }

    fn shown<'a>(folds: &LogFolds, commits: &'a [Commit]) -> Vec<&'a str> {
        (0..commits.len())
            .filter(|&i| folds.visible(i))
            .map(|i| commits[i].hash.as_str())
            .collect()
    }

    /// The history of `git log --graph --color=always` over two merges,
    /// each commit with the graph rows Git drew for it.
    fn coloured_history() -> Vec<Commit> {
        let r = |c: char| format!("\x1b[31m{c}\x1b[m");
        let g = |c: char| format!("\x1b[32m{c}\x1b[m");
        let b = |c: char| format!("\x1b[34m{c}\x1b[m");
        let rows = [
            ("merge2", &["m2", "t1"][..], vec!["*   ".to_owned()]),
            (
                "t1",
                &["m1"],
                vec![format!("{}{}  ", r('|'), g('\\')), format!("{} * ", r('|'))],
            ),
            ("m2", &["merge1"], vec![format!("* {} ", g('|'))]),
            ("merge1", &["m1", "s1"], vec![format!("* {}   ", g('|'))]),
            (
                "s1",
                &["base"],
                vec![
                    format!("{}{} {}  ", g('|'), b('\\'), g('\\')),
                    format!("{} {}{}  ", g('|'), b('|'), g('/')),
                    format!("{}{}{}   ", g('|'), g('/'), b('|')),
                    format!("{} * ", g('|')),
                ],
            ),
            ("m1", &["base"], vec![format!("* {} ", b('|'))]),
            (
                "base",
                &[],
                vec![format!("{}{}  ", b('|'), b('/')), "* ".to_owned()],
            ),
        ];
        rows.into_iter()
            .map(|(hash, parents, graph)| {
                let mut commit = commit(hash, parents);
                commit.graph = graph;
                commit
            })
            .collect()
    }

    /// The colour of the edge Git draws into each row's node, when one
    /// ends there, following the rows in order.
    fn incoming_colours(graphs: &[impl AsRef<[String]>]) -> Vec<Option<Style>> {
        let cells = |line: &str| -> Vec<(char, Style)> {
            crate::ansi::parse_line(line)
                .spans
                .iter()
                .flat_map(|span| span.content.chars().map(|c| (c, span.style)))
                .collect()
        };
        let mut above: Vec<(char, Style)> = Vec::new();
        let mut colours = Vec::new();
        for rows in graphs {
            let mut colour = None;
            for line in rows.as_ref() {
                let line = cells(line);
                if let Some(node) = line.iter().position(|&(c, _)| c == '*') {
                    let edge = |at: Option<usize>, symbol| {
                        at.and_then(|at| above.get(at))
                            .filter(|&&(c, _)| c == symbol)
                            .map(|&(_, style)| style)
                    };
                    colour = edge(Some(node), '|')
                        .or_else(|| edge(node.checked_sub(1), '\\'))
                        .or_else(|| edge(Some(node + 1), '/'));
                }
                above = line;
            }
            colours.push(colour);
        }
        colours
    }

    #[test]
    fn redrawn_ascii_lanes_keep_git_colours() {
        let commits = coloured_history();
        let git = incoming_colours(&commits.iter().map(|c| &c.graph[..]).collect::<Vec<_>>());
        // merge2 is the first row and m2 leads straight into merge1.
        assert_eq!(
            git.iter().map(Option::is_some).collect::<Vec<_>>(),
            [false, true, true, false, true, true, true]
        );
        for hide_merges in [false, true] {
            let mut folds = LogFolds::default();
            folds.refresh(&commits).unwrap();
            if hide_merges {
                folds.toggle_merges(&commits).unwrap();
            } else {
                // A filter matching nothing still redraws the graph.
                folds.toggle_type(Some("nonexistent"), &commits).unwrap();
            }
            let shown: Vec<_> = (0..commits.len())
                .filter(|&i| folds.graph_visible(i))
                .collect();
            let graphs: Vec<_> = shown.iter().map(|&i| folds.graph(i, &commits[i])).collect();
            for (&i, colour) in shown.iter().zip(incoming_colours(&graphs)) {
                if folds.visible(i) && git[i].is_some() {
                    assert_eq!(
                        colour, git[i],
                        "{} (hide merges: {hide_merges})",
                        commits[i].hash
                    );
                }
            }
        }
    }

    #[test]
    fn unicode_first_parents_keep_their_colour_through_merges() {
        let mut commits = coloured_history();
        commits[2].subject = "fix: middle of the trunk".into();
        for hide_middle in [false, true] {
            for fold_merge in [false, true] {
                let mut folds = LogFolds::default();
                folds.refresh(&commits).unwrap();
                if hide_middle {
                    folds.toggle_type(Some("fix"), &commits).unwrap();
                }
                if fold_merge {
                    folds.toggle(0, &commits).unwrap();
                }
                let plan = &folds.shown_layout().graphs.plan();
                let mut state = State::default();
                for (index, expected) in [0, 1, 0, 0, 3, 0, 0].into_iter().enumerate() {
                    if let Some(row) = plan.step(&mut state, index, true) {
                        assert_eq!(
                            row.lanes[row.column].unwrap().1,
                            expected,
                            "{} (hidden: {hide_middle}, folded: {fold_merge})",
                            commits[index].hash
                        );
                    }
                }
                // Check the rendered trunk as well as the node assignments:
                // Git's original graph changes it to green and then blue.
                for (index, commit) in commits.iter().enumerate() {
                    if !folds.graph_visible(index) {
                        continue;
                    }
                    for line in folds.display_graph(index, commit).iter() {
                        if let Some(&(glyph, colour)) = cells(line).first() {
                            if matches!(glyph, '│' | '├') {
                                assert_eq!(colour, Some("31"), "{}: {line:?}", commit.hash);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn unicode_multiple_tips_keep_distinct_chains_and_cycle_the_palette() {
        // Independent tips share an ancestor; the first tip owns its colour.
        // After exhausting the palette, continue cycling rather than assigning
        // the same fallback colour to every remaining tip.
        let tips = PALETTE.len() + 2;
        let mut commits: Vec<_> = (0..tips)
            .map(|tip| commit(&format!("tip{tip}"), &["base"]))
            .collect();
        commits.push(commit("base", &[]));
        let mut folds = LogFolds::default();
        folds.refresh(&commits).unwrap();
        let plan = &folds.shown_layout().graphs.plan();
        let mut state = State::default();
        for tip in 0..tips {
            let row = plan.step(&mut state, tip, true).unwrap();
            assert_eq!(row.lanes[row.column].unwrap().1, tip % PALETTE.len());
        }
        let base = plan.step(&mut state, tips, true).unwrap();
        assert_eq!(base.lanes[base.column].unwrap().1, 0);
    }

    #[test]
    fn unicode_joins_keep_the_joining_lane_colour() {
        let r = |c: char| format!("\x1b[31m{c}\x1b[m");
        let g = |c: char| format!("\x1b[32m{c}\x1b[m");
        let rows = [
            ("merge", &["m1", "t1"][..], vec!["*   ".to_owned()]),
            (
                "m1",
                &["base"],
                vec![format!("{}{}  ", r('|'), g('\\')), format!("* {} ", g('|'))],
            ),
            ("t1", &["base"], vec![format!("{} * ", r('|'))]),
            (
                "base",
                &[],
                vec![format!("{}{}  ", r('|'), r('/')), "* ".to_owned()],
            ),
        ];
        let commits: Vec<_> = rows
            .into_iter()
            .map(|(hash, parents, graph)| {
                let mut commit = commit(hash, parents);
                commit.graph = graph;
                commit
            })
            .collect();
        let mut folds = LogFolds::default();
        folds.refresh(&commits).unwrap();
        // Git draws t1's edge into base in base's red; the Unicode graph
        // keeps t1's green up to the junction with base's lane.
        assert_eq!(
            &*folds.display_graph(3, &commits[3]),
            [format!("{}{}{} ", r('├'), g('─'), g('╯')), "● ".to_owned()]
        );
    }

    #[test]
    fn lanes_keep_git_colours_into_marked_nodes() {
        let commits = coloured_history();
        // As with --left-right, --cherry-mark and --boundary.
        for marker in ['<', '>', '=', '+', 'o'] {
            let marked: Vec<_> = commits
                .iter()
                .map(|commit| Commit {
                    graph_node: marker,
                    forks: Vec::new(),
                    graph: commit
                        .graph
                        .iter()
                        .map(|row| row.replace('*', &marker.to_string()))
                        .collect(),
                    ..commit.clone()
                })
                .collect();
            for row in 0..commits.len() {
                assert_eq!(
                    incoming_colour((&marked[..]).into(), row),
                    incoming_colour((&commits[..]).into(), row),
                    "{marker} {}",
                    commits[row].hash
                );
            }
        }
    }

    #[test]
    fn conventional_types_require_a_subject_prefix() {
        for (subject, expected) in [
            ("feat: add something", Some("feat")),
            ("FIX: repair", Some("fix")),
            ("Fix(api)!: repair", Some("fix")),
            ("DoC(manual): guide", Some("docs")),
            ("TESTS #234(failing): reproduce", Some("test")),
            ("Custom-Type: thing", Some("custom-type")),
            ("feature(api)!: add something", Some("feat")),
            ("doc #290(manual): list Bypass", Some("docs")),
            ("docs: update guide", Some("docs")),
            ("tests #234(failing): reproduce bug", Some("test")),
            ("testing: custom type", Some("testing")),
            ("features: custom type", Some("features")),
            ("test(failing): reproduce bug", Some("test")),
            ("test(failing)(dsp): reproduce bug", Some("test")),
            (
                "test(failing)(dsp)(resampling): reproduce bug",
                Some("test"),
            ),
            ("TESTS #234(failing)(dsp)!: reproduce bug", Some("test")),
            ("refactor(core)!: new API", Some("refactor")),
            ("feat!: breaking", Some("feat")),
            ("custom-type: thing", Some("custom-type")),
            ("test #234(failing): reproduce", Some("test")),
            ("docs #290(manual): list Bypass", Some("docs")),
            ("fix #233 #234: editor", Some("fix")),
            ("feat #42(api)!: breaking", Some("feat")),
            ("test #234: coverage", Some("test")),
            ("test #: missing number", None),
            ("test #abc: nonnumeric", None),
            ("test #234oops: malformed", None),
            ("test something: prose", None),
            ("ordinary subject", None),
            ("Fix typo: description", None),
            ("test(): empty scope", None),
            ("test()(dsp): empty first group", None),
            ("test(failing)(): empty last group", None),
            ("test(failing)()(dsp): empty middle group", None),
            ("test((failing))(dsp): nested groups", None),
            ("test(failing)(dsp: unclosed group", None),
            ("test(failing)dsp): missing opening parenthesis", None),
            ("test(failing))dsp): extra closing parenthesis", None),
            ("test(failing) (dsp): separated groups", None),
            ("feat: ", None),
            ("feat(scope: malformed", None),
            ("subject\n\nrefactor: body", None),
        ] {
            let mut c = commit("a", &[]);
            c.subject = subject.into();
            assert_eq!(commit_type(&c).as_deref(), expected, "{subject}");
            c.kind = CommitKind::WorkingTree;
            assert_eq!(commit_type(&c), None);
        }
    }

    #[test]
    fn type_filter_preserves_refs_in_linear_history() {
        for decoration in ["main", "origin/main", "tag: v1.0", "HEAD"] {
            let mut commits = vec![
                commit("feature", &["intermediate"]),
                commit("intermediate", &["main"]),
                commit("main", &["base"]),
                commit("base", &[]),
            ];
            for commit in &mut commits {
                commit.subject = "test: context".into();
            }
            commits[0].decorations = "HEAD -> feature".into();
            commits[2].decorations = decoration.into();
            let mut folds = folds_with(None);
            folds.refresh(&commits).unwrap();
            folds.toggle_type(Some("test"), &commits).unwrap();
            assert_eq!(shown(&folds, &commits), ["feature", "main"]);
            assert_eq!(folds.hidden_count(), 2);
            assert!(!folds.filter_hidden(2, &commits[2]));

            // Watch refresh must follow a moved ref, without retaining its old row.
            commits[2].decorations.clear();
            commits[1].decorations = decoration.into();
            folds.refresh(&commits).unwrap();
            assert_eq!(shown(&folds, &commits), ["feature", "intermediate"]);
            assert_eq!(folds.hidden_count(), 2);
        }
    }

    #[test]
    fn type_filter_preserves_branch_points_through_omitted_history() {
        for omitted in [false, true] {
            let mut commits = vec![
                commit("left", &[if omitted { "omitted-left" } else { "fork" }]),
                commit("right", &["fork"]),
                commit("fork", &["base"]),
                commit("base", &[]),
            ];
            for commit in &mut commits {
                commit.subject = "test: context".into();
            }
            commits[0].decorations = "left".into();
            commits[1].decorations = "right".into();
            let ancestry = HashMap::from([("omitted-left".into(), vec!["fork".into()])]);
            let mut folds = folds_with(Some(ancestry));
            settled(&mut folds, &commits, |f| f.refresh(&commits)).unwrap();
            settled(&mut folds, &commits, |f| {
                f.toggle_type(Some("test"), &commits)
            })
            .unwrap();
            assert_eq!(shown(&folds, &commits), ["left", "right", "fork"]);
            assert_eq!(folds.hidden_count(), 1);
            assert!(!folds.filter_hidden(2, &commits[2]));

            // A refreshed linear history no longer has a branch point.
            commits.remove(1);
            settled(&mut folds, &commits, |f| f.refresh(&commits)).unwrap();
            assert_eq!(shown(&folds, &commits), ["left"]);
            assert_eq!(folds.hidden_count(), 2);
        }
    }

    #[test]
    fn type_filter_retains_hidden_merge_junctions_and_restores_graph() {
        let mut commits = vec![
            commit("tip", &["merge"]),
            commit("merge", &["main", "side"]),
            commit("side", &["base"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        commits[1].subject = "refactor: merge".into();
        let mut folds = folds_with(None);
        folds.refresh(&commits).unwrap();
        folds.toggle_type(Some("refactor"), &commits).unwrap();
        assert_eq!(shown(&folds, &commits), ["tip", "side", "main", "base"]);
        assert!(!folds.visible(1));
        assert!(plain(&folds.graph(1, &commits[1]))
            .iter()
            .all(|row| !row.contains('*')));
        // The hidden merge's two parents remain connected to its junction.
        let side = plain(&folds.graph(2, &commits[2]));
        assert!(
            side.iter()
                .any(|row| row.contains('|') && row.contains('*')),
            "{side:?}"
        );
        folds.toggle_type(None, &commits).unwrap();
        for (i, c) in commits.iter().enumerate() {
            assert!(folds.visible(i));
            assert_eq!(folds.graph(i, c), c.graph);
        }
    }

    #[test]
    fn type_filters_and_merge_folds_are_independent() {
        let mut commits = vec![
            commit("merge", &["main", "side"]),
            commit("side", &["base"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        commits[1].subject = "test: side".into();
        commits[2].subject = "test: main".into();
        let mut folds = folds_with(None);
        folds.refresh(&commits).unwrap();
        commits[0].subject = "feat: merge".into();
        folds.toggle(0, &commits).unwrap();
        folds.toggle_type(Some("test"), &commits).unwrap();
        assert_eq!(shown(&folds, &commits), ["merge", "base"]);
        assert_eq!(folds.hidden_count(), 2);
        folds.toggle_type(None, &commits).unwrap();
        assert_eq!(shown(&folds, &commits), ["merge", "main", "base"]);
        assert_eq!(folds.hidden_count(), 0);
        folds.toggle_type(Some("test"), &commits).unwrap();
        folds.toggle(0, &commits).unwrap();
        assert_eq!(shown(&folds, &commits), ["merge", "base"]);
        assert_eq!(folds.hidden_count(), 2);
    }

    #[test]
    fn type_filters_hide_forks_of_hidden_branches() {
        let mut commits = vec![
            commit("merge", &["main", "side"]),
            commit("side", &["fork"]),
            commit("main", &["fork"]),
            commit("fork", &["base"]),
            commit("base", &[]),
        ];
        commits[0].subject = "Merge branch 'side'".into();
        commits[1].subject = "refactor: side".into();
        commits[2].subject = "feat: main".into();
        commits[3].subject = "fix: fork".into();
        let mut folds = folds_with(None);
        folds.refresh(&commits).unwrap();
        folds.toggle_type(Some("fix"), &commits).unwrap();
        assert_eq!(
            shown(&folds, &commits),
            ["merge", "side", "main", "fork", "base"]
        );
        folds.toggle_type(Some("refactor"), &commits).unwrap();
        assert_eq!(shown(&folds, &commits), ["main", "base"]);
        assert_eq!(folds.hidden_count(), 3);
        // Nor is the hidden merge's empty lane drawn.
        for i in [2, 4] {
            assert_eq!(plain(&folds.graph(i, &commits[i])), ["* "]);
        }
        // Folding the merge also leaves its fork no shown lane.
        folds.toggle_type(Some("refactor"), &commits).unwrap();
        folds.toggle(0, &commits).unwrap();
        assert_eq!(shown(&folds, &commits), ["merge", "main", "base"]);
    }

    #[test]
    fn type_filter_counts_junctions_shared_only_by_merged_branches() {
        let mut commits = vec![
            commit("merge", &["main", "left", "right"]),
            commit("left", &["side-base"]),
            commit("right", &["side-base"]),
            commit("side-base", &["base"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        commits[0].subject = "Merge branches".into();
        commits[1].subject = "test: left".into();
        commits[2].subject = "test: right".into();
        commits[3].subject = "feat: shared side change".into();
        let mut folds = folds_with(None);
        folds.refresh(&commits).unwrap();
        folds.toggle_type(Some("test"), &commits).unwrap();
        assert_eq!(
            shown(&folds, &commits),
            ["merge", "side-base", "main", "base"]
        );

        folds.toggle_type(Some("feat"), &commits).unwrap();
        assert_eq!(shown(&folds, &commits), ["main", "base"]);
    }

    #[test]
    fn type_filters_hide_merges_of_only_hidden_commits() {
        let mut commits = vec![
            commit("merge", &["main", "side"]),
            commit("side", &["side-base"]),
            commit("side-base", &["base"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        commits[0].subject = "Merge branch 'side'".into();
        commits[1].subject = "test: side".into();
        commits[2].subject = "docs: side".into();
        let mut folds = folds_with(None);
        folds.refresh(&commits).unwrap();
        folds.toggle_type(Some("test"), &commits).unwrap();
        assert_eq!(
            shown(&folds, &commits),
            ["merge", "side-base", "main", "base"]
        );
        folds.toggle_type(Some("docs"), &commits).unwrap();
        for folded in [false, true] {
            assert_eq!(shown(&folds, &commits), ["main", "base"]);
            assert_eq!(folds.hidden_count(), 3);
            // Following a link to it shows the type of what it merged.
            assert_eq!(folds.hiding_type(0, &commits[0]).as_deref(), Some("test"));
            if !folded {
                folds.toggle(0, &commits).unwrap();
            }
        }
        // A merge with a shown type, or a ref, stays.
        for (subject, decorations) in [("feat: merge", ""), ("test: merge", "tag: v1")] {
            commits[0].subject = subject.into();
            commits[0].decorations = decorations.into();
            folds.refresh(&commits).unwrap();
            assert_eq!(shown(&folds, &commits), ["merge", "main", "base"]);
        }
    }

    #[test]
    fn folded_merge_reconnects_interleaved_lanes_and_restores_original_graph() {
        let commits = vec![
            commit("merge", &["main", "side"]),
            commit("unrelated", &["base"]),
            commit("side", &["base"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        let mut folds = LogFolds::default();
        folds.refresh(&commits).unwrap();
        folds.toggle(0, &commits).unwrap();
        assert!(!folds.visible(2));
        assert_eq!(plain(&folds.graph(0, &commits[0])), ["* "]);
        assert_eq!(plain(&folds.graph(1, &commits[1])), ["| * "]);
        assert_eq!(plain(&folds.graph(3, &commits[3])), ["* | "]);
        assert_eq!(plain(&folds.graph(4, &commits[4])), ["|/ ", "* "]);
        folds.toggle(0, &commits).unwrap();
        for (i, commit) in commits.iter().enumerate() {
            assert!(folds.visible(i));
            assert_eq!(folds.graph(i, commit), commit.graph);
        }
    }

    #[test]
    fn revealing_shared_history_opens_its_nearest_fold_but_keeps_other_folds() {
        let commits = vec![
            commit("one", &["base", "shared"]),
            commit("two", &["base", "shared"]),
            commit("three", &["base", "other"]),
            commit("shared", &["base"]),
            commit("other", &["base"]),
            commit("base", &[]),
        ];
        let mut folds = LogFolds::default();
        folds.refresh(&commits).unwrap();
        // Folding one merge alone cannot hide what the other still shows.
        assert_eq!(folds.marker(0), None);
        let error = folds.toggle(0, &commits).unwrap_err();
        assert!(error.contains("other shown history"), "{error}");
        folds.toggle_all(0, &commits).unwrap();
        assert_eq!(shown(&folds, &commits), ["one", "two", "three", "base"]);
        folds.reveal(3, &commits);
        assert_eq!(
            shown(&folds, &commits),
            ["one", "two", "three", "shared", "base"]
        );
        assert_eq!(folds.marker(2), Some("▶"));
    }

    #[test]
    fn shared_merge_folds_count_the_whole_hidden_topic() {
        let commits = vec![
            commit("one", &["base", "s3"]),
            commit("two", &["base", "s3"]),
            commit("s3", &["s2"]),
            commit("s2", &["s1"]),
            commit("s1", &["base"]),
            commit("base", &[]),
        ];
        for merge in [0, 1] {
            let mut folds = LogFolds::default();
            folds.refresh(&commits).unwrap();
            folds.toggle_all(merge, &commits).unwrap();
            assert_eq!(shown(&folds, &commits), ["one", "two", "base"]);
            assert_eq!(folds.label(merge), " · 3 merged commits");
            folds.toggle(merge, &commits).unwrap();
            assert!((0..commits.len()).all(|row| folds.visible(row)));
        }
    }

    #[test]
    fn loaded_side_history_shows_a_disclosure_marker() {
        let commits = vec![
            commit("merge", &["main", "side"]),
            commit("side", &["base"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        let mut folds = LogFolds::default();
        folds.refresh(&commits).unwrap();
        assert_eq!(folds.marker(0), Some("▼"));
    }

    #[test]
    fn a_fold_hiding_nothing_is_never_shown_as_folded() {
        // The topic continued after it was merged, and its newer commit
        // still shows everything the merge brought in.
        let commits = vec![
            commit("continued", &["side"]),
            commit("merge", &["main", "side"]),
            commit("main", &["base"]),
            commit("side", &["base"]),
            commit("base", &[]),
        ];
        let mut folds = LogFolds::from(Folds {
            start_collapsed: true,
            ..Folds::default()
        });
        folds.refresh(&commits).unwrap();
        assert_eq!(folds.marker(1), None);
        assert_eq!(folds.label(1), "");
        assert!(folds.toggle(1, &commits).is_err());
        assert!(folds.toggle_all(1, &commits).is_err());
        assert!((0..commits.len()).all(|i| folds.visible(i)));
    }

    #[test]
    fn folded_graph_colours_lanes_like_git() {
        let commits = vec![
            commit("merge", &["main", "side"]),
            commit("unrelated", &["base"]),
            commit("side", &["base"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        let mut folds = LogFolds::default();
        folds.refresh(&commits).unwrap();
        folds.toggle(0, &commits).unwrap();
        let row = &folds.graph(1, &commits[1])[0];
        assert!(row.contains("\x1b[3"), "{row:?}");
    }

    #[test]
    fn folding_all_without_foldable_merges_explains_why() {
        let commits = vec![commit("one", &["base"]), commit("base", &[])];
        assert!(LogFolds::default().toggle_all(0, &commits).is_err());
    }

    #[test]
    fn first_parent_history_offers_no_folds_without_an_ancestry_walk() {
        // As in a --first-parent log, side parents are never loaded and each
        // row below a merge is its mainline history.
        let commits = vec![
            commit("two", &["one", "side two"]),
            commit("one", &["base", "side one"]),
            commit("base", &[]),
        ];
        let mut folds = folds_with(None);
        folds.start_collapsed = true;
        folds.refresh(&commits).unwrap();
        assert!((0..commits.len()).all(|i| folds.marker(i).is_none()));
        let error = folds.toggle_all(0, &commits).unwrap_err();
        assert!(error.contains("No foldable merges"), "{error}");
    }

    #[test]
    fn nonmatching_type_filter_does_not_restore_an_omitted_merge_junction() {
        // Git omitted the merge (for example, with --grep), but both of its
        // parents are loaded. Redrawing must keep the first-parent projection
        // through omitted ancestry instead of adding a split below tip.
        let commits = vec![
            commit("tip", &["omitted merge"]),
            commit("main", &["base"]),
            commit("side", &["base"]),
            commit("base", &[]),
        ];
        let ancestry =
            Ancestry::from([("omitted merge".into(), vec!["main".into(), "side".into()])]);
        let mut folds = folds_with(Some(ancestry));
        settled(&mut folds, &commits, |f| f.refresh(&commits)).unwrap();
        settled(&mut folds, &commits, |f| {
            f.toggle_type(Some("nonexistent"), &commits)
        })
        .unwrap();

        assert_eq!(folds.hidden_count(), 0);
        assert_eq!(shown(&folds, &commits), ["tip", "main", "side", "base"]);
        assert_eq!(plain(&folds.graph(1, &commits[1])), ["* "]);
        assert_eq!(plain(&folds.graph(2, &commits[2])), ["| * "]);
    }

    #[test]
    fn filtered_out_side_parents_are_not_resolved_by_bulk_folding() {
        // As in a --grep log, the side tip is omitted but an older side commit
        // matched. Only folding this merge on request reads the ancestry.
        let commits = vec![
            commit("merge", &["main", "omitted tip"]),
            commit("older side", &["base"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        let ancestry = Ancestry::from([("omitted tip".into(), vec!["older side".into()])]);
        let mut folds = LogFolds::from(Folds {
            start_collapsed: true,
            ..folds_with(None).folds
        });
        settled(&mut folds, &commits, |f| f.refresh(&commits)).unwrap();
        assert_eq!(folds.marker(0), None);
        assert!(folds.visible(1));
        let error = folds.toggle_all(0, &commits).unwrap_err();
        assert!(error.contains("No foldable merges"), "{error}");
        // The Unicode graph's own read fails without Git.
        folds.settle(&commits);
        folds.load_ancestry = folds_with(Some(ancestry)).folds.load_ancestry;
        settled(&mut folds, &commits, |f| f.toggle(0, &commits)).unwrap();
        assert_eq!(shown(&folds, &commits), ["merge", "main", "base"]);
        assert_eq!(folds.hidden_count(), 0);
        assert_eq!(folds.label(0), " · 1 merged commit");
    }

    #[test]
    fn requests_waiting_for_omitted_history_apply_once_it_is_read() {
        let commits = vec![
            commit("merge", &["main", "omitted"]),
            commit("test: side", &["base"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        let ancestry = Ancestry::from([("omitted".into(), vec!["test: side".into()])]);
        let mut folds = folds_with(Some(ancestry));
        folds.ascii_graph = true;
        folds.refresh(&commits).unwrap();
        // Requests keep what they ask for, shown as far as possible.
        folds.toggle_type(Some("test"), &commits).unwrap();
        assert!(folds.reading());
        assert!(folds.hidden_types.contains("test"));
        folds.toggle(0, &commits).unwrap();
        assert!(folds.reading());
        assert_eq!(folds.marker(0), Some("▶"));
        assert!((0..commits.len()).all(|i| folds.visible(i)));
        // New commits restart the read they wait for.
        let mut commits = commits;
        commits.insert(0, commit("new", &["merge"]));
        folds.refresh(&commits).unwrap();
        assert!(folds.reading());
        folds.settle(&commits).unwrap().unwrap();
        assert_eq!(shown(&folds, &commits), ["new", "merge", "main", "base"]);
        assert_eq!(folds.label(1), " · 1 merged commit");
    }

    #[test]
    fn refreshes_read_only_the_history_of_new_revisions() {
        /// Folds that record how many of the oldest revisions each read
        /// of omitted history skips.
        fn recording() -> (LogFolds, std::sync::Arc<std::sync::Mutex<Vec<usize>>>) {
            let reads = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let folds = LogFolds::from(Folds {
                start_collapsed: true,
                load_ancestry: Box::new({
                    let reads = reads.clone();
                    move |commits, known| {
                        reads.lock().unwrap().push(known);
                        git::log_ancestry(commits, known)
                    }
                }),
                ..Folds::default()
            });
            (folds, reads)
        }
        use crate::git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let tree = git(&["mktree"]);
        let commit = |name: &str, parents: &[&String]| {
            let mut args = vec!["commit-tree", &tree, "-m", name];
            for parent in parents {
                args.extend(["-p", parent]);
            }
            git(&args)
        };
        // Omitted commits lack "keep", which the filter matches.
        let base = commit("keep base", &[]);
        let o1 = commit("o1", &[&base]);
        let s1 = commit("keep s1", &[&o1]);
        let m1 = commit("keep m1", &[&base]);
        let merge1 = commit("keep merge1", &[&m1, &s1]);
        git(&["update-ref", "refs/heads/main", &merge1]);
        git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
        // New history joins the old through omitted commits, old and new.
        let o2 = commit("o2", &[&merge1]);
        let s2 = commit("keep s2", &[&o2]);
        let o3 = commit("o3", &[&o1]);
        let s3 = commit("keep s3", &[&o3]);
        let m2 = commit("keep m2", &[&merge1]);
        let merge2 = commit("keep merge2", &[&m2, &s2, &s3]);

        for limit in [None, Some("-n6")] {
            let args: Vec<String> = ["--grep=keep"]
                .into_iter()
                .chain(limit)
                .map(Into::into)
                .collect();
            git(&["update-ref", "refs/heads/main", &merge1]);
            let old = git::load_log(&args).unwrap();
            let (mut folds, reads) = recording();
            settled(&mut folds, &old, |f| f.refresh(&old)).unwrap();
            assert!(!folds.visible(1), "{limit:?}: merge1 folds s1");

            git(&["update-ref", "refs/heads/main", &merge2]);
            let new = git::load_log(&args).unwrap();
            folds.refresh(&new).unwrap();
            // Old folds stay applied while new history is read.
            assert!(folds.partly_read(), "{limit:?}");
            let row = |hash: &str| new.iter().position(|c| c.hash == hash);
            assert!(folds.visible(row(&merge1).unwrap()), "{limit:?}");
            if let Some(s1) = row(&s1) {
                assert!(!folds.visible(s1), "{limit:?}");
            }
            folds.settle(&new).unwrap().unwrap();

            let mut fresh = LogFolds::from(Folds {
                start_collapsed: true,
                ..Folds::default()
            });
            settled(&mut fresh, &new, |f| f.refresh(&new)).unwrap();
            let kept = (new.iter())
                .filter(|c| old.iter().any(|o| o.hash == c.hash))
                .count();
            // Old rows stay, some dropping off below under the limit.
            assert!(kept > 0 && kept < new.len());
            assert_eq!(kept < old.len(), limit.is_some());
            assert_eq!(*reads.lock().unwrap(), [0, kept], "{limit:?}");
            assert_eq!(
                folds.known.as_ref().unwrap().ancestry,
                fresh.known.as_ref().unwrap().ancestry,
                "{limit:?}"
            );
            assert_same_layout(&folds, &fresh, &new);

            // A refresh during the first read extends it once it completes,
            // rather than restarting it.
            let (mut racing, racing_reads) = recording();
            racing.refresh(&old).unwrap();
            racing.refresh(&new).unwrap();
            assert!(racing.reading(), "{limit:?}");
            racing.settle(&new).unwrap().unwrap();
            assert!(racing.partly_read(), "{limit:?}");
            racing.settle(&new).unwrap().unwrap();
            assert_eq!(*racing_reads.lock().unwrap(), [0, kept], "{limit:?}");
            assert_eq!(
                racing.known.as_ref().unwrap().ancestry,
                fresh.known.as_ref().unwrap().ancestry,
                "{limit:?}"
            );
            assert_same_layout(&racing, &fresh, &new);

            // Rows dropping off below need no read.
            if limit.is_some() {
                let mut fewer = new.clone();
                fewer.pop();
                folds.refresh(&fewer).unwrap();
                assert!(!folds.partly_read());
                fresh.known = None;
                settled(&mut fresh, &fewer, |f| f.refresh(&fewer)).unwrap();
                assert_eq!(
                    folds.known.as_ref().unwrap().ancestry,
                    fresh.known.as_ref().unwrap().ancestry
                );
                assert_eq!(reads.lock().unwrap().len(), 2);
            }
        }
    }

    #[test]
    fn revealed_rows_stay_shown_once_omitted_history_is_read() {
        let commits = vec![
            commit("merge", &["main", "side"]),
            commit("side", &["omitted"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        let ancestry = Ancestry::from([("omitted".into(), vec!["base".into()])]);
        let mut folds = LogFolds::from(Folds {
            start_collapsed: true,
            ..folds_with(Some(ancestry)).folds
        });
        folds.refresh(&commits).unwrap();
        assert!(folds.reading());
        folds.reveal(1, &commits);
        folds.settle(&commits).unwrap().unwrap();
        assert!(folds.visible(1));
        assert_eq!(folds.marker(0), Some("▼"));
    }

    #[test]
    fn new_commits_on_top_keep_folds_and_ancestry() {
        let commits = vec![
            commit("merge", &["main", "omitted"]),
            commit("side", &["base"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        let ancestry = Ancestry::from([("omitted".into(), vec!["side".into()])]);
        let mut folds = folds_with(Some(ancestry));
        settled(&mut folds, &commits, |f| f.refresh(&commits)).unwrap();
        settled(&mut folds, &commits, |f| f.toggle(0, &commits)).unwrap();
        // An unchanged history keeps its ancestry, so this needs no Git.
        folds.load_ancestry = folds_with(None).folds.load_ancestry;
        settled(&mut folds, &commits, |f| f.refresh(&commits)).unwrap();
        assert!(!folds.visible(1));
        let mut refreshed = vec![commit("new", &["merge"])];
        refreshed.extend(commits);
        // Changed history must be read again, keeping folds meanwhile.
        folds.refresh(&refreshed).unwrap();
        assert!(!folds.reading());
        assert!(!folds.visible(2));
        assert!(folds.settle(&refreshed).unwrap().is_err());
        assert!((0..refreshed.len()).all(|i| folds.visible(i)));
    }

    #[test]
    fn side_parent_in_mainline_history_shows_no_disclosure_marker() {
        // As with rewritten parents under --full-history -- path, the loaded
        // side parent is also an ancestor of the first parent.
        let commits = vec![
            commit("merge", &["main", "old"]),
            commit("main", &["old"]),
            commit("unrelated", &["base"]),
            commit("old", &["base"]),
            commit("base", &[]),
        ];
        let mut folds = LogFolds::default();
        folds.refresh(&commits).unwrap();
        assert_eq!(folds.marker(0), None);
        let error = folds.toggle(0, &commits).unwrap_err();
        assert!(error.contains("No merged commits"), "{error}");
    }

    #[test]
    fn folding_after_a_failed_refresh_folds_on_the_first_press() {
        let commits = vec![
            commit("merge", &["main", "side"]),
            commit("side", &["base"]),
            commit("main", &["filtered"]),
            commit("filtered", &["base", "omitted"]),
            commit("base", &[]),
        ];
        let ancestry = Ancestry::from([("omitted".into(), vec!["base".into()])]);
        let mut folds = folds_with(Some(ancestry.clone()));
        settled(&mut folds, &commits, |f| f.refresh(&commits)).unwrap();
        settled(&mut folds, &commits, |f| f.toggle(0, &commits)).unwrap();
        folds.load_ancestry = folds_with(None).folds.load_ancestry;
        folds.known = None;
        assert!(settled(&mut folds, &commits, |f| f.refresh(&commits)).is_err());
        // The failure leaves the Log unfolded, so z must fold what is shown.
        assert!(folds.visible(1));
        assert_eq!(folds.marker(0), Some("▼"));
        folds.load_ancestry = folds_with(Some(ancestry)).folds.load_ancestry;
        settled(&mut folds, &commits, |f| f.toggle(0, &commits)).unwrap();
        assert!(!folds.visible(1));
        assert_eq!(folds.marker(0), Some("▶"));
    }

    #[test]
    fn filters_after_a_failed_refresh_draw_the_unfolded_log() {
        let commits = vec![
            commit("merge", &["main", "side"]),
            commit("side", &["base"]),
            commit("main", &["filtered"]),
            commit("filtered", &["base", "omitted"]),
            commit("base", &[]),
        ];
        let ancestry = Ancestry::from([("omitted".into(), vec!["base".into()])]);
        let mut folds = folds_with(Some(ancestry));
        settled(&mut folds, &commits, |f| f.refresh(&commits)).unwrap();
        settled(&mut folds, &commits, |f| f.toggle(0, &commits)).unwrap();
        folds.load_ancestry = folds_with(None).folds.load_ancestry;
        folds.known = None;
        assert!(settled(&mut folds, &commits, |f| f.refresh(&commits)).is_err());
        // The saved fold must not be drawn while the Log shows its side.
        folds.toggle_type(Some("nonexistent"), &commits).unwrap();
        let mut expected = folds_with(None);
        settled(&mut expected, &commits, |f| f.refresh(&commits)).unwrap();
        expected.toggle_type(Some("nonexistent"), &commits).unwrap();
        assert_same_layout(&folds, &expected, &commits);
    }

    #[test]
    fn interior_folding_preserves_commits_reached_from_another_tip() {
        let commits = vec![
            commit("merge", &["main", "side"]),
            commit("other", &["middle"]),
            commit("side", &["middle"]),
            commit("middle", &["base"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        let mut folds = LogFolds::default();
        folds.refresh(&commits).unwrap();
        assert!(folds.toggle_at(3, &commits).unwrap());
        assert!(!folds.visible(2));
        assert!(folds.visible(3));
    }

    #[test]
    fn only_commits_that_a_merge_brought_in_offer_to_fold_it() {
        let commits = vec![
            commit("merge", &["main", "side"]),
            commit("unmerged", &["base"]),
            commit("side", &["base"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        let mut folds = LogFolds::default();
        folds.refresh(&commits).unwrap();
        let offered: Vec<_> = (0..commits.len())
            .filter(|&index| folds.in_merge(index, &commits))
            .collect();
        assert_eq!(offered, [2]);
    }

    #[test]
    fn interior_folding_skips_ancestry_on_the_trunk_or_without_merge_rows() {
        let trunk = [
            commit("merge", &["main", "omitted-side"]),
            commit("main", &["omitted-main"]),
            commit("base", &[]),
        ];
        for (commits, index) in [(&trunk[..], 1), (&trunk[1..], 1)] {
            let mut folds = folds_with(None);
            folds.ascii_graph = true;
            folds.refresh(commits).unwrap();
            assert!(folds.view.graph.unknown_below.is_some());
            assert!(!folds.toggle_at(index, commits).unwrap());
            assert!(!folds.loading());
        }
    }

    #[test]
    fn interior_folding_waits_for_omitted_ancestry_and_reports_read_failures() {
        let commits = vec![
            commit("outer", &["main", "omitted"]),
            commit("inner", &["topic", "side"]),
            commit("side", &["middle"]),
            commit("middle", &["topic"]),
            commit("topic", &["base"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        let ancestry = Ancestry::from([("omitted".into(), vec!["inner".into()])]);
        let mut folds = folds_with(Some(ancestry));
        folds.refresh(&commits).unwrap();
        assert!(folds.toggle_at(3, &commits).unwrap());
        assert!(folds.reading());
        assert!(folds.visible(3));
        folds.settle(&commits).unwrap().unwrap();
        assert_eq!(folds.shown_or_containing(3), 1);
        assert!(!folds.visible(3));
        assert!(folds.visible(4));
        assert!(folds.visible(0));

        let mut failed = folds_with(None);
        failed.refresh(&commits).unwrap();
        failed.toggle_at(3, &commits).unwrap();
        assert_eq!(failed.settle(&commits).unwrap().unwrap_err(), "no Git");
        assert!((0..commits.len()).all(|index| failed.visible(index)));

        // A trunk row has nothing to fold, so it keeps the failed read's
        // choices for a refresh to apply.
        let mut failed = folds_with(None);
        failed.refresh(&commits).unwrap();
        failed.toggle(0, &commits).unwrap();
        assert_eq!(failed.settle(&commits).unwrap().unwrap_err(), "no Git");
        assert!(!failed.toggle_at(5, &commits).unwrap());
        assert!(failed.collapsed.contains("outer"));
        assert_eq!(failed.status().unwrap_err(), "no Git");
    }

    #[test]
    fn nested_folds_keep_mainline_that_a_topic_merged_back() {
        // The topic merged master's m1 before master merged the topic, so
        // m1 is merged by x but is mainline history of the outer merge.
        let commits = vec![
            commit("outer", &["m2", "t2"]),
            commit("t2", &["x"]),
            commit("x", &["t1", "m1"]),
            commit("t1", &["base"]),
            commit("m2", &["m1"]),
            commit("m1", &["base"]),
            commit("base", &[]),
        ];
        let mut folds = LogFolds::default();
        folds.refresh(&commits).unwrap();
        assert!(!folds.toggle_at(5, &commits).unwrap());
        folds.toggle_all(0, &commits).unwrap();
        assert_eq!(shown(&folds, &commits), ["outer", "m2", "m1", "base"]);
        assert_eq!(folds.label(0), " · 3 merged commits");
        // Expanded, the outer merge shows x, whose merged m1 is still shown.
        folds.toggle(0, &commits).unwrap();
        assert!((0..commits.len()).all(|i| folds.visible(i)));
        assert_eq!(folds.marker(2), None);
    }

    fn assert_same_layout(folds: &LogFolds, expected: &LogFolds, commits: &[Commit]) {
        for (i, commit) in commits.iter().enumerate() {
            assert_eq!(folds.visible(i), expected.visible(i), "row {i}");
            assert_eq!(folds.marker(i), expected.marker(i), "row {i}");
            assert_eq!(folds.label(i), expected.label(i), "row {i}");
            assert_eq!(
                plain(&folds.graph(i, commit)),
                plain(&expected.graph(i, commit)),
                "row {i}"
            );
        }
    }

    #[test]
    fn filters_preserve_connections_of_a_fold_that_hides_nothing() {
        let commits = vec![
            commit("m4", &["m3", "o"]),
            commit("o", &["m3"]),
            commit("m3", &["m2", "t2"]),
            commit("t2", &["sync"]),
            commit("sync", &["t1", "m1"]),
            commit("m2", &["m1"]),
            commit("t1", &["base"]),
            commit("m1", &["base"]),
            commit("base", &[]),
        ];
        let mut folds = LogFolds::default();
        folds.refresh(&commits).unwrap();
        folds.toggle_all(0, &commits).unwrap();
        folds.toggle(2, &commits).unwrap();
        // Expanding m3 leaves sync's saved fold with nothing to hide.
        let mut expected = LogFolds::default();
        expected.refresh(&commits).unwrap();
        expected.toggle(0, &commits).unwrap();
        assert_same_layout(&folds, &expected, &commits);

        // Even a filter matching no commits redraws the graph. It must
        // preserve sync's connection to m1, just like an unfolded merge.
        folds.toggle_type(Some("nonexistent"), &commits).unwrap();
        expected.toggle_type(Some("nonexistent"), &commits).unwrap();
        assert_eq!(folds.hidden_count(), 0);
        assert_same_layout(&folds, &expected, &commits);

        folds.toggle_merges(&commits).unwrap();
        expected.toggle_merges(&commits).unwrap();
        assert_same_layout(&folds, &expected, &commits);
        folds.toggle_type(None, &commits).unwrap();
        expected.toggle_type(None, &commits).unwrap();
        assert_same_layout(&folds, &expected, &commits);
    }

    #[test]
    fn a_fold_that_hides_nothing_draws_like_an_unfolded_merge() {
        // The topic merged m1 back in with sync. Z folds sync inside m3, but
        // once m3 is expanded, sync's fold hides nothing.
        let commits = vec![
            commit("m4", &["m3", "o"]),
            commit("o", &["m3"]),
            commit("m3", &["m2", "t2"]),
            commit("t2", &["sync"]),
            commit("sync", &["t1", "m1"]),
            commit("m2", &["m1"]),
            commit("t1", &["base"]),
            commit("m1", &["base"]),
            commit("base", &[]),
        ];
        let mut folds = LogFolds::default();
        folds.refresh(&commits).unwrap();
        folds.toggle_all(0, &commits).unwrap();
        folds.toggle(2, &commits).unwrap();
        let mut expected = LogFolds::default();
        expected.refresh(&commits).unwrap();
        expected.toggle(0, &commits).unwrap();
        assert_same_layout(&folds, &expected, &commits);

        // A branch that continues a folded topic leaves m1 nothing to hide.
        let before = vec![
            commit("m2", &["m1", "s2"]),
            commit("s2", &["m1"]),
            commit("m1", &["main", "side"]),
            commit("side", &["base"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        let mut folds = LogFolds::default();
        folds.refresh(&before).unwrap();
        folds.toggle_all(0, &before).unwrap();
        let mut after = vec![commit("continued", &["side"])];
        after.extend(before);
        folds.refresh(&after).unwrap();
        let mut expected = LogFolds::default();
        expected.refresh(&after).unwrap();
        expected.toggle(1, &after).unwrap();
        assert_same_layout(&folds, &expected, &after);
    }

    #[test]
    fn ancestry_keeps_only_omitted_commits_that_lead_to_rows() {
        // As in a count-limited --all log, an old branch's long omitted
        // history leads to no row, so it must not grow every layout.
        let commits = vec![
            commit("merge", &["main", "omitted side"]),
            commit("old tip", &["old 0"]),
            commit("side", &["base"]),
            commit("main", &["base"]),
            commit("base", &["older"]),
        ];
        let mut ancestry: Ancestry = (0..1000)
            .map(|i| (format!("old {i}"), vec![format!("old {}", i + 1)]))
            .collect();
        ancestry.insert("omitted side".into(), vec!["side".into()]);
        let mut folds = folds_with(Some(ancestry));
        settled(&mut folds, &commits, |f| f.refresh(&commits)).unwrap();
        settled(&mut folds, &commits, |f| f.toggle(0, &commits)).unwrap();
        assert_eq!(
            shown(&folds, &commits),
            ["merge", "old tip", "main", "base"]
        );
        assert_eq!(folds.view.graph.parents.len(), commits.len() + 1);
        settled(&mut folds, &commits, |f| f.refresh(&commits)).unwrap();
        assert_eq!(folds.view.graph.parents.len(), commits.len() + 1);
    }

    #[test]
    fn lines_move_one_lane_per_row_like_git() {
        assert_eq!(
            plain(&transitions(&[(0, 0, "31"), (0, 2, "32")], 2)),
            ["|\\ "]
        );
        assert_eq!(
            plain(&transitions(&[(0, 0, "31"), (2, 0, "32")], 2)),
            ["|/ "]
        );
        assert_eq!(
            plain(&transitions(&[(0, 0, "31"), (4, 0, "32")], 3)),
            ["|  / ", "|/ "]
        );
    }

    #[test]
    fn crossing_routes_do_not_turn_into_a_shared_parent() {
        assert_eq!(
            plain(&transitions(&[(0, 2, "31"), (2, 0, "32")], 2)),
            [" X "]
        );
    }

    #[test]
    fn connected_routes_keep_forks_joins_and_crossings_distinct() {
        assert_eq!(
            plain(&connected_transitions(&[(0, 0, "31"), (0, 2, "32")], 2)),
            ["├─╮ "]
        );
        assert_eq!(
            plain(&connected_transitions(&[(0, 0, "31"), (2, 0, "31")], 2)),
            ["├─╯ "]
        );
        assert_eq!(
            plain(&connected_transitions(&[(0, 4, "31"), (2, 2, "32")], 3)),
            ["╰─┼─╮ "]
        );
        assert_eq!(
            plain(&connected_transitions(&[(0, 2, "31"), (2, 0, "32")], 2)),
            ["╰─┼─╮ ", "╭─╯ │ ", "│ ╭─╯ "]
        );
        // A fork can join an occupied destination in one row, without
        // detouring past it. Include the two distances from the reported graph.
        for (edges, width, expected) in [
            (vec![(0, 0, "31"), (0, 2, "32"), (2, 2, "32")], 2, "│╲│ "),
            (
                vec![(0, 0, "31"), (0, 4, "33"), (2, 2, "32"), (4, 4, "33")],
                3,
                "│╰┼╮│ ",
            ),
            (
                vec![(0, 0, "31"), (2, 2, "32"), (4, 4, "33"), (4, 0, "31")],
                3,
                "│╭┼╯│ ",
            ),
            (
                vec![
                    (0, 0, "31"),
                    (0, 6, "34"),
                    (2, 2, "32"),
                    (4, 4, "33"),
                    (6, 6, "34"),
                ],
                4,
                "│╰┼─┼╮│ ",
            ),
        ] {
            assert_eq!(plain(&connected_transitions(&edges, width)), [expected]);
        }
        for (edges, expected) in [
            (vec![(0, 0, "31"), (2, 2, "32"), (4, 2, "33")], "│ ├─╯ "),
            (vec![(0, 2, "31"), (2, 2, "32"), (4, 4, "33")], "╰─┤ │ "),
            (vec![(0, 0, "31"), (2, 2, "32"), (4, 0, "33")], "├─┼─╯ "),
            (vec![(0, 0, "31"), (2, 0, "32"), (4, 0, "33")], "├─┴─╯ "),
        ] {
            assert_eq!(plain(&connected_transitions(&edges, 3)), [expected]);
        }
        // The source can continue while the destination starts a new lane.
        // This is the reported split around an intervening vertical track,
        // rather than a whole-lane move.
        assert_eq!(
            plain(&connected_transitions(
                &[
                    (0, 0, "31"),
                    (2, 2, "32"),
                    (4, 4, "33"),
                    (4, 8, "34"),
                    (6, 6, "35")
                ],
                5,
            )),
            ["│ │ ├─┼─╮ "]
        );
        // Moving a whole lane to a new track needs rounded elbows too,
        // including the reported move across an intervening vertical lane.
        for (from, to, expected) in [
            (4_usize, 8_usize, "│ │ ╰─┼─╮ "),
            (8, 4, "│ │ ╭─┼─╯ "),
            (4, 6, "│ │ ╰─╮ "),
            (6, 4, "│ │ ╭─╯ "),
        ] {
            let mut edges = vec![(0, 0, "31"), (2, 2, "32"), (from, to, "33")];
            if from.abs_diff(to) > 2 {
                edges.push((6, 6, "34"));
            }
            assert_eq!(plain(&connected_transitions(&edges, 5)), [expected]);
        }
        // Cycles still need a temporary lane, including when both sources
        // also continue straight.
        assert_eq!(
            plain(&connected_transitions(
                &[(0, 0, "31"), (0, 2, "32"), (2, 2, "32"), (2, 0, "31")],
                2
            )),
            ["├─┼─╮ ", "│╱│ │ ", "│ ├─╯ "]
        );
    }

    #[test]
    fn expanded_merge_opens_its_branch_across_an_existing_track() {
        let commits = vec![
            commit("top", &["left", "middle", "split", "through"]),
            commit("split", &["main", "side"]),
            commit("through", &[]),
            commit("main", &[]),
            commit("side", &[]),
            commit("middle", &[]),
            commit("left", &[]),
        ];
        let mut folds = LogFolds::default();
        folds.refresh(&commits).unwrap();
        assert_eq!(
            plain(&folds.display_graph(1, &commits[1])).last().unwrap(),
            "│ │ ●─┼─╮ "
        );
        assert_eq!(plain(&folds.display_graph(2, &commits[2])), ["│ │ │ ● │ "]);
        assert_eq!(folds.display_height(2, &commits[2]), 1);
    }

    #[test]
    fn connected_junctions_keep_the_colour_of_their_lane() {
        let painted = |cells: &[(char, &str)]| {
            let row: String = cells.iter().map(|&(c, colour)| paint(c, colour)).collect();
            vec![format!("{row} ")]
        };
        assert_eq!(
            connected_transitions(&[(0, 0, "31"), (0, 2, "32")], 2),
            painted(&[('├', "31"), ('─', "32"), ('╮', "32")])
        );
        assert_eq!(
            connected_transitions(&[(0, 0, "31"), (2, 0, "32")], 2),
            painted(&[('├', "31"), ('─', "32"), ('╯', "32")])
        );
    }

    #[test]
    fn connected_routes_reach_exactly_their_original_destinations() {
        // Trace the rendered characters rather than the router's bookkeeping.
        // At a crossing, horizontal and vertical paths remain independent.
        let mut seed = 19_u32;
        for case in 0..300 {
            let width = 2 + case % 6;
            let mut edges = Vec::new();
            for from in 0..width {
                for to in 0..width {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    if (seed >> 16).is_multiple_of(4) {
                        edges.push((2 * from, 2 * to, "31"));
                    }
                }
            }
            let rows: Vec<Vec<char>> = plain(&connected_transitions(&edges, width))
                .iter()
                .map(|row| row.chars().collect())
                .collect();
            for from in 0..width {
                let expected: HashSet<_> = edges
                    .iter()
                    .filter_map(|&(source, to, _)| (source == 2 * from).then_some(to))
                    .collect();
                if expected.is_empty() {
                    continue;
                }
                // Entries identify the side through which a path entered a cell.
                let mut todo = vec![(2 * from, 0, 'u')];
                let mut seen = HashSet::new();
                let mut actual = HashSet::new();
                while let Some((x, y, entry)) = todo.pop() {
                    if y == rows.len() {
                        actual.insert(x);
                        continue;
                    }
                    if !seen.insert((x, y, entry)) {
                        continue;
                    }
                    let glyph = |x: usize| rows[y].get(x).copied().unwrap_or(' ');
                    match entry {
                        'u' => {
                            // Diagonals depart from the lane's top boundary;
                            // any vertical in that lane continues independently.
                            if matches!(glyph(x), '│' | '┼' | '├' | '┤') {
                                todo.push((x, y + 1, 'u'));
                            }
                            match glyph(x) {
                                '╰' | '├' => todo.push((x + 1, y, 'l')),
                                '╯' | '┤' => todo.push((x - 1, y, 'r')),
                                '┴' => todo.extend([(x + 1, y, 'l'), (x - 1, y, 'r')]),
                                _ => {}
                            }
                            // Lanes are even columns; gap elbows belong to
                            // the lane they leave from.
                            match glyph(x + 1) {
                                '╲' => todo.push((x + 2, y + 1, 'u')),
                                '╰' => todo.push((x + 2, y, 'l')),
                                _ => {}
                            }
                            if x > 0 {
                                match glyph(x - 1) {
                                    '╱' => todo.push((x - 2, y + 1, 'u')),
                                    '╯' => todo.push((x - 2, y, 'r')),
                                    _ => {}
                                }
                            }
                        }
                        'l' => match glyph(x) {
                            '─' | '┼' | '┴' => todo.push((x + 1, y, 'l')),
                            '╮' if x % 2 == 1 => todo.push((x + 1, y + 1, 'u')),
                            '┤' | '╮' => todo.push((x, y + 1, 'u')),
                            '╯' => {} // Following a join backwards ends at its source.
                            _ => {
                                panic!("broken rightward route in case {case}: {edges:?}, {rows:?}")
                            }
                        },
                        'r' => match glyph(x) {
                            '─' | '┼' | '┴' => todo.push((x - 1, y, 'r')),
                            '╭' if x % 2 == 1 => todo.push((x - 1, y + 1, 'u')),
                            '├' | '╭' => todo.push((x, y + 1, 'u')),
                            '╰' => {} // Following a join backwards ends at its source.
                            _ => {
                                panic!("broken leftward route in case {case}: {edges:?}, {rows:?}")
                            }
                        },
                        _ => unreachable!(),
                    }
                }
                assert_eq!(actual, expected, "case {case}: {edges:?}, {rows:?}");
            }
        }
    }

    #[test]
    fn lazily_drawn_graph_blocks_continue_the_lane_assignment() {
        // Merges spanning several blocks of lazily drawn rows.
        let count = 3 * BLOCK + 10;
        let hash = |i: usize| format!("c{i}");
        let commits: Vec<_> = (0..count)
            .map(|i| {
                let parents: Vec<_> = [i + 1, i + 7]
                    .into_iter()
                    .take(if i % 5 == 0 { 2 } else { 1 })
                    .filter(|&parent| parent < count)
                    .map(hash)
                    .collect();
                commit(
                    &hash(i),
                    &parents.iter().map(String::as_str).collect::<Vec<_>>(),
                )
            })
            .collect();
        let mut folds = LogFolds::default();
        folds.refresh(&commits).unwrap();
        let plan = &folds.folds.view.layout.graphs.plan();
        for unicode in [false, true] {
            let lanes = plan.lanes(unicode);
            assert_eq!(lanes.checkpoints.len(), 4);
            for (block, checkpoint) in lanes.checkpoints.iter().enumerate().skip(1) {
                let mut state = lanes.checkpoints[block - 1].clone();
                for index in (block - 1) * BLOCK..block * BLOCK {
                    plan.step(&mut state, index, unicode);
                }
                assert!(
                    state == *checkpoint,
                    "checkpoint {block} (unicode: {unicode})"
                );
            }
            folds.folds.ascii_graph = !unicode;
            for (i, commit) in commits.iter().enumerate() {
                let rows = folds.display_graph(i, commit).len();
                assert_eq!(rows, folds.display_height(i, commit));
            }
        }
    }

    #[test]
    fn unicode_graph_restores_its_paths_after_folding_and_filtering() {
        let commits = vec![
            commit("merge", &["main", "side"]),
            commit("side", &["base"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        let mut folds = LogFolds::default();
        folds.refresh(&commits).unwrap();
        let original: Vec<_> = commits
            .iter()
            .enumerate()
            .map(|(i, commit)| plain(&folds.display_graph(i, commit)))
            .collect();
        assert_eq!(
            original,
            [vec!["●─╮ "], vec!["│ ● "], vec!["● │ "], vec!["├─╯ ", "● "]]
        );
        folds.toggle(0, &commits).unwrap();
        assert!(!folds.visible(1));
        assert_eq!(plain(&folds.display_graph(2, &commits[2])), ["● "]);
        folds.toggle(0, &commits).unwrap();
        folds.toggle_merges(&commits).unwrap();
        // With the merge node filtered out, the branch still needs its routing row.
        assert_eq!(
            plain(&folds.display_graph(1, &commits[1])),
            ["├─╮ ", "│ ● "]
        );
        folds.toggle_merges(&commits).unwrap();
        for (i, commit) in commits.iter().enumerate() {
            assert_eq!(plain(&folds.display_graph(i, commit)), original[i]);
        }
        folds.ascii_graph = true;
        for (i, commit) in commits.iter().enumerate() {
            assert_eq!(folds.display_graph(i, commit), commit.graph);
        }
    }

    #[test]
    fn unicode_lanes_keep_their_columns_when_a_lane_ends() {
        let commits = vec![
            commit("x", &["base"]),
            commit("y", &["b"]),
            commit("z", &["c"]),
            commit("b", &["base"]),
            commit("c", &["base"]),
            commit("base", &[]),
        ];
        let mut folds = LogFolds::default();
        folds.refresh(&commits).unwrap();
        let graph = |folds: &LogFolds| -> Vec<_> {
            (0..commits.len())
                .map(|i| plain(&folds.display_graph(i, &commits[i])))
                .collect()
        };
        assert_eq!(
            graph(&folds)[3..],
            [
                vec!["│ ● │ "],
                vec!["├─╯ │ ", "│   ● "],
                vec!["├───╯ ", "● "]
            ]
        );
        // ASCII lanes close up like Git's.
        folds.ascii_graph = true;
        folds.refresh(&commits).unwrap();
        folds.toggle_merges(&commits).unwrap();
        assert_eq!(graph(&folds)[4], ["|/ / ", "| * "]);
    }

    #[test]
    fn unicode_merge_of_a_branch_from_its_first_parent_keeps_its_lane() {
        let mut commits = vec![
            commit("feature", &["base"]),
            commit("merge", &["base", "side2"]),
            commit("side2", &["side1"]),
            commit("side1", &["base"]),
            commit("base", &["root"]),
            commit("root", &[]),
        ];
        assert_eq!(
            drawn(&commits),
            [
                "● feature",
                "│ ●─╮ merge",
                "│ │ ● side2",
                "│ │ ● side1",
                "├─┴─╯",
                "● base",
                "● root",
            ]
        );
        // A lane between them that continues is crossed, not joined.
        commits.insert(1, commit("other", &["root"]));
        assert_eq!(
            drawn(&commits),
            [
                "● feature",
                "│ ● other",
                "│ │ ●─╮ merge",
                "│ │ │ ● side2",
                "│ │ │ ● side1",
                "├─┼─┴─╯",
                "● │ base",
                "├─╯",
                "● root",
            ]
        );
    }

    #[test]
    fn unicode_merge_of_another_branch_joins_its_first_parents_lane() {
        // The merged branch starts below the merge's first parent.
        let mut commits = vec![
            commit("feature", &["fork"]),
            commit("merge", &["fork", "side2"]),
            commit("side2", &["side1"]),
            commit("side1", &["root"]),
            commit("fork", &["root"]),
            commit("root", &[]),
        ];
        assert_eq!(
            drawn(&commits),
            [
                "● feature",
                "│ ● merge",
                "│╱│",
                "│ ● side2",
                "│ ● side1",
                "● │ fork",
                "├─╯",
                "● root",
            ]
        );
        // As with `-n 4`, the commit where the lanes would meet is not loaded.
        commits.truncate(4);
        commits[3].parents = vec!["fork".into()];
        commits[3].graph = vec!["| * ".into()];
        assert_eq!(
            drawn(&commits),
            ["● feature", "│ ● merge", "│╱│", "│ ● side2", "│ ● side1"]
        );
    }

    #[test]
    fn unicode_lanes_leave_gaps_for_shorter_ones() {
        let commits = vec![
            commit("top", &["merge", "long"]),
            commit("long", &["base"]),
            commit("merge", &["main", "short"]),
            commit("short", &["main"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        assert_eq!(
            drawn(&commits),
            [
                "●───╮ top",
                "│   ● long",
                "●─╮ │ merge",
                "│ ● │ short",
                "├─╯ │",
                "●   │ main",
                "├───╯",
                "● base",
            ]
        );
    }

    #[test]
    fn unicode_lanes_leave_no_gap_for_branches_that_end_with_them() {
        let mut commits = vec![
            commit("top", &["base", "long"]),
            commit("long", &["merge"]),
            commit("merge", &["base", "side"]),
            commit("side", &["base"]),
            commit("base", &[]),
        ];
        assert_eq!(
            drawn(&commits),
            [
                "●─╮ top",
                "│ ● long",
                "│ ●─╮ merge",
                "│ │ ● side",
                "├─┴─╯",
                "● base",
            ]
        );
        // The merged branch can itself end with such a merge.
        commits[3].parents.push("nested".into());
        commits.insert(4, commit("nested", &["base"]));
        assert_eq!(
            drawn(&commits),
            [
                "●─╮ top",
                "│ ● long",
                "│ ●─╮ merge",
                "│ │ ●─╮ side",
                "│ │ │ ● nested",
                "├─┴─┴─╯",
                "● base",
            ]
        );
        // A branch that ends before the lane does still needs its gap.
        let commits = [
            commit("top", &["base", "long"]),
            commit("long", &["merge"]),
            commit("merge", &["last", "side"]),
            commit("side", &["base"]),
            commit("last", &["base"]),
            commit("base", &[]),
        ];
        assert_eq!(
            drawn(&commits),
            [
                "●───╮ top",
                "│   ● long",
                "│ ╭─● merge",
                "│ ● │ side",
                "├─╯ │",
                "│   ● last",
                "├───╯",
                "● base",
            ]
        );
    }

    #[test]
    fn unicode_branches_from_one_commit_share_a_gap() {
        let commits = [
            commit("top", &["merge4", "long"]),
            commit("long", &["base"]),
            commit("merge4", &["merge3", "side4"]),
            commit("side4", &["base"]),
            commit("merge3", &["merge2", "side3b"]),
            commit("side3b", &["side3a"]),
            commit("side3a", &["base"]),
            commit("merge2", &["merge1", "side2"]),
            commit("side2", &["base"]),
            commit("merge1", &["base", "side1"]),
            commit("side1", &["base"]),
            commit("base", &[]),
        ];
        assert_eq!(
            drawn(&commits),
            [
                "●───╮ top",
                "│   ● long",
                "●─╮ │ merge4",
                "│ ● │ side4",
                "│ ╰─┤",
                "●─╮ │ merge3",
                "│ ● │ side3b",
                "│ ● │ side3a",
                "│ ╰─┤",
                "●─╮ │ merge2",
                "│ ● │ side2",
                "│ ╰─┤",
                "●─╮ │ merge1",
                "│ ● │ side1",
                "├─┴─╯",
                "● base",
            ]
        );
    }

    #[test]
    fn unicode_lanes_leave_no_gap_for_branches_in_their_merges_column() {
        let commits = [
            commit("tip", &["fork"]),
            commit("merge3", &["merge2", "side3"]),
            commit("side3", &["base"]),
            commit("merge2", &["merge1", "side2"]),
            commit("side2", &["base"]),
            commit("merge1", &["fork", "side1"]),
            commit("side1", &["base"]),
            commit("fork", &["base"]),
            commit("base", &[]),
        ];
        // Only side2 needs the gap beside side3.
        assert_eq!(
            drawn(&commits),
            [
                "● tip",
                "│ ●───╮ merge3",
                "│ │   ● side3",
                "│ ●─╮ │ merge2",
                "│ │ ● │ side2",
                "│ │ ├─╯",
                "│ ● │ merge1",
                "│╱│ │",
                "│ ● │ side1",
                "│ ├─╯",
                "● │ fork",
                "├─╯",
                "● base",
            ]
        );
    }

    #[test]
    fn graph_draws_boundary_commits_listed_before_their_children() {
        // As `--boundary merge..tip` lists when `boundary` is also reached
        // through a commit that the range omits.
        let commits = [
            commit("tip", &["merge", "root", "boundary"]),
            commit("boundary", &[]),
            commit("merge", &["root", "omitted"]),
            commit("root", &[]),
        ];
        let ancestry = Ancestry::from([("omitted".into(), vec!["boundary".into()])]);
        for ascii in [false, true] {
            let mut folds = folds_with(Some(ancestry.clone()));
            folds.ascii_graph = ascii;
            folds.refresh(&commits).unwrap();
            folds.settle(&commits);
            for (index, commit) in commits.iter().enumerate() {
                let rows = folds.display_graph(index, commit).len();
                assert_eq!(rows, folds.display_height(index, commit));
            }
        }
    }

    #[test]
    fn reversed_octopus_merges_join_the_branches_above_them() {
        assert_eq!(flip("●─┬─┼─╮"), "●─┴─┼─╯");
        assert_eq!(flip("├─┴─╯"), "├─┬─╮");
    }

    #[test]
    fn unicode_octopus_merges_open_their_branches_beside_the_node() {
        let commits = [
            commit("tip", &["octopus", "other"]),
            commit("octopus", &["main", "side1", "side2", "side3"]),
            commit("side3", &["base"]),
            commit("side2", &["base"]),
            commit("side1", &["base"]),
            commit("other", &["base"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        assert_eq!(
            drawn(&commits),
            [
                "●─────╮ tip",
                "●─┬─┬─┼─╮ octopus",
                "│ │ │ │ ● side3",
                "│ │ ● │ │ side2",
                "│ │ ├─┼─╯",
                "│ ● │ │ side1",
                "│ ├─╯ │",
                "│ │   ● other",
                "│ ├───╯",
                "● │ main",
                "├─╯",
                "● base",
            ]
        );
        // Joining a line that is already there takes a row below.
        let commits = [
            commit("wip", &["topic"]),
            commit("octopus", &["main", "side", "topic"]),
            commit("topic", &["base"]),
            commit("side", &["base"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        assert_eq!(
            drawn(&commits),
            [
                "● wip",
                "│ ●─╮ octopus",
                "│╱│ │",
                "● │ │ topic",
                "│ │ ● side",
                "├─┼─╯",
                "│ ● main",
                "├─╯",
                "● base",
            ]
        );
    }

    #[test]
    fn unicode_graph_draws_no_line_to_a_commit_already_listed() {
        let commits = [
            commit("tip", &["merge", "boundary"]),
            commit("boundary", &[]),
            commit("merge", &["main", "omitted"]),
            commit("main", &[]),
        ];
        let ancestry = Ancestry::from([("omitted".into(), vec!["boundary".into()])]);
        let mut folds = folds_with(Some(ancestry));
        folds.ascii_graph = false;
        folds.refresh(&commits).unwrap();
        folds.settle(&commits);
        let drawn: Vec<_> = (0..commits.len())
            .flat_map(|index| plain(&folds.display_graph(index, &commits[index])))
            .map(|row| row.trim_end().to_owned())
            .collect();
        assert_eq!(drawn, ["●─╮", "│ ●", "●", "●"]);
    }

    #[test]
    fn unicode_graph_connects_history_omitted_by_git_filters() {
        let commits = vec![
            commit("merge", &["main", "omitted"]),
            commit("side", &["base"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        let mut folds = folds_with(Some(Ancestry::from([(
            "omitted".into(),
            vec!["side".into()],
        )])));
        folds.ascii_graph = false;
        folds.refresh(&commits).unwrap();
        // No fold is offered before the read it needs.
        assert_eq!(folds.marker(0), None);
        folds.settle(&commits);
        assert_eq!(plain(&folds.display_graph(0, &commits[0])), ["●─╮ "]);
        assert_eq!(plain(&folds.display_graph(1, &commits[1])), ["│ ● "]);
        assert_eq!(folds.marker(0), Some("▼"));
        folds.toggle(0, &commits).unwrap();
        assert!(!folds.visible(1));
        folds.toggle(0, &commits).unwrap();
        assert_eq!(plain(&folds.display_graph(0, &commits[0])), ["●─╮ "]);
        assert_eq!(plain(&folds.display_graph(1, &commits[1])), ["│ ● "]);
    }

    #[test]
    fn unicode_graph_continues_lanes_past_a_count_limit() {
        // As with `-n 3`, which loads neither the merge's first parent nor
        // anything below it, but leaves its lane open beside the last row.
        let mut commits = vec![
            commit("merge", &["main", "s3"]),
            commit("s3", &["s2"]),
            commit("s2", &["s1"]),
        ];
        commits[2].graph = vec!["| * ".into()];
        let mut folds = folds_with(Some(Ancestry::from([
            ("main".into(), vec!["base".into()]),
            ("base".into(), vec![]),
        ])));
        folds.refresh(&commits).unwrap();
        folds.settle(&commits);
        let graphs: Vec<_> = (0..commits.len())
            .map(|i| plain(&folds.display_graph(i, &commits[i])))
            .collect();
        assert_eq!(graphs, [vec!["●─╮ "], vec!["│ ● "], vec!["│ ● "]]);
    }

    #[test]
    fn unicode_graph_follows_only_first_parents_of_omitted_merges() {
        let commits = vec![
            commit("top", &["omitted"]),
            commit("mid", &["side"]),
            commit("side", &[]),
        ];
        // The omitted merge's first parent leads to no row.
        let mut folds = folds_with(Some(Ancestry::from([(
            "omitted".into(),
            vec!["unloaded".into(), "side".into()],
        )])));
        folds.refresh(&commits).unwrap();
        folds.settle(&commits);
        assert_eq!(plain(&folds.display_graph(1, &commits[1])), ["● "]);
    }

    #[test]
    fn unicode_graph_reads_omitted_history_once() {
        let commits = vec![
            commit("merge", &["main", "omitted"]),
            commit("side", &["base"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        for available in [true, false] {
            let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counter = reads.clone();
            let mut folds = LogFolds::from(Folds {
                load_ancestry: Box::new(move |_, _| {
                    counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Box::new(move |_| {
                        available
                            .then(|| Ancestry::from([("omitted".into(), vec!["side".into()])]))
                            .ok_or_else(|| "no Git".to_owned())
                    })
                }),
                ..Folds::default()
            });
            settled(&mut folds, &commits, |f| f.refresh(&commits)).unwrap();
            settled(&mut folds, &commits, |f| f.refresh(&commits)).unwrap();
            if available {
                // Folding needs the same history the graph already read.
                settled(&mut folds, &commits, |f| f.toggle(0, &commits)).unwrap();
                assert!(!folds.visible(1));
            }
            assert_eq!(
                reads.load(std::sync::atomic::Ordering::Relaxed),
                1,
                "available: {available}"
            );
        }
    }

    #[test]
    fn unicode_graph_keeps_git_connectivity_when_filtering_without_omitted_history() {
        let commits = vec![
            commit("merge", &["main", "omitted"]),
            commit("side", &["base"]),
            commit("main", &["base"]),
            commit("base", &[]),
        ];
        let mut folds = folds_with(None);
        folds.ascii_graph = false;
        folds.hidden_types.insert("test".into());
        assert!(settled(&mut folds, &commits, |f| f.refresh(&commits)).is_err());
        for (i, commit) in commits.iter().enumerate() {
            assert_eq!(folds.display_graph(i, commit), folds.graph(i, commit));
        }
    }

    /// A deterministic history of `size` commits, each with parents older
    /// than itself, including octopus merges and several roots.
    fn history(seed: &mut u32, size: usize) -> Vec<Vec<usize>> {
        let mut random = |n: usize| {
            *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (*seed >> 8) as usize % n
        };
        (0..size)
            .map(|i| {
                let older = size - i - 1;
                if older == 0 || random(12) == 0 {
                    return Vec::new();
                }
                let mut parents = vec![i + 1 + random(older.min(3))];
                for _ in 0..[0, 0, 1, 1, 2][random(5)] {
                    let parent = i + 1 + random(older);
                    if !parents.contains(&parent) {
                        parents.push(parent);
                    }
                }
                parents
            })
            .collect()
    }

    /// The commits reached by following unfolded parent links from every
    /// loaded commit that no other loaded commit reaches.
    fn model_reached(parents: &[Vec<usize>], loaded: &[bool], folded: &[bool]) -> Vec<bool> {
        let reach = |from: &[usize], folded: &[bool]| {
            let mut seen = vec![false; parents.len()];
            let mut todo = from.to_vec();
            while let Some(node) = todo.pop() {
                if !std::mem::replace(&mut seen[node], true) {
                    let links = &parents[node];
                    let count = if loaded[node] && folded[node] {
                        1
                    } else {
                        links.len()
                    };
                    todo.extend(&links[..count]);
                }
            }
            seen
        };
        let rows: Vec<_> = (0..parents.len()).filter(|&i| loaded[i]).collect();
        let below = reach(
            &rows
                .iter()
                .flat_map(|&r| &parents[r])
                .copied()
                .collect::<Vec<_>>(),
            &vec![false; parents.len()],
        );
        let tips: Vec<_> = rows.iter().copied().filter(|&r| !below[r]).collect();
        reach(&tips, folded)
    }

    fn model_visible(parents: &[Vec<usize>], loaded: &[bool], folded: &[bool]) -> Vec<bool> {
        let reached = model_reached(parents, loaded, folded);
        (0..parents.len())
            .map(|i| loaded[i] && reached[i])
            .collect()
    }

    #[test]
    fn folds_match_a_brute_force_model() {
        let mut seed = 7;
        for case in 0..400 {
            let size = 8 + case % 25;
            let parents = history(&mut seed, size);
            let mut random = |n: u32| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (seed >> 8) % n
            };
            // Some cases load everything; others omit commits, like --grep.
            let loaded: Vec<_> = (0..size).map(|_| case % 3 == 0 || random(4) != 0).collect();
            let rows: Vec<_> = (0..size).filter(|&i| loaded[i]).collect();
            let name = |i: usize| format!("c{i}");
            let commits: Vec<_> = rows
                .iter()
                .map(|&i| {
                    let links: Vec<_> = parents[i].iter().map(|&p| name(p)).collect();
                    commit(
                        &name(i),
                        &links.iter().map(String::as_str).collect::<Vec<_>>(),
                    )
                })
                .collect();
            let ancestry: Ancestry = (0..size)
                .filter(|&i| !loaded[i])
                .map(|i| (name(i), parents[i].iter().map(|&p| name(p)).collect()))
                .collect();
            let merge_rows: Vec<_> = (0..rows.len())
                .filter(|&r| commits[r].parents.len() > 1)
                .collect();
            let collapsed: HashSet<_> = merge_rows
                .iter()
                .filter(|_| random(2) == 0)
                .map(|&r| commits[r].hash.clone())
                .collect();
            let model = |collapsed: &HashSet<String>| {
                let folded: Vec<_> = (0..size).map(|i| collapsed.contains(&name(i))).collect();
                let visible = model_visible(&parents, &loaded, &folded);
                rows.iter().map(|&i| visible[i]).collect::<Vec<_>>()
            };
            let context =
                format!("case {case}: {parents:?} loaded {loaded:?} folded {collapsed:?}");

            let exact = |collapsed: &HashSet<String>| {
                let mut folds = folds_with(Some(ancestry.clone()));
                read_omitted(&mut folds, &commits);
                folds.collapsed = collapsed.clone();
                folds.relayout((&commits[..]).into());
                folds
            };
            let mut folds = exact(&collapsed);
            let visible = model(&collapsed);
            assert_eq!(folds.view.layout.visible, visible, "{context}");
            // Shown folds that hide nothing are drawn as unfolded merges.
            let hiding: HashSet<_> = collapsed
                .iter()
                .filter(|hash| {
                    let row = folds.view.graph.index[*hash];
                    !visible[row] || folds.fold(row) != Fold::None
                })
                .cloned()
                .collect();
            let drawn = exact(&hiding);
            for (row, commit) in commits.iter().enumerate().filter(|&(r, _)| visible[r]) {
                assert_eq!(
                    folds.graph(row, commit),
                    drawn.graph(row, commit),
                    "row {row}, {context}"
                );
            }
            for &row in &merge_rows {
                let hash = &commits[row].hash;
                let mut toggled = collapsed.clone();
                if !toggled.remove(hash) {
                    toggled.insert(hash.clone());
                }
                let after = model(&toggled);
                let expected = if !visible[row] || after == visible {
                    Fold::None
                } else if collapsed.contains(hash) {
                    match folds.fold(row) {
                        Fold::Folded(n) if n > 0 => Fold::Folded(n),
                        _ => Fold::Folded(1),
                    }
                } else {
                    Fold::Foldable
                };
                assert_eq!(folds.fold(row), expected, "row {row}, {context}");

                // z does what the marker promised, or explains why not.
                let mut toggling = exact(&collapsed);
                let result = toggling.toggle(row, &commits);
                if visible[row] && expected != Fold::None {
                    assert!(result.is_ok(), "row {row}, {context}");
                    assert_eq!(toggling.view.layout.visible, after, "row {row}, {context}");
                    let flipped = toggling.fold(row);
                    assert!(
                        matches!(
                            (expected, flipped),
                            (Fold::Folded(_), Fold::Foldable) | (Fold::Foldable, Fold::Folded(_))
                        ),
                        "row {row}, {flipped:?}, {context}"
                    );
                } else if visible[row] {
                    assert!(result.is_err(), "row {row}, {context}");
                    assert_eq!(
                        toggling.view.layout.visible, visible,
                        "row {row}, {context}"
                    );
                }
            }

            // Each hidden row belongs to the nearest shown fold whose side
            // history reaches it through rows and commits that are hidden.
            let folded: Vec<_> = (0..size).map(|i| collapsed.contains(&name(i))).collect();
            let shown_nodes = model_reached(&parents, &loaded, &folded);
            for &row in &merge_rows {
                if !visible[row] || !folded[rows[row]] {
                    continue;
                }
                // Count the complete hidden ancestry of each shown fold,
                // independently of which fold owns it for navigation.
                let mut hidden = vec![false; size];
                for node in rows[row]..size {
                    if shown_nodes[node] {
                        continue;
                    }
                    hidden[node] = parents[rows[row]][1..].contains(&node)
                        || (0..node).any(|child| hidden[child] && parents[child].contains(&node));
                }
                let count = rows.iter().filter(|&&node| hidden[node]).count();
                let expected = if count == 0 {
                    Fold::None
                } else {
                    Fold::Folded(count)
                };
                assert_eq!(folds.fold(row), expected, "row {row}, {context}");
            }
            let mut total = 0;
            for hidden in (0..rows.len()).filter(|&r| !visible[r]) {
                let owner = (0..rows.len())
                    .filter(|&m| visible[m] && collapsed.contains(&commits[m].hash))
                    .filter(|&m| {
                        let mut todo: Vec<_> = parents[rows[m]][1..].to_vec();
                        let mut visited = vec![false; size];
                        while let Some(n) = todo.pop() {
                            if shown_nodes[n] || std::mem::replace(&mut visited[n], true) {
                                continue;
                            }
                            if n == rows[hidden] {
                                return true;
                            }
                            todo.extend(&parents[n]);
                        }
                        false
                    })
                    .max();
                assert_eq!(
                    folds.containing_fold(hidden),
                    owner,
                    "row {hidden}, {context}"
                );
                total += 1;
            }
            let counted: usize = (0..rows.len())
                .map(|r| match folds.fold(r) {
                    Fold::Folded(n) => n,
                    _ => 0,
                })
                .sum();
            assert!(counted >= total, "{context}");

            // Every hidden row can be revealed without hiding another.
            for hidden in (0..rows.len()).filter(|&r| !visible[r]) {
                let mut revealing = exact(&collapsed);
                revealing.reveal(hidden, &commits);
                assert!(revealing.visible(hidden), "row {hidden}, {context}");
                assert!((0..rows.len()).all(|r| !visible[r] || revealing.visible(r)));
            }

            // Z folds until nothing is foldable, and if that is already so,
            // expands everything.
            let selected = random(rows.len() as u32) as usize;
            let folded = |folds: &LogFolds| {
                let any = folds
                    .view
                    .layout
                    .folds
                    .iter()
                    .any(|f| matches!(f, Fold::Folded(_)));
                any && !folds.view.layout.folds.contains(&Fold::Foldable)
            };
            let unfolded = |folds: &LogFolds| {
                folds.collapsed.is_empty() && !folds.view.layout.visible.contains(&false)
            };
            match folds.toggle_all(selected, &commits) {
                Ok(moved) => {
                    assert!(folds.visible(moved), "{context}");
                    assert!(folded(&folds) || unfolded(&folds), "{context}");
                    if folded(&folds) {
                        folds.toggle_all(moved, &commits).unwrap();
                        assert!(unfolded(&folds), "{context}");
                    }
                }
                Err(_) => assert!(
                    !folds.view.layout.folds.contains(&Fold::Foldable),
                    "{context}"
                ),
            }

            // Before the ancestry is read, a marker may be missing, but
            // never wrong, and the Log is shown unfolded.
            let mut unread = folds_with(None);
            unread.refresh(&commits).unwrap();
            let unfolded = model(&HashSet::new());
            for &row in &merge_rows {
                if unread.fold(row) != Fold::None {
                    let folded = HashSet::from([commits[row].hash.clone()]);
                    assert_ne!(model(&folded), unfolded, "row {row}, {context}");
                }
            }
            unread.collapsed = collapsed.clone();
            unread.relayout((&commits[..]).into());
            if unread.view.graph.unknown_below.is_some() {
                assert!(unread.view.layout.visible.iter().all(|&v| v), "{context}");
            }
        }
    }
}
