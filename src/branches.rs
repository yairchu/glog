//! Local branches, the remote default tip, and the commits where their histories meet.
use std::collections::{BTreeSet, HashMap, HashSet};

use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

use crate::{
    app::App,
    git::{self, Annotation, Collaborators, Commit, CommitKind},
    print::ColorWhen,
};

pub(crate) mod pull_requests;
mod push_target;
pub(crate) mod remote_diff;
pub(crate) mod similarity;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BranchKind {
    Local,
    Remote,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Branch {
    pub name: String,
    pub current: bool,
    merged_into: Option<String>,
    kind: BranchKind,
    counterpart: Option<remote_diff::Counterpart>,
    /// Where `git push` sends a local branch, for matching its PRs.
    push: Option<push_target::Target>,
}

impl Branch {
    pub fn refname(&self) -> String {
        format!(
            "refs/{}/{}",
            match self.kind {
                BranchKind::Local => "heads",
                BranchKind::Remote => "remotes",
            },
            self.name
        )
    }

    pub fn remote_name(&self) -> Option<&str> {
        self.counterpart.as_ref().map(|remote| remote.name.as_str())
    }

    pub fn remote_diff_name(&self) -> Result<&str, String> {
        let remote = self
            .counterpart
            .as_ref()
            .ok_or_else(|| format!("No stored remote counterpart for {}", self.name))?;
        match remote.unavailable {
            Some(reason) => Err(reason.message(&self.name, &remote.name)),
            None => Ok(&remote.name),
        }
    }

    /// Local and remote branches can share a name.
    pub fn same_ref(&self, other: &Branch) -> bool {
        self.kind == other.kind && self.name == other.name
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchNode {
    // Multiple branches may name the same tip; the graph has one node per commit.
    pub branches: Vec<Branch>,
    // A genuine intersection of open histories can coincide with a merged tip.
    shared_ancestor: bool,
    updated_at: Option<String>,
    update_width: usize,
    pull_requests: Vec<(String, pull_requests::Badge)>,
    similarity_source: Option<std::sync::Arc<similarity::Source>>,
    similarity: Option<similarity::Summary>,
}

pub enum Launch {
    Print(String),
    Interactive(Box<App>),
}

/// The complete picker, without viewport clipping or transient cursor/search styles.
pub fn summary(app: &App) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (index, commit) in app.commits.iter().enumerate() {
        let graph = app.log_folds.display_graph(index, commit);
        for (part, row) in graph.iter().enumerate() {
            let mut line = crate::ansi::parse_line(row);
            if part + 1 == graph.len() {
                if let Some(node) = commit.branch() {
                    line = node.style_graph(line, commit.graph_node, false);
                    line.spans.extend(spans(commit, node, &app.log_format).0);
                }
            }
            lines.push(line);
        }
    }
    lines
}

/// Unless `open_when_empty`, a list Git prints just as well, with no other
/// branch to pick, is printed rather than opened.
pub fn load(args: &[String], open_when_empty: bool, color: ColorWhen) -> Result<Launch, String> {
    let (watch, date) = parse_args(args)?;
    let source = crate::app::WatchSource::Branches(args.to_vec());
    let snapshot = watch.then(|| source.snapshot(None));
    let tips = local_tips(None)?;
    let count: usize = tips.values().map(Vec::len).sum();
    let current = tips.values().flatten().any(|branch| branch.current);
    if !watch && !open_when_empty && (count == 0 || (count == 1 && current)) {
        // Match Git's own empty/unborn and single-current-branch output.
        return git_list(color).map(Launch::Print);
    }
    let mut app = picker(rows(tips, date)?, watch, source, snapshot);
    app.branch_color = color;
    Ok(Launch::Interactive(Box::new(app)))
}

/// Git's own list, which shows a detached HEAD even without any branches.
/// Automatic color uses the caller's terminal, since Git writes to a pipe.
pub fn git_list(color: ColorWhen) -> Result<String, String> {
    let color = match color {
        ColorWhen::Unspecified => None,
        _ if color.colors_terminal(crate::Command::Branch) => Some("--color=always"),
        _ => Some("--color=never"),
    };
    let output = git::read_command()
        .args(["--no-pager", "branch", "--list", "--no-column"])
        .args(color)
        .output()
        .map_err(|error| format!("could not list branches: {error}"))?;
    if !output.status.success() {
        return Err(git::stderr_message(
            "could not list branches",
            &output.stderr,
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into())
}

/// Internal view switching stays interactive even for a single branch.
pub fn load_picker() -> Result<App, String> {
    let source = crate::app::WatchSource::Branches(Vec::new());
    let snapshot = source.snapshot(None);
    Ok(picker(
        rows(local_tips(None)?, None)?,
        true,
        source,
        Some(snapshot),
    ))
}

fn picker(
    rows: Vec<Commit>,
    watch: bool,
    source: crate::app::WatchSource,
    snapshot: Option<crate::app::WatchSnapshot>,
) -> App {
    let selected = rows
        .iter()
        .position(|row| {
            row.branch()
                .is_some_and(|node| node.branches.iter().any(|b| b.current))
        })
        .unwrap_or(0);
    let mut app = App::new(rows);
    app.history = crate::app::History::Branches;
    app.watch = watch;
    app.set_watch_source(source, snapshot);
    app.selected = selected;
    app.center_selection = true;
    app
}

/// Watch sessions keep the picker open even for empty and trivial lists.
pub fn load_watched(args: &[String]) -> Result<Vec<Commit>, String> {
    let (_, date) = parse_args(args)?;
    rows(local_tips(None)?, date)
}

/// The picker's rows without their dates and decorations, enough to find
/// which bases a branch's Log excludes.
pub fn load_graph(args: &[String]) -> Result<Vec<Commit>, String> {
    parse_args(args)?;
    graph_rows(local_tips(None)?, None, &git::Cancel::default())
}

/// Locate a blamed commit in the compact graph without adding a node. Hidden
/// commits map to the oldest shown descendant: a fork, or a branch tip when
/// no shown branches split after the commit.
pub(crate) fn containing_node(
    rows: &[Commit],
    hash: &str,
    repository: Option<&git::Repository>,
) -> Option<usize> {
    let shown: HashMap<_, _> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| (row.hash.as_str(), index))
        .collect();
    if let Some(&index) = shown.get(hash) {
        return Some(index);
    }
    if rows.is_empty() {
        return None;
    }
    // Pin the displayed graph's revisions, including a saved/frozen view.
    // Excluding the blamed commit bounds the walk; --ancestry-path discards
    // commits on other histories that do not descend from it.
    let input = rows
        .iter()
        .map(|row| format!("{}\n", row.hash))
        .chain(std::iter::once(format!("^{hash}\n")))
        .collect::<String>();
    let descendants = git::pipe_through(
        git::read_command_at(repository)
            .args(["rev-list", "--topo-order", "--ancestry-path", "--stdin"])
            .env("GIT_NO_LAZY_FETCH", "1"),
        input.as_bytes(),
    )?;
    descendants
        .lines()
        .rev()
        .find_map(|hash| shown.get(hash).copied())
}

/// Whether to watch, and the date style.
fn parse_args(args: &[String]) -> Result<(bool, Option<String>), String> {
    let mut watch = false;
    let mut date = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--watch" {
            watch = true;
        } else if arg == "--date" {
            date = Some(args.next().ok_or("--date requires a value")?.clone());
        } else if let Some(value) = arg.strip_prefix("--date=") {
            date = Some(value.to_owned());
        } else {
            return Err(
                "use glog branch [--watch] [--date=STYLE] [--color=WHEN] (lists local branches)"
                    .into(),
            );
        }
    }
    Ok((watch, date))
}

fn local_tips(
    repository: Option<&git::Repository>,
) -> Result<HashMap<String, Vec<Branch>>, String> {
    // Push targets only annotate branches; listing them must not depend on it.
    let mut push_targets = push_target::load(repository).unwrap_or_default();
    let output = git::read_command_at(repository)
        .args([
            "for-each-ref",
            "--sort=refname",
            // A branch can point to an annotated tag. Name the commit it tags,
            // as the traversal does.
            "--format=%(if)%(*objectname)%(then)%(*objectname)%(else)%(objectname)%(end)\
              %00%(refname)%00%(HEAD)",
            "refs/heads/",
        ])
        .args(tracking_namespaces(
            push_targets
                .values()
                .filter_map(|target| target.tracking.as_deref()),
        ))
        .output()
        .map_err(|error| format!("could not list branches: {error}"))?;
    if !output.status.success() {
        return Err(git::stderr_message(
            "could not list branches",
            &output.stderr,
        ));
    }
    let mut tips: HashMap<String, Vec<Branch>> = HashMap::new();
    let text = String::from_utf8_lossy(&output.stdout);
    let records: Vec<_> = text
        .lines()
        .map(|line| line.split('\0').collect::<Vec<_>>())
        .collect();
    let stored_refs: HashMap<_, _> = records
        .iter()
        .filter_map(|fields| {
            let [hash, reference, _] = fields.as_slice() else {
                return None;
            };
            Some((*reference, *hash))
        })
        .collect();
    for fields in &records {
        let [hash, reference, head] = fields.as_slice() else {
            return Err("invalid Git branch list output".into());
        };
        let Some(name) = reference.strip_prefix("refs/heads/") else {
            continue;
        };
        let counterpart = push_targets
            .get(name)
            .and_then(|target| target.tracking.as_deref())
            .and_then(|remote| Some((remote, *stored_refs.get(remote)?)))
            .map(|(remote, hash)| remote_diff::Counterpart {
                name: remote
                    .strip_prefix("refs/remotes/")
                    .unwrap_or(remote)
                    .to_owned(),
                hash: (*hash).to_owned(),
                unavailable: None,
            });
        let branch = Branch {
            name: name.into(),
            current: *head == "*",
            merged_into: None,
            kind: BranchKind::Local,
            counterpart,
            push: push_targets.remove(name),
        };
        tips.entry((*hash).into()).or_default().push(branch);
    }
    Ok(tips)
}

/// The folders holding the given refs, so the command line grows with the
/// fetch namespaces rather than with the number of branches.
fn tracking_namespaces<'a>(refs: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let folders: BTreeSet<_> = refs
        .filter_map(|reference| Some(reference.rsplit_once('/')?.0))
        .collect();
    // Patterns match whole path components, so a folder covers its subfolders.
    let mut namespaces: Vec<&str> = Vec::new();
    for folder in folders {
        let covered = namespaces.iter().any(|namespace| {
            folder
                .strip_prefix(namespace)
                .is_some_and(|rest| rest.starts_with('/'))
        });
        if !covered {
            namespaces.push(folder);
        }
    }
    namespaces
}

fn rows(tips: HashMap<String, Vec<Branch>>, date: Option<String>) -> Result<Vec<Commit>, String> {
    let mut rows = graph_rows(tips, None, &git::Cancel::default())?;
    let date = date
        .map(Ok)
        .unwrap_or_else(|| git::configured_log_date("format-local:%Y-%m-%d %H:%M"))?;
    load_metadata(&mut rows, &date)?;
    Ok(rows)
}

fn graph_rows(
    mut tips: HashMap<String, Vec<Branch>>,
    repository: Option<&git::Repository>,
    cancel: &git::Cancel,
) -> Result<Vec<Commit>, String> {
    let (primary, remote) = resolve_default(&tips, repository);
    if let Some((name, hash)) = remote {
        tips.entry(hash).or_default().push(Branch {
            name,
            current: false,
            merged_into: None,
            kind: BranchKind::Remote,
            counterpart: None,
            push: None,
        });
    }
    compact_tips(tips, primary.as_deref(), repository, cancel)
}

/// Compact selected revisions and their shared ancestors using the branch graph.
pub(crate) fn selected_graph(
    hashes: impl IntoIterator<Item = String>,
) -> Result<(Vec<Commit>, crate::compact_graph::Graph), String> {
    let tips: HashMap<_, _> = hashes.into_iter().map(|hash| (hash, Vec::new())).collect();
    let ancestry = read_ancestry(tips.keys().cloned().collect())?;
    let rows = compact(&ancestry, tips, None)?;
    Ok((rows, crate::compact_graph::Graph::parse(&ancestry)?))
}

fn compact_tips(
    tips: HashMap<String, Vec<Branch>>,
    primary: Option<&str>,
    repository: Option<&git::Repository>,
    cancel: &git::Cancel,
) -> Result<Vec<Commit>, String> {
    compact(
        &read_ancestry_at(
            tips.keys()
                .cloned()
                .chain(tips.values().flatten().filter_map(|branch| {
                    branch
                        .counterpart
                        .as_ref()
                        .map(|remote| remote.hash.clone())
                }))
                .collect(),
            repository,
            cancel,
        )?,
        tips,
        primary,
    )
}

fn read_ancestry(hashes: Vec<String>) -> Result<String, String> {
    read_ancestry_at(hashes, None, &git::Cancel::default())
}

fn read_ancestry_at(
    mut hashes: Vec<String>,
    repository: Option<&git::Repository>,
    cancel: &git::Cancel,
) -> Result<String, String> {
    if cancel.is_cancelled() {
        return Err("Branch comparison cancelled".into());
    }
    // Pin the refs before traversal so concurrent changes cannot mix snapshots.
    hashes.sort();
    hashes.dedup();
    let mut input = hashes.join("\n") + "\n";
    for base in history_cutoffs_at(&hashes, repository) {
        input += &format!("^{base}^@\n");
    }
    if hashes.is_empty() {
        Ok(String::new())
    } else {
        git::pipe_through_cancellable(
            git::read_command_at(repository)
                .args(["rev-list", "--topo-order", "--parents", "--stdin"])
                .env("GIT_NO_LAZY_FETCH", "1"),
            input.as_bytes(),
            cancel,
        )
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .ok_or_else(|| "could not read commit ancestry".into())
    }
}

fn origin_default_ref(repository: Option<&git::Repository>) -> Option<String> {
    git::read_command_at(repository)
        .args(["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|name| name.trim().to_owned())
        .filter(|name| name.starts_with("refs/remotes/origin/"))
}

/// Origin's default branch, such as `origin/main`, if it was fetched.
pub(crate) fn default_remote_branch() -> Option<String> {
    remote_default(origin_default_ref(None).as_deref(), None).map(|(name, _)| name)
}

/// Read only the stored tracking refs; never fetch to populate the graph.
fn remote_default(
    symbolic: Option<&str>,
    repository: Option<&git::Repository>,
) -> Option<(String, String)> {
    let mut candidates = vec![
        "refs/remotes/origin/main".to_owned(),
        "refs/remotes/origin/master".to_owned(),
    ];
    if let Some(reference) = symbolic {
        candidates.insert(0, reference.to_owned());
    }
    let output = git::read_command_at(repository)
        .args([
            "for-each-ref",
            "--format=%(refname)%00\
             %(if)%(*objectname)%(then)%(*objectname)%(else)%(objectname)%(end)",
        ])
        .args(&candidates)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let refs: HashMap<_, _> = text
        .lines()
        .filter_map(|line| line.split_once('\0'))
        .collect();
    candidates.iter().find_map(|reference| {
        let hash = refs.get(reference.as_str())?;
        Some((
            reference.strip_prefix("refs/remotes/")?.to_owned(),
            (*hash).to_owned(),
        ))
    })
}

/// The local default branch, and origin's with its hash.
fn resolve_default(
    tips: &HashMap<String, Vec<Branch>>,
    repository: Option<&git::Repository>,
) -> (Option<String>, Option<(String, String)>) {
    let remote_ref = origin_default_ref(repository);
    let remote = remote_default(remote_ref.as_deref(), repository);
    let primary_name = remote_ref
        .as_deref()
        .and_then(|reference| reference.strip_prefix("refs/remotes/"))
        .or_else(|| remote.as_ref().map(|(name, _)| name.as_str()));
    (default_branch(tips, primary_name), remote)
}

/// Prefer the local counterpart of origin's default branch, then conventional names.
fn default_branch(tips: &HashMap<String, Vec<Branch>>, remote: Option<&str>) -> Option<String> {
    let exists = |name: &str| {
        tips.values()
            .flatten()
            .any(|branch| branch.kind == BranchKind::Local && branch.name == name)
    };
    remote
        .and_then(|name| name.strip_prefix("origin/"))
        .filter(|name| exists(name))
        .map(str::to_owned)
        .or_else(|| {
            ["main", "master"]
                .into_iter()
                .find(|name| exists(name))
                .map(str::to_owned)
        })
}

impl BranchNode {
    /// The current branch first, as the keys acting on one branch prefer it.
    pub fn by_preference(&self) -> impl Iterator<Item = &Branch> {
        let current = self.branches.iter().filter(|branch| branch.current);
        current.chain(self.branches.iter().filter(|branch| !branch.current))
    }

    pub fn style_graph(
        &self,
        mut line: Line<'static>,
        original: char,
        selected: bool,
    ) -> Line<'static> {
        let (marker, style) = if self.branches.iter().any(|branch| branch.current) {
            (
                '◆',
                Style::default()
                    .fg(Color::LightGreen)
                    .add_modifier(Modifier::BOLD),
            )
        } else if self
            .branches
            .iter()
            .any(|branch| branch.kind == BranchKind::Local)
        {
            ('●', Style::default().fg(Color::Cyan))
        } else if !self.branches.is_empty() {
            ('○', Style::default().fg(Color::Cyan))
        } else {
            // Keep the marker visible on the dark gray cursor background.
            let color = if selected {
                Color::Gray
            } else {
                Color::DarkGray
            };
            ('●', Style::default().fg(color))
        };
        let nodes = [original, crate::log_folds::unicode_node(original)];
        let mut offset = 0;
        for span in &mut line.spans {
            if let Some(start) = span.content.find(nodes) {
                span.content = span.content.replacen(nodes, &marker.to_string(), 1).into();
                let start = offset + start;
                // Keep adjacent graph lanes in their original colors.
                return crate::ansi::style_ranges(
                    line,
                    [(start..start + marker.len_utf8(), style)],
                );
            }
            offset += span.content.len();
        }
        line
    }

    fn merged(&self) -> bool {
        !self.branches.is_empty()
            && self
                .branches
                .iter()
                .all(|branch| branch.merged_into.is_some())
    }
}

/// Merged tips remain graph landmarks, but only open tips and true shared
/// ancestors stop a Log. A merged branch itself opens its complete history.
pub fn log_args(node: &Commit, rows: &[Commit]) -> Vec<String> {
    let mut args = vec![node.hash.clone()];
    if !node.branch().is_some_and(BranchNode::merged) {
        args.extend(
            log_bases(node, rows)
                .into_iter()
                .map(|hash| format!("^{hash}")),
        );
    }
    args.push("--".into());
    args
}

/// Whether the commits of a branch start from a single known commit, as
/// comparing them requires.
pub(crate) fn single_base(node: &Commit, rows: &[Commit]) -> bool {
    log_bases(node, rows).len() == 1
}

fn log_bases(node: &Commit, rows: &[Commit]) -> BTreeSet<String> {
    let index: HashMap<_, _> = rows.iter().map(|row| (row.hash.as_str(), row)).collect();
    let mut todo = node.parents.clone();
    let mut seen = HashSet::new();
    let mut bases = BTreeSet::new();
    while let Some(hash) = todo.pop() {
        if !seen.insert(hash.clone()) {
            continue;
        }
        match index.get(hash.as_str()) {
            Some(parent)
                if parent
                    .branch()
                    .is_some_and(|branch| branch.merged() && !branch.shared_ancestor) =>
            {
                todo.extend(parent.parents.iter().cloned());
            }
            _ => {
                bases.insert(hash);
            }
        }
    }
    bases
}

/// Commits below which no tip's history forks, to stop the ancestry walk.
#[cfg(test)]
fn history_cutoffs(hashes: &[String]) -> Vec<String> {
    history_cutoffs_at(hashes, None)
}

fn history_cutoffs_at(hashes: &[String], repository: Option<&git::Repository>) -> Vec<String> {
    // Everything below a common ancestor of every tip is shared by all of
    // them, so no fork can appear there.
    if let Some(base) = merge_base(&["--octopus"], hashes, repository) {
        return vec![base];
    }
    // Unrelated histories have no such ancestor. Group the tips around an
    // anchor instead: below a common ancestor of every tip sharing history
    // with the anchor, the other tips share nothing. A tip can share history
    // with several anchors, so each group considers every tip.
    // Tips share history exactly when they share a root commit.
    let roots = git::read_concurrently(hashes, |hash| root_commits(hash, repository));
    let mut cutoffs = Vec::new();
    let mut ungrouped: Vec<_> = (0..hashes.len()).collect();
    while let Some(&anchor) = ungrouped.first() {
        let group: Vec<_> = (0..hashes.len())
            .filter(|&tip| tip == anchor || !roots[tip].is_disjoint(&roots[anchor]))
            .collect();
        ungrouped.retain(|tip| !group.contains(tip));
        let group: Vec<_> = group.into_iter().map(|tip| &hashes[tip]).collect();
        // Tips can share history with the anchor through unrelated roots.
        cutoffs.extend(merge_base(&["--octopus"], &group, repository));
    }
    cutoffs
}

/// The commits without parents in `hash`'s history.
fn root_commits(hash: &str, repository: Option<&git::Repository>) -> HashSet<String> {
    let Some(output) = git::read_command_at(repository)
        .args(["rev-list", "--max-parents=0", hash, "--"])
        .env("GIT_NO_LAZY_FETCH", "1")
        .output()
        .ok()
        .filter(|output| output.status.success())
    else {
        return HashSet::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The merge base Git reports for `args` and `hashes`, if any.
fn merge_base(
    args: &[&str],
    hashes: &[impl AsRef<std::ffi::OsStr>],
    repository: Option<&git::Repository>,
) -> Option<String> {
    let output = git::read_command_at(repository)
        .arg("merge-base")
        .args(args)
        .args(hashes)
        .env("GIT_NO_LAZY_FETCH", "1")
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let base = String::from_utf8(output.stdout).ok()?;
    Some(base.trim().to_owned()).filter(|base| !base.is_empty())
}

fn compact(
    ancestry: &str,
    mut tips: HashMap<String, Vec<Branch>>,
    primary: Option<&str>,
) -> Result<Vec<Commit>, String> {
    let graph = std::sync::Arc::new(crate::compact_graph::Graph::parse(ancestry)?);
    remote_diff::mark_unavailable_counterparts(&graph, &mut tips, primary);
    let similarity_source = similarity::Source::new(graph.clone(), &tips);
    let nodes = &graph.nodes;
    let indices = &graph.indices;
    let tip_indices = tips
        .keys()
        .map(|hash| {
            let index = indices.get(hash.as_str()).ok_or("missing branch tip")?;
            Ok((hash.clone(), *index))
        })
        .collect::<Result<HashMap<_, _>, String>>()?;
    if let Some(primary) = primary {
        let primary_index = tips.iter().find_map(|(hash, branches)| {
            branches
                .iter()
                .any(|branch| branch.kind == BranchKind::Local && branch.name == primary)
                .then(|| tip_indices[hash])
        });
        if let Some(primary_index) = primary_index {
            let mut integrated = vec![false; nodes.len()];
            integrated[primary_index] = true;
            for (index, node) in nodes.iter().enumerate() {
                if integrated[index] {
                    for &parent in &node.parents {
                        integrated[parent] = true;
                    }
                }
            }
            for (hash, branches) in &mut tips {
                if integrated[tip_indices[hash]] {
                    for branch in branches
                        .iter_mut()
                        .filter(|branch| branch.kind == BranchKind::Local && branch.name != primary)
                    {
                        branch.merged_into = Some(primary.to_owned());
                    }
                }
            }
        }
    }
    let mut owners = vec![BTreeSet::new(); nodes.len()];
    for (owner, (hash, _)) in tips
        .iter()
        .filter(|(_, branches)| {
            branches.is_empty() || branches.iter().any(|branch| branch.merged_into.is_none())
        })
        .enumerate()
    {
        owners[tip_indices[hash]].insert(owner);
    }
    let mut largest_child = vec![0; nodes.len()];
    let mut keep = vec![false; nodes.len()];
    let mut shared_ancestor = vec![false; nodes.len()];
    for (index, node) in nodes.iter().enumerate() {
        // Children precede parents. A new intersection of tip histories is a
        // fork; ordinary chains and old merges shared by every tip disappear.
        let reachable = std::mem::take(&mut owners[index]);
        shared_ancestor[index] = reachable.len() > 1 && reachable.len() > largest_child[index];
        keep[index] = tips.contains_key(&node.hash) || shared_ancestor[index];
        for &parent in &node.parents {
            if parent <= index {
                return Err("branch ancestry is not in topological order".into());
            }
            largest_child[parent] = largest_child[parent].max(reachable.len());
            owners[parent].extend(reachable.iter().copied());
        }
    }
    let parents = graph.project(&keep, true);
    Ok(nodes
        .iter()
        .enumerate()
        .filter(|(index, _)| keep[*index])
        .map(|(index, node)| {
            let branches = tips.remove(&node.hash).unwrap_or_default();
            let subject = if branches.is_empty() {
                "shared ancestor".into()
            } else {
                branches
                    .iter()
                    .map(|branch| branch.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            Commit {
                kind: CommitKind::Revision,
                annotation: Some(Annotation::Branch(BranchNode {
                    branches,
                    shared_ancestor: shared_ancestor[index],
                    updated_at: None,
                    update_width: 0,
                    pull_requests: Vec::new(),
                    similarity_source: similarity_source.clone(),
                    similarity: None,
                })),
                hash: node.hash.clone(),
                short_hash: node.hash[..node.hash.len().min(7)].into(),
                decorations: Default::default(),
                subject,
                author: String::new(),
                author_email: String::new(),
                author_date: String::new(),
                collaborators: Collaborators::default(),
                parents: parents[&index]
                    .iter()
                    .map(|&p| nodes[p].hash.clone())
                    .collect(),
                traversal: git::Traversal::default(),
                diff_args: Vec::new(),
                graph: vec!["* ".into()],
                graph_node: '*',
                forks: Vec::new(),
            }
        })
        .collect())
}

/// Fetch standard decorations and fallback commit dates for retained nodes,
/// including refs that do not themselves add nodes to the compact graph.
fn load_metadata(rows: &mut [Commit], date: &str) -> Result<(), String> {
    if rows.is_empty() {
        return Ok(());
    }
    let input: String = rows.iter().map(|row| format!("{}\n", row.hash)).collect();
    let output = git::pipe_through(
        git::read_command()
            .args([
                "log",
                "--no-walk=unsorted",
                "--stdin",
                "--decorate=short",
                "--color=always",
                "--no-patch",
                "--no-show-signature",
                "--no-notes",
                "-z",
                "--format=%H%x00%C(auto)%D%C(reset)%x00%cd",
            ])
            .arg(format!("--date={date}")),
        input.as_bytes(),
    )
    .ok_or("could not read branch refs or date format")?;
    let fields: Vec<_> = output
        .strip_suffix('\0')
        .unwrap_or(&output)
        .split('\0')
        .collect();
    let (records, remainder) = fields.as_chunks::<3>();
    if !remainder.is_empty() {
        return Err("invalid Git ref decoration output".into());
    }
    let refs: HashMap<_, _> = records
        .iter()
        .map(|record| (record[0], (record[1], record[2])))
        .collect();
    let mut updates = branch_updates(rows, date).into_iter();
    for row in rows.iter_mut() {
        let (decorations, commit_date) = refs
            .get(row.hash.as_str())
            .ok_or("missing branch ref decorations")?;
        if commit_date.chars().any(char::is_control) {
            return Err("Git commit dates must fit on one line; use --date=iso-strict".into());
        }
        row.decorations = (*decorations).into();
        if let Some(Annotation::Branch(node)) = &mut row.annotation {
            node.updated_at = updates
                .next()
                .expect("an update for each branch row")?
                .or_else(|| Some((*commit_date).to_owned()));
        }
    }
    let width = rows
        .iter()
        .filter_map(Commit::branch)
        .filter_map(|node| node.updated_at.as_deref())
        .map(|date| Span::raw(date).width())
        .max()
        .unwrap_or(0);
    for node in rows.iter_mut().filter_map(|row| match &mut row.annotation {
        Some(Annotation::Branch(node)) => Some(node),
        _ => None,
    }) {
        node.update_width = width;
    }
    Ok(())
}

/// The Log a fresh picker would open for this branch, which no longer
/// excludes the bases it had when an earlier picker opened it.
pub fn followed_log_args(rows: &[Commit], branch: &Branch) -> Result<Vec<String>, String> {
    let node = rows
        .iter()
        .find(|row| {
            row.branch()
                .is_some_and(|node| node.branches.iter().any(|b| b.same_ref(branch)))
        })
        .ok_or_else(|| format!("Branch {} no longer exists", branch.name))?;
    Ok(log_args(node, rows))
}

/// A missing reflog leaves the update time unknown. A ref that moved after
/// the graph snapshot must not lend its new timestamp to the pinned old tip.
fn ref_update(reference: &str, hash: &str, date: &str) -> Option<String> {
    let output = git::read_command()
        .env("LC_ALL", "C")
        .args([
            "reflog",
            "show",
            "-1",
            "--no-color",
            "--no-patch",
            "--no-show-signature",
            "--no-notes",
            "-z",
            "--format=%H%x00%gD",
        ])
        .arg(format!("--date={date}"))
        .arg(reference)
        .arg("--")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let (tip, selector) = text.strip_suffix('\0').unwrap_or(&text).split_once('\0')?;
    if tip != hash {
        return None;
    }
    selector
        .split_once("@{")?
        .1
        .strip_suffix('}')
        .map(str::to_owned)
}

/// Each reflog needs its own Git process, so read them concurrently.
/// Results follow the order of the branch rows.
fn branch_updates(rows: &[Commit], date: &str) -> Vec<Result<Option<String>, String>> {
    let nodes: Vec<_> = rows
        .iter()
        .filter_map(|row| Some((row.branch()?, row.hash.as_str())))
        .collect();
    git::read_concurrently(&nodes, |(node, hash)| {
        latest_update(&node.branches, hash, date)
    })
}

fn latest_update(branches: &[Branch], hash: &str, date: &str) -> Result<Option<String>, String> {
    let reference = if let [branch] = branches {
        Some(branch.refname())
    } else {
        // Aliases may have moved at different times. Compare reflog epochs,
        // then ask Git to format the newest event using the requested style.
        branches
            .iter()
            .filter_map(|branch| {
                let reference = branch.refname();
                let raw = ref_update(&reference, hash, "raw")?;
                let timestamp = raw.split_whitespace().next()?.parse::<i64>().ok()?;
                Some((timestamp, reference))
            })
            .max_by_key(|(timestamp, _)| *timestamp)
            .map(|(_, reference)| reference)
    };
    let updated = reference.and_then(|reference| ref_update(&reference, hash, date));
    if updated
        .as_ref()
        .is_some_and(|date| date.chars().any(char::is_control))
    {
        return Err("Git branch update dates must fit on one line; use --date=iso-strict".into());
    }
    Ok(updated)
}

/// A branch row's text, with the byte ranges of its clickable PR badges.
pub fn spans(
    commit: &Commit,
    node: &BranchNode,
    format: &crate::log_format::LogFormat,
) -> (Vec<Span<'static>>, Vec<(std::ops::Range<usize>, String)>) {
    use crate::log_format::{field_span, pad, Field};
    let mut spans = Vec::new();
    let mut urls = Vec::new();
    if format.shows(Field::Date) && node.update_width > 0 {
        let date = node.updated_at.as_deref().unwrap_or("");
        spans.push(field_span(Field::Date, pad(date, node.update_width)));
    }
    let refs: &str = if commit.decorations.is_empty() && !node.branches.is_empty() {
        // Keep pinned branch names identifiable if their refs moved during loading.
        &commit.subject
    } else {
        commit.decorations.ansi()
    };
    if !refs.is_empty() {
        spans.extend(crate::ansi::parse_line(&format!("({refs})")).spans);
    }
    if node.branches.is_empty() {
        if !spans.is_empty() {
            spans.push(Span::raw(" "));
        }
        spans.push(field_span(Field::Hash, commit.short_hash.clone()));
        spans.push(Span::styled(
            " shared ancestor",
            Style::default().fg(Color::Gray),
        ));
    }
    for (branch, badge) in &node.pull_requests {
        let prefix = if node.branches.len() > 1 {
            format!(" · {branch} ")
        } else {
            " · ".into()
        };
        spans.push(Span::raw(prefix));
        let start: usize = spans.iter().map(|span| span.content.len()).sum();
        let label = badge.label();
        urls.push((start..start + label.len(), badge.url().to_owned()));
        spans.push(Span::styled(
            label,
            Style::default()
                .fg(badge.color())
                .add_modifier(Modifier::UNDERLINED),
        ));
    }
    if let Some(summary) = &node.similarity {
        spans.push(Span::styled(
            format!(" · {}", summary.label()),
            Style::default().fg(Color::Gray),
        ));
    }
    if node.merged() {
        spans.push(Span::styled(
            format!(
                " · merged into {}",
                node.branches[0].merged_into.as_deref().unwrap()
            ),
            Style::default().fg(Color::Gray),
        ));
    } else {
        for branch in &node.branches {
            if let Some(target) = &branch.merged_into {
                spans.push(Span::styled(
                    format!(" · {} merged into {target}", branch.name),
                    Style::default().fg(Color::Gray),
                ));
            }
        }
    }
    (spans, urls)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::{History, Mode},
        git::tests::{git, git_command, succeed, trimmed, CurrentDirGuard, TestDirectory},
        input,
    };
    use crossterm::event::{
        Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::{backend::TestBackend, Terminal};

    fn graph(text: &str, heads: &[(&str, &[&str])]) -> Vec<Commit> {
        compact(
            text,
            heads
                .iter()
                .map(|(hash, names)| {
                    (
                        (*hash).into(),
                        names
                            .iter()
                            .map(|name| Branch {
                                name: (*name).into(),
                                current: false,
                                merged_into: None,
                                kind: BranchKind::Local,
                                counterpart: None,
                                push: None,
                            })
                            .collect(),
                    )
                })
                .collect(),
            Some("main"),
        )
        .unwrap()
    }

    fn edges(rows: &[Commit]) -> Vec<(&str, Vec<&str>)> {
        rows.iter()
            .map(|row| {
                (
                    row.hash.as_str(),
                    row.parents.iter().map(String::as_str).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn exit_summary_keeps_the_full_graph_after_scrolling_and_searching() {
        let long_name = format!("feature/{}", "long-name-".repeat(12));
        let mut app = App::new(graph(
            "a x\nb y\nx f\ny f\nf r\nr\n",
            &[("a", &["main"]), ("b", &[&long_name])],
        ));
        let expected = summary(&app);
        app.bottom();
        app.search = Some("main".into());
        let mut terminal = Terminal::new(TestBackend::new(30, 3)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert_eq!(summary(&app), expected);
        assert!(expected.len() > app.visible_log_rows.len());
        let mut output = Vec::new();
        crate::ansi::write_lines(&mut output, summary(&app)).unwrap();
        let output = String::from_utf8(output).unwrap();
        let plain = crate::ansi::plain(&output);
        assert!(plain.contains(&long_name));
        assert!(plain.contains("main"));
        assert!(plain.contains("shared ancestor"));
        assert_eq!(plain.lines().count(), expected.len());
        let color = !crossterm::style::Colored::ansi_color_disabled_memoized();
        for (actual, expected) in output.lines().zip(expected) {
            let actual = crate::ansi::parse_line(actual);
            // Check each character's style even if ANSI resets split spans.
            let styled_chars = |line: Line<'static>| {
                line.spans
                    .into_iter()
                    .flat_map(|span| {
                        // Crossterm encodes named colors through the indexed palette.
                        let foreground =
                            span.style.fg.filter(|_| color).map(|fg| {
                                crossterm::style::SetForegroundColor(fg.into()).to_string()
                            });
                        span.content
                            .chars()
                            .map(|ch| (ch, foreground.clone(), span.style.add_modifier))
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(styled_chars(actual), styled_chars(expected));
        }
    }

    #[test]
    fn compact_graph_keeps_tip_ancestors_forks_and_aliases() {
        let stacked = graph(
            "c x\nx b\nb a\na r\nr\n",
            &[
                ("a", &["main"]),
                ("b", &["feature", "alias"]),
                ("c", &["stacked"]),
            ],
        );
        assert_eq!(
            edges(&stacked),
            [("c", vec!["b"]), ("b", vec!["a"]), ("a", vec![])]
        );
        assert_eq!(stacked[1].branch().unwrap().branches.len(), 2);
        let diverged = graph(
            "a x\nb y\nx f\ny f\nf r\nr\n",
            &[("a", &["main"]), ("b", &["feature"])],
        );
        assert_eq!(
            edges(&diverged),
            [("a", vec!["f"]), ("b", vec!["f"]), ("f", vec![])]
        );
        assert!(diverged[2].branch().unwrap().branches.is_empty());
    }

    #[test]
    fn compact_graph_collapses_old_merges_and_preserves_multiple_bases() {
        let old_merge = graph(
            "a m\nb m\nm x y\nx r\ny r\nr\n",
            &[("a", &["main"]), ("b", &["feature"])],
        );
        assert_eq!(
            edges(&old_merge),
            [("a", vec!["m"]), ("b", vec!["m"]), ("m", vec![])]
        );
        let criss_cross = graph(
            "a x y\nb y x\nx r\ny r\nr\n",
            &[("a", &["main"]), ("b", &["feature"])],
        );
        assert_eq!(
            edges(&criss_cross),
            [
                ("a", vec!["x", "y"]),
                ("b", vec!["x", "y"]),
                ("x", vec![]),
                ("y", vec![])
            ]
        );
        let redundant = graph(
            "a x c\nb x\nx c\nc r\nr\n",
            &[("a", &["main"]), ("b", &["feature"]), ("c", &["old"])],
        );
        assert_eq!(
            edges(&redundant),
            [
                ("a", vec!["x"]),
                ("b", vec!["x"]),
                ("x", vec!["c"]),
                ("c", vec![])
            ]
        );
        let unrelated = graph("a r\nb s\nr\ns\n", &[("a", &["main"]), ("b", &["orphan"])]);
        assert_eq!(edges(&unrelated), [("a", vec![]), ("b", vec![])]);
    }

    #[test]
    fn branch_routing_rows_belong_to_the_preceding_node() {
        let mut app = App::new(graph(
            "a f\nb f\nf\n",
            &[("a", &["main"]), ("b", &["feature"])],
        ));
        app.selected = 1;
        let mut terminal = Terminal::new(TestBackend::new(60, 10)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert_eq!(app.visible_log_rows, [Some(0), Some(1), Some(1), Some(2)]);
        let y = app.log_row_origin;
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, y + 1)].bg, crate::ui::dark_gray_background());
        assert_eq!(buffer[(0, y + 2)].bg, crate::ui::dark_gray_background());
        assert_eq!(buffer[(0, y + 3)].bg, Color::Reset);
    }

    #[test]
    fn branch_markers_distinguish_current_local_remote_and_shared_nodes() {
        let mut rows = graph(
            "a f\nb f\nc f\nf r\nr\n",
            &[
                ("a", &["main"]),
                ("b", &["origin/main"]),
                ("c", &["feature"]),
            ],
        );
        for row in &mut rows {
            let Some(Annotation::Branch(node)) = &mut row.annotation else {
                panic!("expected branch node");
            };
            match row.hash.as_str() {
                "a" => node.branches[0].current = true,
                "b" => node.branches[0].kind = BranchKind::Remote,
                "c" => node.branches.push(Branch {
                    name: "origin/feature".into(),
                    current: false,
                    merged_into: None,
                    kind: BranchKind::Remote,
                    counterpart: None,
                    push: None,
                }),
                _ => {}
            }
        }
        let mut app = App::new(rows);
        app.history = History::Branches;
        let mut terminal = Terminal::new(TestBackend::new(90, 12)).unwrap();
        // Moving the cursor must not move the checked-out branch's marker.
        for selected in [0, 2, 3] {
            app.selected = selected;
            terminal
                .draw(|frame| crate::ui::draw(frame, &mut app))
                .unwrap();
            for (hash, marker, color) in [
                ("a", "◆", Color::LightGreen),
                ("b", "○", Color::Cyan),
                ("c", "●", Color::Cyan),
                (
                    "f",
                    "●",
                    if selected == 3 {
                        Color::Gray
                    } else {
                        Color::DarkGray
                    },
                ),
            ] {
                let index = app.commits.iter().position(|row| row.hash == hash).unwrap();
                let y = app
                    .visible_log_rows
                    .iter()
                    .position(|row| *row == Some(index))
                    .unwrap();
                let buffer = terminal.backend().buffer();
                let cell = (0..90)
                    .map(|x| &buffer[(x, 1 + y as u16)])
                    .find(|cell| cell.symbol() == marker)
                    .unwrap_or_else(|| panic!("missing {marker} for {hash}"));
                assert_eq!(cell.fg, color, "{hash}");
                if hash == "f" {
                    let hash_cell = (0..90)
                        .map(|x| &buffer[(x, 1 + y as u16)])
                        .find(|cell| cell.symbol() == "f")
                        .expect("shared ancestor hash");
                    assert_eq!(hash_cell.fg, Color::Yellow);
                }
            }
        }
    }

    #[test]
    fn merged_labels_preserve_real_forks_and_shared_default_tips() {
        // A merged branch can also sit exactly where an open topic diverged.
        let rows = graph(
            "a m\nm b x\nc b\nb r\nx r\nr\n",
            &[("a", &["main"]), ("b", &["merged"]), ("c", &["topic"])],
        );
        assert_eq!(
            edges(&rows),
            [("a", vec!["b"]), ("c", vec!["b"]), ("b", vec![])]
        );
        assert_eq!(log_args(&rows[0], &rows), ["a", "^b", "--"]);
        assert_eq!(log_args(&rows[2], &rows), ["b", "--"]);
        assert!(rows[2].branch().unwrap().shared_ancestor);
        // An alias merged at the default tip must not turn the entire node
        // into a retired branch and remove a stacked topic's real base.
        let rows = graph(
            "b a\na r\nr\n",
            &[("a", &["alias", "main"]), ("b", &["topic"])],
        );
        assert!(!rows[1].branch().unwrap().merged());
        assert_eq!(log_args(&rows[0], &rows), ["b", "^a", "--"]);
        assert!(rows[1].branch().unwrap().branches[0].merged_into.is_some());
        assert!(rows[0].branch().unwrap().branches[0].merged_into.is_none());
    }

    fn commit(tree: &str, message: &str, parents: &[&str]) -> String {
        let mut args = vec!["commit-tree", tree, "-m", message];
        for parent in parents {
            args.extend(["-p", *parent]);
        }
        git(&args)
    }

    fn interactive() -> Box<App> {
        match load(&[], false, ColorWhen::Unspecified).unwrap() {
            Launch::Interactive(app) => app,
            Launch::Print(text) => panic!("expected interactive branches, got {text:?}"),
        }
    }

    fn press(app: &mut App, code: KeyCode) {
        input::handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), app);
    }

    #[test]
    fn tab_does_not_open_a_branch_log() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        let tree = git(&["write-tree"]);
        let root = commit(&tree, "root", &[]);
        let main = commit(&tree, "main", &[&root]);
        let feature = commit(&tree, "feature", &[&root]);
        git(&["update-ref", "refs/heads/main", &main]);
        git(&["update-ref", "refs/heads/feature", &feature]);
        let mut app = interactive();
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.history, History::Branches);
        assert_eq!(app.mode, Mode::Log);
    }

    #[test]
    fn logs_of_shared_ancestors_cannot_be_watched() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        let tree = git(&["write-tree"]);
        let root = commit(&tree, "root", &[]);
        let base = commit(&tree, "base", &[&root]);
        let first = commit(&tree, "first", &[&base]);
        let second = commit(&tree, "second", &[&base]);
        git(&["update-ref", "refs/heads/main", &root]);
        git(&["update-ref", "refs/heads/first", &first]);
        git(&["update-ref", "refs/heads/second", &second]);
        let mut app = interactive();
        app.watch = true;
        app.selected = app.commits.iter().position(|c| c.hash == base).unwrap();
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.history, History::Log);
        press(&mut app, KeyCode::Char('W'));
        assert!(!app.watch);
        assert_eq!(app.status.as_deref(), Some("This view cannot be watched"));
    }

    #[test]
    fn watched_logs_opened_from_branches_follow_the_selected_ref() {
        for remote in [false, true] {
            let directory = TestDirectory::new();
            let _cwd = CurrentDirGuard::enter(directory.path());
            git(&["init", "-qb", "main"]);
            let tree = git(&["write-tree"]);
            let root = commit(&tree, "root", &[]);
            let feature = commit(&tree, "feature", &[&root]);
            git(&["update-ref", "refs/heads/main", &root]);
            let reference = if remote {
                git(&["update-ref", "refs/heads/alias", &root]);
                git(&[
                    "symbolic-ref",
                    "refs/remotes/origin/HEAD",
                    "refs/remotes/origin/feature",
                ]);
                "refs/remotes/origin/feature"
            } else {
                // The current alias wins over the first name at this tip.
                git(&["update-ref", "refs/heads/alias", &feature]);
                git(&["symbolic-ref", "HEAD", "refs/heads/feature"]);
                "refs/heads/feature"
            };
            git(&["update-ref", reference, &feature]);
            // A tag with the same short name must not redirect the refresh.
            let tag = if remote { "origin/feature" } else { "feature" };
            git(&["tag", tag, &root]);
            let mut app = interactive();
            app.selected = app.commits.iter().position(|c| c.hash == feature).unwrap();
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.history, History::Log);
            assert!(!app.watch);
            press(&mut app, KeyCode::Char('W'));
            assert!(app.poll_watch());
            let advanced = commit(&tree, "advanced feature", &[&feature]);
            git(&["update-ref", reference, &advanced]);
            assert!(app.poll_watch());
            let hashes: Vec<_> = app.commits.iter().map(|c| c.hash.as_str()).collect();
            if remote {
                assert_eq!(hashes, [&advanced, &feature], "{reference}");
                assert_eq!(app.commits[app.selected].hash, feature);
            } else {
                // The alias left at the old tip now marks where feature forked.
                assert_eq!(hashes, [&advanced], "{reference}");
            }
            assert!(!app.poll_watch());
        }
    }

    #[test]
    fn menus_copy_the_hash_a_branch_has_moved_to() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        let tree = git(&["write-tree"]);
        let base = commit(&tree, "base", &[]);
        let feature = commit(&tree, "feature", &[&base]);
        git(&["update-ref", "refs/heads/main", &base]);
        git(&["update-ref", "refs/heads/feature", &feature]);
        let mut app = interactive();
        app.watch = true;
        app.poll_watch();
        app.selected = app.commits.iter().position(|c| c.hash == feature).unwrap();
        press(&mut app, KeyCode::Char('.'));
        for label in ["Copy…", "Copy hash"] {
            let menu = app.item_menu.as_mut().unwrap();
            let mut entries = menu.entries.iter();
            menu.selected = entries.position(|entry| entry.label == label).unwrap();
            if label == "Copy hash" {
                let amended = commit(&tree, "amended feature", &[&base]);
                git(&["update-ref", "refs/heads/feature", &amended]);
                assert!(app.poll_watch());
                press(&mut app, KeyCode::Enter);
                assert_eq!(app.pending_copy, Some(amended));
            } else {
                press(&mut app, KeyCode::Enter);
            }
        }
    }

    #[test]
    fn watched_branch_logs_follow_rebases_onto_advanced_bases() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        let tree = git(&["write-tree"]);
        let base = commit(&tree, "base", &[]);
        let feature = commit(&tree, "feature", &[&base]);
        git(&["update-ref", "refs/heads/main", &base]);
        git(&["update-ref", "refs/heads/feature", &feature]);
        let mut app = interactive();
        app.selected = app.commits.iter().position(|c| c.hash == feature).unwrap();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('W'));
        app.poll_watch();
        let advanced = commit(&tree, "advanced main", &[&base]);
        let rebased = commit(&tree, "rebased feature", &[&advanced]);
        git(&["update-ref", "refs/heads/main", &advanced]);
        git(&["update-ref", "refs/heads/feature", &rebased]);
        assert!(app.poll_watch());
        let subjects: Vec<_> = app.commits.iter().map(|c| c.subject.as_str()).collect();
        assert_eq!(subjects, ["rebased feature"]);
    }

    #[test]
    fn watched_logs_of_deleted_branches_recover_when_recreated() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        let tree = git(&["write-tree"]);
        let base = commit(&tree, "base", &[]);
        let feature = commit(&tree, "feature", &[&base]);
        git(&["update-ref", "refs/heads/main", &base]);
        git(&["update-ref", "refs/heads/feature", &feature]);
        let mut app = interactive();
        app.selected = app.commits.iter().position(|c| c.hash == feature).unwrap();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('W'));
        app.poll_watch();
        git(&["update-ref", "-d", "refs/heads/feature"]);
        assert!(app.poll_watch());
        assert!(app.status.is_some());
        // Retry only after a delay, unless the refs change.
        assert!(!app.poll_watch());
        git(&["update-ref", "refs/heads/feature", &feature]);
        assert!(app.poll_watch());
        assert_eq!(app.status, None);
        assert_eq!(app.commits[0].hash, feature);
    }

    #[test]
    fn watching_branch_cleanup_preserves_names_and_resumes_after_a_followed_log() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        let tree = git(&["write-tree"]);
        let root = commit(&tree, "root", &[]);
        let main = commit(&tree, "main", &[&root]);
        let feature = commit(&tree, "feature", &[&root]);
        git(&["update-ref", "refs/heads/main", &main]);
        git(&["update-ref", "refs/heads/feature", &feature]);
        git(&["branch", "alias", &feature]);
        git(&["checkout", "-q", "feature"]);
        let mut app = interactive();
        app.selected = app.commits.iter().position(|c| c.hash == feature).unwrap();
        press(&mut app, KeyCode::Char('W'));
        assert!(app.watch);
        assert!(app.poll_watch());
        assert!(!app.poll_watch());
        let advanced = commit(&tree, "advanced feature", &[&feature]);
        git(&["update-ref", "refs/heads/feature", &advanced]);
        // The alias keeps the original hash visible, but selection follows
        // the surviving branch name even when its commit changes.
        assert!(app.poll_watch());
        assert_eq!(app.commits[app.selected].hash, advanced);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.history, History::Log);
        assert!(!app.watch);
        git(&["checkout", "-q", "main"]);
        git(&["branch", "-D", "feature", "alias"]);
        app.reference_back();
        assert!(app.watch);
        assert!(app.poll_watch());
        assert_eq!(app.history, History::Branches);
        assert_eq!(app.commits.len(), 1);
        assert_eq!(app.commits[app.selected].hash, main);
        press(&mut app, KeyCode::Char('W'));
        git(&["branch", "new-feature", &feature]);
        assert!(!app.poll_watch());
        assert_eq!(app.commits.len(), 1);
        press(&mut app, KeyCode::Char('W'));
        assert!(app.poll_watch());
        assert!(app.commits.iter().any(|c| c.hash == feature));
    }

    #[test]
    fn branch_watch_stays_open_across_empty_and_single_branch_lists() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        let Launch::Interactive(mut app) = load(
            &["--watch".into(), "--date=iso-strict".into()],
            false,
            ColorWhen::Unspecified,
        )
        .unwrap() else {
            panic!("watch must keep the empty picker open");
        };
        assert_eq!(app.history, History::Branches);
        assert!(app.watch);
        assert!(app.commits.is_empty());
        // A freshly loaded picker reloads only after a change.
        assert!(!app.poll_watch());
        let tree = git(&["write-tree"]);
        let root = commit(&tree, "root", &[]);
        git(&["update-ref", "refs/heads/main", &root]);
        assert!(app.poll_watch());
        assert_eq!(app.commits.len(), 1);
        // Switching between aliases at the same commit changes current markers.
        git(&["branch", "alias"]);
        assert!(app.poll_watch());
        git(&["checkout", "-q", "alias"]);
        assert!(app.poll_watch());
        assert!(app.commits[0]
            .branch()
            .unwrap()
            .branches
            .iter()
            .any(|b| b.name == "alias" && b.current));
        git(&["checkout", "-q", "--detach"]);
        git(&["branch", "-D", "alias", "main"]);
        assert!(app.poll_watch());
        assert!(app.commits.is_empty());
        assert_eq!(app.history, History::Branches);
    }

    #[test]
    fn branch_logs_stop_at_forks_and_return_to_the_picker_without_checkout() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        let tree = git(&["write-tree"]);
        let root = commit(&tree, "root", &[]);
        let main = commit(&tree, "main", &[&root]);
        let feature = commit(&tree, "feature", &[&root]);
        let stacked = commit(&tree, "stacked", &[&feature]);
        for (name, hash) in [
            ("main", &main),
            ("feature", &feature),
            ("alias", &feature),
            ("stacked", &stacked),
        ] {
            git(&["update-ref", &format!("refs/heads/{name}"), hash]);
        }
        git(&["symbolic-ref", "HEAD", "refs/heads/stacked"]);
        let mut app = interactive();
        assert_eq!(app.history, History::Branches);
        assert_eq!(app.commits.len(), 4);
        assert_eq!(app.commits[app.selected].hash, stacked);
        assert_eq!(app.status, None);
        assert!(!app.log_folds.reading());
        let mut terminal = Terminal::new(TestBackend::new(90, 12)).unwrap();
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
        assert!(screen.contains("Branches"));
        assert!(screen.contains("HEAD -> stacked"));
        assert!(screen.contains("alias") && screen.contains("feature"));
        assert!(screen.contains("shared ancestor"));
        assert!(!screen.contains(" Show "));
        assert!(screen.contains(['╭', '╮', '├', '┤']));
        let picker_summary = summary(&app);
        for hash in [&stacked, &main, &feature, &root] {
            app.selected = app
                .commits
                .iter()
                .position(|row| &row.hash == hash)
                .unwrap();
            let selected = app.selected;
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.history, History::Log);
            assert_eq!(app.mode, Mode::Log);
            assert_eq!(app.status, None);
            assert_eq!(app.commits.len(), 1);
            assert_eq!(&app.commits[0].hash, hash);
            assert_eq!(summary(app.branch_picker().unwrap()), picker_summary);
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.mode, Mode::Show);
            assert_eq!(app.status, None);
            assert_eq!(summary(app.branch_picker().unwrap()), picker_summary);
            press(&mut app, KeyCode::Esc);
            assert_eq!(app.mode, Mode::Log);
            press(
                &mut app,
                if hash == &feature {
                    KeyCode::Backspace
                } else {
                    KeyCode::Esc
                },
            );
            assert_eq!(app.history, History::Branches);
            assert_eq!(app.selected, selected);
        }
        // Alias names participate in search, and a single click opens their log.
        app.begin_search(false);
        app.search_input = Some("alias".into());
        app.submit_search();
        assert_eq!(app.commits[app.selected].hash, feature);
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let row = app
            .visible_log_rows
            .iter()
            .position(|&row| row == Some(app.selected))
            .unwrap();
        let y = app.log_row_origin + row as u16;
        input::handle(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 4,
                row: y,
                modifiers: KeyModifiers::NONE,
            }),
            &mut app,
        );
        assert_eq!(app.history, History::Log);
        assert_eq!(app.commits[0].hash, feature);
        assert_eq!(git(&["symbolic-ref", "HEAD"]), "refs/heads/stacked");
    }

    #[test]
    fn merged_branches_keep_full_history_without_truncating_main() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        let tree = git(&["write-tree"]);
        let root = commit(&tree, "root", &[]);
        let main_line = commit(&tree, "main line", &[&root]);
        let review = commit(&tree, "review fixes", &[&root]);
        let merged = commit(&tree, "merge review fixes", &[&main_line, &review]);
        let main = commit(&tree, "after merge", &[&merged]);
        git(&["update-ref", "refs/heads/main", &main]);
        git(&["update-ref", "refs/heads/review-fixes", &review]);
        // A merged side tip alone must not cut the main Log. Adding an open
        // topic keeps its real shared ancestor as a cutoff, past the merged tip.
        for with_topic in [false, true] {
            if with_topic {
                let topic = commit(&tree, "open topic", &[&root]);
                git(&["update-ref", "refs/heads/topic", &topic]);
            }
            let mut app = interactive();
            let old = app
                .commits
                .iter()
                .position(|row| row.hash == review)
                .unwrap();
            assert!(app
                .log_format
                .text(&app.commits[old])
                .contains("(review-fixes) · merged into main"));
            assert!(!app
                .log_format
                .text(&app.commits[app.selected])
                .contains("merged into"));
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.status, None);
            let hashes: HashSet<_> = app.commits.iter().map(|row| row.hash.as_str()).collect();
            let mut expected: HashSet<_> = [&main, &merged, &main_line, &review]
                .into_iter()
                .map(String::as_str)
                .collect();
            if !with_topic {
                expected.insert(&root);
            }
            assert_eq!(hashes, expected);
            press(&mut app, KeyCode::Esc);
            app.selected = old;
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.status, None);
            assert_eq!(
                app.commits
                    .iter()
                    .map(|row| row.hash.as_str())
                    .collect::<HashSet<_>>(),
                [review.as_str(), root.as_str()].into()
            );
            press(&mut app, KeyCode::Esc);
            assert_eq!(app.history, History::Branches);
            assert_eq!(app.selected, old);
        }
    }

    #[test]
    fn fast_forwarded_branch_does_not_become_a_log_cutoff() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        let tree = git(&["write-tree"]);
        let root = commit(&tree, "root", &[]);
        let review = commit(&tree, "review fixes", &[&root]);
        let main = commit(&tree, "after fast forward", &[&review]);
        git(&["update-ref", "refs/heads/main", &main]);
        git(&["update-ref", "refs/heads/review-fixes", &review]);
        let mut app = interactive();
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.status, None);
        assert_eq!(app.commits.len(), 3);
        assert!(app.commits.iter().any(|row| row.hash == root));
    }

    #[test]
    fn unrelated_histories_stop_the_walk_without_hiding_their_forks() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        let tree = git(&["write-tree"]);
        let old = commit(&tree, "old", &[]);
        let base = commit(&tree, "base", &[&old]);
        let main = commit(&tree, "main", &[&base]);
        let feature = commit(&tree, "feature", &[&base]);
        let orphan_old = commit(&tree, "orphan old", &[]);
        let orphan_base = commit(&tree, "orphan base", &[&orphan_old]);
        let orphan = commit(&tree, "orphan", &[&orphan_base]);
        // Shares history with both, so its forks with each must stay listed.
        let bridge = commit(&tree, "bridge", &[&feature, &orphan_base]);
        let tips = [&main, &feature, &orphan, &bridge];
        for first in 0..tips.len() {
            let mut hashes: Vec<String> = tips.iter().map(|hash| (*hash).clone()).collect();
            hashes.rotate_left(first);
            let mut args = hashes.clone();
            args.extend(
                history_cutoffs(&hashes)
                    .iter()
                    .map(|cutoff| format!("^{cutoff}^@")),
            );
            let mut command = vec!["rev-list"];
            command.extend(args.iter().map(String::as_str));
            let walked = git(&command);
            let walked: HashSet<_> = walked.lines().collect();
            assert!(walked.contains(base.as_str()), "{first}");
            assert!(walked.contains(orphan_base.as_str()), "{first}");
            // The bridge alone shares history with every tip.
            if hashes[0] != bridge {
                assert!(!walked.contains(old.as_str()), "{first}");
                assert!(!walked.contains(orphan_old.as_str()), "{first}");
            }
        }
    }

    #[test]
    fn branch_tips_peel_annotated_tags() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        let tree = git(&["write-tree"]);
        let root = commit(&tree, "root", &[]);
        let main = commit(&tree, "main", &[&root]);
        let side = commit(&tree, "side", &[&root]);
        git(&["update-ref", "refs/heads/main", &main]);
        git(&["update-ref", "refs/heads/side", &side]);
        git(&["tag", "-a", "-m", "tag", "tagged", &side]);
        let tag = git(&["rev-parse", "refs/tags/tagged"]);
        // Git refuses to point a branch at a tag, but other tools can.
        std::fs::write(".git/refs/heads/tagged", format!("{tag}\n")).unwrap();
        git(&["update-ref", "refs/remotes/origin/main", &tag]);
        let app = interactive();
        let tip = |name: &str| {
            app.commits
                .iter()
                .find(|row| {
                    row.branch()
                        .is_some_and(|node| node.branches.iter().any(|branch| branch.name == name))
                })
                .map(|row| row.hash.as_str())
        };
        assert_eq!(tip("tagged"), Some(side.as_str()));
        assert_eq!(tip("origin/main"), Some(side.as_str()));
    }

    #[test]
    fn merged_status_uses_the_local_remote_default_instead_of_the_checkout() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "trunk"]);
        let tree = git(&["write-tree"]);
        let root = commit(&tree, "root", &[]);
        let trunk = commit(&tree, "trunk", &[&root]);
        let feature = commit(&tree, "feature", &[&root]);
        let stacked = commit(&tree, "stacked", &[&feature]);
        for (name, hash) in [
            ("trunk", &trunk),
            ("main", &root),
            ("feature", &feature),
            ("stacked", &stacked),
        ] {
            git(&["update-ref", &format!("refs/heads/{name}"), hash]);
        }
        git(&["update-ref", "refs/remotes/origin/trunk", &trunk]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/trunk",
        ]);
        git(&["symbolic-ref", "HEAD", "refs/heads/stacked"]);
        let app = interactive();
        let branch = |name: &str| {
            app.commits
                .iter()
                .filter_map(Commit::branch)
                .flat_map(|node| &node.branches)
                .find(|branch| branch.name == name)
                .unwrap()
        };
        assert_eq!(branch("main").merged_into.as_deref(), Some("trunk"));
        assert_eq!(branch("trunk").merged_into, None);
        assert_eq!(branch("feature").merged_into, None);
        assert_eq!(branch("stacked").merged_into, None);
        assert!(branch("stacked").current);
    }

    #[test]
    fn remote_default_names_the_base_of_local_main_and_feature_logs() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        let tree = git(&["write-tree"]);
        let root = commit(&tree, "root", &[]);
        let base = commit(&tree, "published main", &[&root]);
        let main = commit(&tree, "local main work", &[&base]);
        let feature = commit(&tree, "feature work", &[&base]);
        git(&["update-ref", "refs/heads/main", &main]);
        git(&["update-ref", "refs/remotes/origin/main", &base]);
        // Keep the single-local-branch fast path even with a tracking ref.
        assert!(matches!(
            load(&[], false, ColorWhen::Unspecified).unwrap(),
            Launch::Print(_)
        ));
        git(&["update-ref", "refs/heads/feature", &feature]);
        // Recognize origin/main even in a repository lacking origin/HEAD.
        let mut app = interactive();
        let ancestor = app.commits.iter().position(|row| row.hash == base).unwrap();
        assert!(app
            .log_format
            .text(&app.commits[ancestor])
            .contains("(origin/main)"));
        assert_eq!(app.commits.len(), 3);
        for hash in [&main, &feature] {
            app.selected = app
                .commits
                .iter()
                .position(|row| &row.hash == hash)
                .unwrap();
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.status, None);
            assert_eq!(app.commits.len(), 1);
            assert_eq!(&app.commits[0].hash, hash);
            press(&mut app, KeyCode::Esc);
        }
        app.selected = ancestor;
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.commits
                .iter()
                .map(|row| row.hash.as_str())
                .collect::<HashSet<_>>(),
            [base.as_str(), root.as_str()].into()
        );
        // A configured remote default can have a different name and may
        // advance beyond the actual common ancestor of the local branches.
        let upstream = commit(&tree, "upstream advanced", &[&base]);
        git(&["update-ref", "refs/remotes/origin/trunk", &upstream]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/trunk",
        ]);
        let app = interactive();
        assert_eq!(app.commits.len(), 4);
        let named = app.commits.iter().find(|row| row.hash == upstream).unwrap();
        assert!(app.log_format.text(named).contains("origin/trunk"));
        assert!(!app.log_format.text(named).contains("merged into"));
        let fork = app.commits.iter().find(|row| row.hash == base).unwrap();
        assert!(fork.branch().unwrap().branches.is_empty());
        assert!(!app
            .commits
            .iter()
            .filter_map(Commit::branch)
            .flat_map(|node| &node.branches)
            .any(|branch| branch.name == "origin/main"));
        // When local and remote tips coincide they share one node, with
        // the remote label retained rather than marked merged into main.
        git(&["update-ref", "refs/heads/main", &upstream]);
        let app = interactive();
        let named = app.commits.iter().find(|row| row.hash == upstream).unwrap();
        assert!(app.log_format.text(named).contains("HEAD -> main"));
        assert!(app.log_format.text(named).contains("origin/trunk"));
    }

    #[test]
    fn branch_nodes_use_git_decorations_for_head_tags_and_other_remotes() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        let tree = git(&["write-tree"]);
        let root = commit(&tree, "root", &[]);
        let main = commit(&tree, "main", &[&root]);
        git(&["update-ref", "refs/heads/main", &main]);
        git(&["update-ref", "refs/heads/feature", &root]);
        git(&["tag", "-a", "published", "-m", "published", &root]);
        git(&["update-ref", "refs/remotes/upstream/main", &root]);
        let app = interactive();
        for row in &app.commits {
            let expected = git(&[
                "log",
                "--no-walk",
                "--decorate=short",
                "--format=%D",
                &row.hash,
            ]);
            assert_eq!(&*row.decorations, expected);
            assert!(app.log_format.text(row).contains(&format!("({expected})")));
        }
        let root = app.commits.iter().find(|row| row.hash == root).unwrap();
        assert!(root.decorations.contains("tag: published"));
        assert!(root.decorations.contains("upstream/main"));
        assert!(app.commits[app.selected]
            .decorations
            .contains("HEAD -> main"));
    }

    #[test]
    fn ref_colors_match_git_in_branch_and_log_formats() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        let tree = git(&["write-tree"]);
        let root = commit(&tree, "root", &[]);
        let middle = commit(&tree, "undecorated", &[&root]);
        let main = commit(&tree, "main", &[&middle]);
        git(&["update-ref", "refs/heads/main", &main]);
        git(&["update-ref", "refs/heads/upstream/local", &root]);
        git(&["update-ref", "refs/remotes/upstream/main", &root]);
        git(&["tag", "published", &root]);
        for custom in [false, true] {
            if custom {
                for (key, value) in [
                    ("color.decorate.branch", "bold #123456"),
                    ("color.decorate.remoteBranch", "italic 201"),
                    ("color.decorate.HEAD", "normal"),
                    ("color.decorate.tag", "yellow blue ul"),
                ] {
                    git(&["config", key, value]);
                }
            }
            let branches = interactive();
            let log = git::load_log(&["--all".into()]).unwrap();
            let undecorated = log.iter().find(|row| row.hash == middle).unwrap();
            assert!(undecorated.decorations.is_empty());
            for row in branches.commits.iter().chain(&log) {
                let colored = git(&[
                    "log",
                    "--no-walk",
                    "--decorate=short",
                    "--color=always",
                    "--format=%C(auto)%D%C(reset)",
                    &row.hash,
                ]);
                let plain = crate::ansi::plain(&colored);
                assert_eq!(&*row.decorations, plain);
                for format in [
                    crate::log_format::LogFormat::default(),
                    crate::log_format::LogFormat::parse("%h%d %s").unwrap(),
                    crate::log_format::LogFormat::parse("%D %s").unwrap(),
                ] {
                    let actual = format.spans(row);
                    for expected in crate::ansi::parse_line(&colored).spans {
                        assert!(
                            actual.iter().any(|span| span == &expected),
                            "missing {expected:?} in {actual:?}; custom={custom}"
                        );
                    }
                    let text = format.text(row);
                    assert!(!text.contains('\x1b'));
                    if !plain.is_empty() {
                        assert!(text.contains(&plain));
                    }
                }
            }
        }
    }

    #[test]
    fn branch_update_dates_follow_ref_moves_and_the_newest_alias() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        let dated = |args: &[&str], date: &str| {
            trimmed(succeed(
                git_command(args)
                    .env("GIT_AUTHOR_DATE", "2001-01-01T00:00:00+00:00")
                    .env("GIT_COMMITTER_DATE", date),
            ))
        };

        let tree = git(&["write-tree"]);
        let base = dated(
            &["commit-tree", &tree, "-m", "shared base"],
            "1999-01-01T00:00:00+00:00",
        );
        let root = dated(
            &["commit-tree", &tree, "-p", &base, "-m", "root"],
            "2001-01-01T00:00:00+00:00",
        );
        let main = dated(
            &["commit-tree", &tree, "-p", &root, "-m", "main"],
            "2001-01-02T00:00:00+00:00",
        );
        dated(
            &["update-ref", "--create-reflog", "refs/heads/main", &main],
            "2019-01-01T00:00:00+00:00",
        );
        dated(
            &["update-ref", "--create-reflog", "refs/heads/feature", &main],
            "2018-01-01T00:00:00+00:00",
        );
        dated(
            &["update-ref", "--create-reflog", "refs/heads/feature", &root],
            "2020-01-03T00:00:00+00:00",
        );
        dated(
            &["update-ref", "--create-reflog", "refs/heads/alias", &main],
            "2021-01-04T00:00:00+00:00",
        );
        git(&["config", "core.logAllRefUpdates", "false"]);
        let side = dated(
            &["commit-tree", &tree, "-p", &base, "-m", "side"],
            "2001-01-03T00:00:00+00:00",
        );
        git(&["update-ref", "refs/heads/side", &side]);
        let orphan = dated(
            &["commit-tree", &tree, "-m", "no reflog"],
            "2002-01-01T00:00:00+00:00",
        );
        git(&["update-ref", "refs/heads/without-reflog", &orphan]);
        git(&["config", "log.date", "short"]);
        let mut app = interactive();
        let updated = |app: &App, hash: &str| {
            app.commits
                .iter()
                .find(|row| row.hash == hash)
                .unwrap()
                .branch()
                .unwrap()
                .updated_at
                .clone()
        };
        assert_eq!(updated(&app, &main).as_deref(), Some("2021-01-04"));
        assert_eq!(updated(&app, &root).as_deref(), Some("2020-01-03"));
        assert_eq!(updated(&app, &orphan).as_deref(), Some("2002-01-01"));
        assert_eq!(updated(&app, &base).as_deref(), Some("1999-01-01"));
        assert!(app
            .commits
            .iter()
            .find(|row| row.hash == base)
            .unwrap()
            .branch()
            .unwrap()
            .branches
            .is_empty());
        let row = &app.commits[app.selected];
        assert!(app.log_format.text(row).contains("2021-01-04"));
        assert!(app.log_format.text(row).contains("HEAD -> main"));
        press(&mut app, KeyCode::Char('d'));
        assert!(!app
            .log_format
            .text(&app.commits[app.selected])
            .contains("2021-01-04"));
        assert!(app
            .log_format
            .text(&app.commits[app.selected])
            .contains("HEAD -> main"));
        let Launch::Interactive(app) =
            load(&["--date=iso-strict".into()], false, ColorWhen::Unspecified).unwrap()
        else {
            panic!("expected graph")
        };
        assert!(updated(&app, &root)
            .unwrap()
            .starts_with("2020-01-03T00:00:00"));
        assert!(updated(&app, &base)
            .unwrap()
            .starts_with("1999-01-01T00:00:00"));
        assert!(load(&["--date=format:%n".into()], false, ColorWhen::Unspecified).is_err());
        assert!(load(
            &["--date=invalid-date-style".into()],
            false,
            ColorWhen::Unspecified
        )
        .is_err());
    }

    #[test]
    fn trivial_lists_exit_but_detached_and_same_tip_branches_stay_interactive() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        assert!(
            matches!(load(&[], false, ColorWhen::Unspecified).unwrap(), Launch::Print(text) if text.is_empty())
        );
        let tree = git(&["write-tree"]);
        let root = commit(&tree, "root", &[]);
        git(&["update-ref", "refs/heads/main", &root]);
        assert!(
            matches!(load(&[], false, ColorWhen::Unspecified).unwrap(), Launch::Print(text) if text.trim() == git(&["branch", "--list"]))
        );
        git(&["branch", "alias"]);
        assert_eq!(interactive().commits.len(), 1);
        git(&["branch", "-D", "alias"]);
        git(&["checkout", "-q", "--detach"]);
        let app = interactive();
        assert_eq!(app.commits.len(), 1);
        assert!(!app.commits[0].branch().unwrap().branches[0].current);
        for args in [vec!["-d", "main"], vec!["new-branch"], vec!["--all"]] {
            assert!(load(
                &args.into_iter().map(str::to_owned).collect::<Vec<_>>(),
                false,
                ColorWhen::Unspecified,
            )
            .is_err());
        }
    }
}
