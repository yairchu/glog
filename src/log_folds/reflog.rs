//! Reflog folds describe operations; successive rebases can form a chain
//! when their targets advance along the same ancestry path.
use std::collections::{BTreeMap, HashMap};

use crate::git::{self, Commit};

use super::{Fold, Layout};

#[derive(Default)]
pub(super) struct Folds {
    groups: BTreeMap<usize, Group>,
    /// Rebase chains by their newest header.
    chains: BTreeMap<usize, Chain>,
    /// Repeated visits by the entry representing them.
    visits: BTreeMap<usize, Visits>,
    /// The header of the group holding each row.
    group_of: Vec<Option<usize>>,
    /// The header of the visits listing each row as an entry.
    visit_of: Vec<Option<usize>>,
    repeated: Vec<Option<usize>>,
}

struct Visits {
    entries: Vec<usize>,
    expanded: bool,
}

impl Visits {
    fn rows<'a>(&'a self, groups: &'a BTreeMap<usize, Group>) -> impl Iterator<Item = usize> + 'a {
        self.entries.iter().flat_map(|entry| {
            groups
                .get(entry)
                .map_or(std::slice::from_ref(entry), |group| group.rows.as_slice())
                .iter()
                .copied()
        })
    }
}

#[derive(PartialEq, Eq)]
enum Kind {
    Rebase,
    Amend,
}

struct Chain {
    // Individual rebase headers, newest first. The newest header also
    // represents the chain so opening a commit keeps its usual meaning.
    headers: Vec<usize>,
    expanded: bool,
}

struct Group {
    kind: Kind,
    // Newest first, with the entry representing the fold at the head.
    // Entries from other refs may be interleaved in `reflog --all`.
    rows: Vec<usize>,
    expanded: bool,
}

impl Folds {
    pub(super) fn new(commits: &[Commit], repository: Option<&git::Repository>) -> Self {
        Self::with_ancestry(commits, |pairs| git::ancestor_pairs(pairs, repository))
    }

    pub(super) fn with_ancestry(
        commits: &[Commit],
        are_ancestors: impl FnOnce(&[(&str, &str)]) -> Vec<bool>,
    ) -> Self {
        let mut pending: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut groups = BTreeMap::new();
        for (index, commit) in commits.iter().enumerate() {
            let Some(entry) = commit.reflog() else {
                continue;
            };
            let reference = entry.reference.as_str();
            match rebase_event(&entry.action) {
                Some(RebaseEvent::End) => {
                    pending.insert(reference, vec![index]);
                }
                Some(RebaseEvent::Start) => {
                    if let Some(mut rows) = pending.remove(reference) {
                        rows.push(index);
                        insert_group(&mut groups, Kind::Rebase, rows);
                    }
                }
                Some(RebaseEvent::Step) => {
                    if let Some(rows) = pending.get_mut(reference) {
                        rows.push(index);
                    }
                }
                // A checkout or unrecognized action makes the bounds
                // ambiguous. Never hide it as part of a neighboring rebase.
                _ => {
                    pending.remove(reference);
                }
            }
        }
        // Rebase members belong exclusively to their operation, including
        // when its fold is expanded. Never create nested amend folds in it.
        let mut in_rebase = vec![false; commits.len()];
        for group in groups.values() {
            for &row in &group.rows {
                in_rebase[row] = true;
            }
        }
        // Also leave amendments in a rebase Git still has in progress alone.
        // HEAD's newest entries belong to it, back to its start, whatever
        // their actions, and all of them when a count limit omits the start.
        // Tools can name the rebase with GIT_REFLOG_ACTION, but Git still
        // marks its start, e.g. "autofix (start)".
        for (index, commit) in commits.iter().enumerate() {
            let Some(entry) = commit.reflog() else {
                continue;
            };
            if !entry.rebasing {
                continue;
            }
            if matches!(rebase_event(&entry.action), Some(RebaseEvent::End)) {
                break;
            }
            in_rebase[index] = true;
            let started = entry
                .action
                .split_once(": ")
                .is_some_and(|(stage, _)| stage.ends_with(" (start)"));
            if started {
                break;
            }
        }
        let mut pending: HashMap<&str, Vec<usize>> = HashMap::new();
        for (index, commit) in commits.iter().enumerate() {
            let Some(entry) = commit.reflog() else {
                continue;
            };
            let reference = entry.reference.as_str();
            let event = (!in_rebase[index])
                .then(|| commit_event(&entry.action))
                .flatten();
            match event {
                Some(CommitEvent::Amend) => {
                    pending.entry(reference).or_default().push(index);
                }
                _ => {
                    if let Some(mut rows) = pending.remove(reference) {
                        if matches!(event, Some(CommitEvent::Original)) {
                            rows.push(index);
                        }
                        insert_group(&mut groups, Kind::Amend, rows);
                    }
                }
            }
        }
        // A count limit or reflog expiry can omit the original commit.
        for rows in pending.into_values() {
            insert_group(&mut groups, Kind::Amend, rows);
        }
        let chains = rebase_chains(commits, &groups, are_ancestors);
        let repeated = next_on_ref(commits)
            .into_iter()
            .enumerate()
            .map(|(row, older)| older.filter(|&older| commits[row].hash == commits[older].hash))
            .collect();
        // Repeat folds may wrap an operation's header, but never split its
        // internal steps into a separate visit group.
        let mut in_operation = in_rebase.clone();
        for group in groups.values() {
            for &row in &group.rows[1..] {
                in_operation[row] = true;
            }
        }
        let mut pending: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut visits = BTreeMap::new();
        let finish = |rows: Vec<usize>, visits: &mut BTreeMap<usize, Visits>| {
            if rows.len() > 1 {
                let header = rows
                    .iter()
                    .copied()
                    .find(|&row| {
                        commits[row]
                            .reflog()
                            .is_some_and(|entry| commit_event(&entry.action).is_some())
                    })
                    .unwrap_or(rows[0]);
                visits.insert(
                    header,
                    Visits {
                        entries: rows,
                        expanded: false,
                    },
                );
            }
        };
        for (row, commit) in commits.iter().enumerate() {
            let Some(entry) = commit.reflog() else {
                continue;
            };
            let reference = entry.reference.as_str();
            let stage = entry
                .action
                .split_once(": ")
                .map_or(entry.action.as_str(), |(stage, _)| stage);
            if in_operation[row] || rebase_stage(stage).is_some() || stage == "rebase" {
                if let Some(rows) = pending.remove(reference) {
                    finish(rows, &mut visits);
                }
                continue;
            }
            let rows = pending.entry(reference).or_default();
            if rows
                .last()
                .is_some_and(|&previous| commits[previous].hash != commit.hash)
            {
                finish(std::mem::take(rows), &mut visits);
            }
            rows.push(row);
        }
        for rows in pending.into_values() {
            finish(rows, &mut visits);
        }
        let mut group_of = vec![None; commits.len()];
        for (&header, group) in &groups {
            for &row in &group.rows {
                group_of[row] = Some(header);
            }
        }
        let mut visit_of = vec![None; commits.len()];
        for (&header, visits) in &visits {
            for &row in &visits.entries {
                visit_of[row] = Some(header);
            }
        }
        Self {
            groups,
            chains: chains
                .into_iter()
                .map(|chain| (chain.headers[0], chain))
                .collect(),
            visits,
            group_of,
            visit_of,
            repeated,
        }
    }

    // Both lists start with the very same streamed events. A group cut
    // short by the preview may acquire older members in the full history.
    pub(super) fn inherit_expanded(&mut self, previous: &Self, visible: &[bool]) -> bool {
        let mut changed = false;
        for (&row, _) in previous.groups.iter().filter(|(_, g)| g.expanded) {
            if let Some(group) = self.groups.get_mut(&row) {
                group.expanded = true;
                if visible[row] {
                    self.reveal(row);
                }
                changed = true;
            }
        }
        for (&row, _) in previous.chains.iter().filter(|(_, c)| c.expanded) {
            // Previously separate chains may now share a newer header.
            if let Some(chain) = self.chains.values_mut().find(|c| c.headers.contains(&row)) {
                chain.expanded = true;
                changed = true;
            }
        }
        for visits in previous.visits.values().filter(|v| v.expanded) {
            if let Some(header) = self.visit(visits.entries[0]) {
                self.visits.get_mut(&header).unwrap().expanded = true;
                changed = true;
            }
        }
        changed
    }

    pub(super) fn layout(&self, commits: &[Commit]) -> Layout {
        let rows = commits.len();
        let mut layout = Layout {
            visible: vec![true; rows],
            owners: vec![None; rows],
            folds: vec![Fold::None; rows],
            ..Layout::default()
        };
        for group in self.groups.values() {
            let header = group.rows[0];
            layout.folds[header] = if group.expanded {
                Fold::Foldable
            } else {
                for &row in &group.rows[1..] {
                    layout.visible[row] = false;
                    layout.owners[row] = Some(header);
                }
                Fold::Folded(group.rows.len() - 1)
            };
        }
        // Apply outer folds last: every hidden row must point directly to
        // its visible owner, including the steps of folded child rebases.
        for chain in self.chains.values().filter(|chain| !chain.expanded) {
            let header = chain.headers[0];
            let mut hidden = 0;
            for child in &chain.headers {
                for &row in &self.groups[child].rows {
                    if row != header {
                        layout.visible[row] = false;
                        layout.owners[row] = Some(header);
                        hidden += 1;
                    }
                }
            }
            layout.folds[header] = Fold::Folded(hidden);
        }
        for (&header, visits) in &self.visits {
            if visits.expanded {
                layout.folds[header] = Fold::Foldable;
            } else {
                let mut hidden = 0;
                for row in visits.rows(&self.groups).filter(|&row| row != header) {
                    layout.visible[row] = false;
                    layout.owners[row] = Some(header);
                    hidden += 1;
                }
                layout.folds[header] = Fold::Folded(hidden);
            }
        }
        let mut repeated = self.repeated.clone();
        for group in self
            .groups
            .values()
            .filter(|group| group.kind == Kind::Rebase)
        {
            let header = group.rows[0];
            // A collapsed operation represents its resulting commit. Once
            // expanded, its repeated finish/start events use bullets too.
            if matches!(layout.folds[header], Fold::Folded(_)) {
                repeated[header] = None;
            }
        }
        for (&header, visits) in &self.visits {
            // A collapsed visit represents its oldest entry, which repeats a
            // shown visit only if that one does.
            if matches!(layout.folds[header], Fold::Folded(_)) {
                repeated[header] = repeated[*visits.entries.last().unwrap()];
            }
        }
        layout.graphs = super::Drawing::Reflog(std::sync::Arc::new(
            super::reflog_graph::Graph::new(commits, &layout, &repeated),
        ));
        layout
    }

    pub(super) fn contains(&self, index: usize) -> bool {
        self.group(index).is_some() || self.visit(index).is_some()
    }

    fn group(&self, index: usize) -> Option<usize> {
        self.group_of.get(index).copied().flatten()
    }

    fn visit(&self, index: usize) -> Option<usize> {
        self.visit_of.get(index).copied().flatten()
    }

    pub(super) fn toggle(&mut self, index: usize) {
        // A group's header toggles its visits only when it represents them.
        let header = if self.groups.contains_key(&index) {
            Some(index).filter(|index| self.visits.contains_key(index))
        } else {
            self.visit(index)
        };
        if let Some(header) = header {
            let visits = self.visits.get_mut(&header).unwrap();
            // A producing entry can represent visits above and versions below.
            // Cycle both levels at their shared header, as for rebase chains.
            if index == header {
                if !visits.expanded {
                    visits.expanded = true;
                } else if let Some(group) = self.groups.get_mut(&index).filter(|g| !g.expanded) {
                    group.expanded = true;
                } else {
                    visits.expanded = false;
                    if let Some(group) = self.groups.get_mut(&index) {
                        group.expanded = false;
                    }
                }
            } else {
                visits.expanded = !visits.expanded;
            }
            return;
        }
        if let Some(chain) = self.chains.get_mut(&index) {
            let latest = self.groups.get_mut(&index).unwrap();
            // Parent and newest child share a header. Cycle through both
            // levels without adding a navigation key or a synthetic commit.
            if !chain.expanded {
                chain.expanded = true;
            } else if !latest.expanded {
                latest.expanded = true;
            } else {
                latest.expanded = false;
                chain.expanded = false;
            }
            return;
        }
        if let Some(header) = self.group(index) {
            let group = self.groups.get_mut(&header).unwrap();
            group.expanded = !group.expanded;
        }
    }

    pub(super) fn reveal(&mut self, index: usize) {
        let group = self.group(index);
        // Visits list a group by its header, standing for all its rows.
        for header in [self.visit(index), group.and_then(|group| self.visit(group))]
            .into_iter()
            .flatten()
            .filter(|&header| header != index)
        {
            self.visits.get_mut(&header).unwrap().expanded = true;
        }
        let Some(group) = group else {
            return;
        };
        for (&header, chain) in &mut self.chains {
            if index != header && chain.headers.contains(&group) {
                chain.expanded = true;
            }
        }
        if index != group {
            self.groups.get_mut(&group).unwrap().expanded = true;
        }
    }

    /// What folding does next at the head of an expanded chain.
    pub(super) fn next_fold(&self, index: usize) -> Option<&'static str> {
        self.chains.get(&index).filter(|chain| chain.expanded)?;
        Some(if self.groups[&index].expanded {
            "fold chain"
        } else {
            "latest steps"
        })
    }

    pub(super) fn label(&self, index: usize) -> String {
        if let Some(visits) = self.visits.get(&index) {
            let mut label = self.group_label(index);
            for (direction, count) in [
                (
                    "later",
                    visits.entries.iter().filter(|&&row| row < index).count(),
                ),
                (
                    "earlier",
                    visits.entries.iter().filter(|&&row| row > index).count(),
                ),
            ] {
                if count > 0 {
                    label.push_str(&format!(
                        " · {count} {direction} visit{}",
                        if count == 1 { "" } else { "s" }
                    ));
                }
            }
            return label;
        }
        if let Some(chain) = self.chains.get(&index) {
            return format!(" · {} rebases", chain.headers.len());
        }
        self.group_label(index)
    }

    pub(super) fn expanded_marker(&self, index: usize) -> &'static str {
        let Some(visits) = self.visits.get(&index) else {
            return "▼";
        };
        let mut above = false;
        let mut below = false;
        for &row in &visits.entries {
            above |= row < index;
            below |= row > index;
        }
        if let Some(group) = self.groups.get(&index).filter(|group| group.expanded) {
            for &row in &group.rows {
                above |= row < index;
                below |= row > index;
            }
        }
        match (above, below) {
            (true, true) => "↕",
            (true, false) => "▲",
            _ => "▼",
        }
    }

    fn group_label(&self, index: usize) -> String {
        let Some(group) = self.groups.get(&index).filter(|group| !group.expanded) else {
            return String::new();
        };
        let count = group.rows.len() - 1;
        let noun = match group.kind {
            Kind::Rebase => "rebase step",
            Kind::Amend => "earlier version",
        };
        format!(" · {count} {noun}{}", if count == 1 { "" } else { "s" })
    }
}

pub(super) fn next_on_ref(commits: &[Commit]) -> Vec<Option<usize>> {
    let mut result = vec![None; commits.len()];
    let mut next = HashMap::new();
    for (row, commit) in commits.iter().enumerate().rev() {
        if let Some(entry) = commit.reflog() {
            result[row] = next.insert(entry.reference.as_str(), row);
        }
    }
    result
}

/// Match only complete, successful operations adjacent on the same ref.
/// Other refs may interleave in --all without becoming part of the fold.
///
/// `are_ancestors` answers, for each pair of targets, whether the first is
/// an ancestor of the second, for targets not already linked by a parent edge.
fn rebase_chains(
    commits: &[Commit],
    groups: &BTreeMap<usize, Group>,
    are_ancestors: impl FnOnce(&[(&str, &str)]) -> Vec<bool>,
) -> Vec<Chain> {
    let next_on_ref = next_on_ref(commits);
    let branch = |header: usize| {
        let entry = commits[header].reflog()?;
        let (action, body) = entry.action.split_once(": ")?;
        (rebase_stage(action) == Some("finish"))
            .then(|| body.strip_prefix("returning to refs/heads/"))
            .flatten()
    };
    // Each rebase may continue the previous one on its ref: the same branch,
    // rebased onto a target that advanced.
    let mut older_by_header = HashMap::new();
    let mut links = Vec::new();
    let mut targets = Vec::new();
    for (&header, newer) in groups {
        if newer.kind != Kind::Rebase {
            continue;
        }
        let Some(branch_name) = branch(header) else {
            continue;
        };
        let Some(older_header) = next_on_ref[*newer.rows.last().unwrap()] else {
            continue;
        };
        let Some(older) = groups.get(&older_header).filter(|g| g.kind == Kind::Rebase) else {
            continue;
        };
        if branch(older_header) != Some(branch_name) {
            continue;
        }
        // Start entries pin the targets, even when Git recorded a mutable
        // branch name in the action. Equality is not forward progress.
        let old = commits[*older.rows.last().unwrap()].hash.as_str();
        let new = &commits[*newer.rows.last().unwrap()];
        if new.parents.iter().any(|parent| parent == old) {
            older_by_header.insert(header, older_header);
        } else if old != new.hash {
            links.push((header, older_header));
            targets.push((old, new.hash.as_str()));
        }
    }
    let advanced = are_ancestors(&targets);
    older_by_header.extend(
        links
            .into_iter()
            .zip(advanced)
            .filter_map(|(link, advanced)| advanced.then_some(link)),
    );
    let mut chains = Vec::new();
    let mut included = std::collections::HashSet::new();
    for &header in groups.keys() {
        if included.contains(&header) {
            continue;
        }
        let mut headers = vec![header];
        while let Some(&older_header) = older_by_header.get(headers.last().unwrap()) {
            headers.push(older_header);
            included.insert(older_header);
        }
        if headers.len() > 1 {
            chains.push(Chain {
                headers,
                expanded: false,
            });
        }
    }
    chains
}

fn insert_group(groups: &mut BTreeMap<usize, Group>, kind: Kind, rows: Vec<usize>) {
    if rows.len() > 1 {
        groups.insert(
            rows[0],
            Group {
                kind,
                rows,
                expanded: false,
            },
        );
    }
}

enum CommitEvent {
    Amend,
    Original,
}

fn commit_event(action: &str) -> Option<CommitEvent> {
    match action.split_once(": ")?.0 {
        "commit (amend)" => Some(CommitEvent::Amend),
        "commit"
        | "commit (initial)"
        | "commit (cherry-pick)"
        | "commit (merge)"
        | "cherry-pick"
        | "revert" => Some(CommitEvent::Original),
        // "merge <revision>" or "pull [<options>]", either of which can also
        // be a fast-forward. Rebasing pulls have stages, e.g. "pull (pick)".
        action if action.starts_with("merge ") => Some(CommitEvent::Original),
        action
            if matches!(action.split(' ').next(), Some("pull"))
                && rebase_stage(action).is_none() =>
        {
            Some(CommitEvent::Original)
        }
        _ => None,
    }
}

enum RebaseEvent {
    Start,
    End,
    Step,
}

fn rebase_event(action: &str) -> Option<RebaseEvent> {
    // Replaying or editing commits can produce ordinary commit and reset
    // actions, e.g. when splitting a commit. These count as steps only
    // inside a matched start/end sequence.
    if commit_event(action).is_some()
        || action == "rebase: fast-forward"
        || action.starts_with("reset: ")
    {
        return Some(RebaseEvent::Step);
    }
    match rebase_stage(action.split_once(": ")?.0)? {
        "start" => Some(RebaseEvent::Start),
        "finish" | "abort" => Some(RebaseEvent::End),
        "pick" | "reword" | "edit" | "squash" | "fixup" | "continue" | "reset" | "merge"
        | "skip" | "fast-forward" => Some(RebaseEvent::Step),
        _ => None,
    }
}

/// The stage of a rebase action, the part before ": ", e.g. "pick".
pub fn rebase_stage(action: &str) -> Option<&str> {
    // Stages follow the command line, e.g. "rebase -i (pick)" in older Git
    // versions, or "pull -r origin main (pick)". A continued rebase can have
    // more than one parenthesized stage, e.g. (continue) (finish).
    let (command, _) = action.split_once(" (")?;
    if !matches!(command.split(' ').next(), Some("rebase" | "pull")) {
        return None;
    }
    action.rsplit_once(" (")?.1.strip_suffix(')')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::{App, LogAction},
        git::{Annotation, ReflogEntry},
    };

    fn app(events: &[(&str, &str)]) -> App {
        app_during_rebase(events, false)
    }

    fn app_during_rebase(events: &[(&str, &str)], rebasing: bool) -> App {
        App::new(
            events
                .iter()
                .enumerate()
                .map(|(row, (reference, action))| {
                    // Rebase stages deliberately repeat hashes and timestamps.
                    // Give independent commits distinct hashes so they do not
                    // accidentally become same-commit visit folds.
                    let mut commit = crate::log_format::tests::commit();
                    if rebase_stage(action.split_once(": ").map_or(*action, |(stage, _)| stage))
                        .is_none()
                    {
                        commit.hash = format!("{row:040x}");
                    }
                    commit.graph = vec![String::new()];
                    commit.parents.clear();
                    commit.annotation = Some(Annotation::Reflog(ReflogEntry {
                        reference: (*reference).into(),
                        action: (*action).into(),
                        actor: "Test".into(),
                        timestamp: "2026-10-20 12:00:00".into(),
                        occurrence: 0,
                        updated_at: "2026-10-20 12:00:00".into(),
                        show_reference: true,
                        rebasing: rebasing && *reference == "HEAD",
                    }));
                    commit
                })
                .collect::<Vec<_>>(),
        )
    }

    fn shown(app: &App) -> Vec<usize> {
        (0..app.commits.len())
            .filter(|&i| app.log_folds.visible(i))
            .collect()
    }

    #[test]
    fn rebase_chains_stop_at_aborts_branch_changes_and_other_actions() {
        for (newest, between, oldest) in [
            (
                "rebase (abort): returning to refs/heads/topic",
                None,
                "rebase (finish): returning to refs/heads/topic",
            ),
            (
                "rebase (finish): returning to refs/heads/topic",
                None,
                "rebase (abort): returning to refs/heads/topic",
            ),
            (
                "rebase (finish): returning to refs/heads/topic",
                None,
                "rebase (finish): returning to refs/heads/other",
            ),
            (
                "rebase (finish): returning to refs/heads/topic",
                Some("checkout: moving from topic to other"),
                "rebase (finish): returning to refs/heads/topic",
            ),
            (
                "rebase (finish): returning to refs/heads/topic",
                Some("commit: independent change"),
                "rebase (finish): returning to refs/heads/topic",
            ),
            (
                "rebase (finish): returning to refs/heads/topic",
                Some("reset: moving to HEAD~1"),
                "rebase (finish): returning to refs/heads/topic",
            ),
        ] {
            let mut events = vec![
                newest,
                "rebase (pick): latest",
                "rebase (start): checkout main",
            ];
            events.extend(between);
            events.extend([
                oldest,
                "rebase (pick): earlier",
                "rebase (start): checkout main",
            ]);
            let mut app = app(&events
                .iter()
                .map(|event| ("HEAD", *event))
                .collect::<Vec<_>>());
            // Give the two starts distinct targets. Even with proven ancestry,
            // the operation boundaries above must prevent chain formation.
            let last = app.commits.len() - 1;
            app.commits[2].hash = "a".repeat(40);
            app.commits[last].hash = "b".repeat(40);
            let groups = &app.log_folds.reflog.as_ref().unwrap().groups;
            assert!(
                rebase_chains(&app.commits, groups, |pairs| vec![true; pairs.len()]).is_empty(),
                "{events:?}"
            );
        }
    }

    #[test]
    fn rebase_folds_preserve_other_refs_and_independent_repeated_events() {
        let mut app = app(&[
            ("HEAD", "rebase (finish): returning to refs/heads/topic"),
            ("topic", "rebase (finish): refs/heads/topic onto abcdef0"),
            ("HEAD", "rebase (pick): first change"),
            ("other", "commit: unrelated"),
            ("HEAD", "rebase (start): checkout main"),
            ("HEAD", "checkout: moving from main to topic"),
            ("HEAD", "rebase -i (finish): returning to refs/heads/topic"),
            ("HEAD", "rebase -i (squash): older change"),
            ("HEAD", "rebase -i (start): checkout main"),
            ("HEAD", "commit: recovery point"),
        ]);
        assert_eq!(shown(&app), [0, 1, 3, 5, 6, 9]);
        assert_eq!(app.log_folds.marker(0), Some("▶"));
        assert_eq!(app.log_folds.label(0), " · 2 rebase steps");

        app.move_by(1, 1);
        assert_eq!(app.selected, 1);
        app.move_by(1, 1);
        assert_eq!(app.selected, 3);
        app.selected = 0;
        app.apply_log_action(LogAction::Fold);
        assert_eq!(shown(&app), [0, 1, 2, 3, 4, 5, 6, 9]);
        assert_eq!(app.log_folds.marker(0), Some("▼"));
        // Folding from an intermediate step returns to the finish entry.
        app.selected = 2;
        app.apply_log_action(LogAction::Fold);
        assert_eq!(app.selected, 0);
        assert_eq!(shown(&app), [0, 1, 3, 5, 6, 9]);

        app.search = Some("first change".into());
        app.next_match(false);
        assert_eq!(app.selected, 2);
        assert!(app.log_folds.visible(2));
        assert_eq!(app.log_folds.marker(0), Some("▼"));
        assert_eq!(app.log_folds.marker(6), Some("▶"));
        app.search = Some("older change".into());
        app.next_match(false);
        assert_eq!(app.selected, 7);
        assert!(app.log_folds.visible(7));
    }

    #[test]
    fn rebases_include_amended_commits_and_plain_fast_forward_events() {
        let events = [
            "rebase (finish): returning to refs/heads/fix/359-beat-synced-release-lag",
            "commit (amend): fix #359: tempo change in the current block",
            "rebase (pick): fix #359: tempo change from the next block",
            "commit (amend): test #359(failing): tempo change in the current block",
            "rebase (pick): test #359(failing): tempo change from the next block",
            "rebase (pick): refactor(test): group release parameters",
            "rebase (pick): refactor(test): extract processor setup",
            "commit (amend): fix: beats change without the UI timer",
            "rebase (pick): fix: beats change from the next block",
            "commit (amend): test #359(failing): beats change without the UI timer",
            "rebase (pick): test #359(failing): beats change from the next block",
            "commit (amend): fix: Recovery beats change without the UI timer",
            "rebase (pick): fix: Recovery beats change from the next block",
            "commit (amend): test #359(failing): Recovery beats change",
            "rebase: fast-forward",
            "rebase: fast-forward",
            "rebase (start): checkout origin/powair-v2-vibe",
            "commit (amend): standalone amendment before the rebase",
        ];
        let mut app = app(&events.iter().map(|e| ("HEAD", *e)).collect::<Vec<_>>());
        assert_eq!(shown(&app), [0, 17]);
        assert_eq!(app.log_folds.label(0), " · 16 rebase steps");
        app.search = Some("commit (amend): fix #359:".into());
        app.next_match(false);
        assert_eq!(app.selected, 1);
        assert_eq!(shown(&app).len(), events.len());
        app.apply_log_action(LogAction::Fold);
        assert_eq!(app.selected, 0);
        assert_eq!(shown(&app), [0, 17]);
        app.selected = 17;
        app.apply_log_action(LogAction::Fold);
        assert_eq!(shown(&app), [0, 17]);
        assert_eq!(app.log_folds.marker(17), None);
    }

    #[test]
    fn rebases_include_cherry_pick_commits_and_continued_steps() {
        let events = [
            "rebase (finish): returning to refs/heads/autocomp-make-up-store",
            "rebase (pick): refactor(test): count make-up gain writes with HostProbe",
            "rebase (pick): refactor(test): move HostProbe to the shared test helpers",
            "commit (cherry-pick): refactor(test): extract the make-up gain gesture probe",
            "rebase (pick): refactor(test): move the gesture probe to class scope",
            "rebase (continue): test(failing): a host change keeps the compensation",
            "rebase (continue): test: switching Auto on recomputes the compensation",
            "rebase (pick): refactor(test): extract recomputeThenPlayOn",
            "rebase (continue): test(failing): a UI change recomputes the compensation",
            "rebase (start): checkout origin/powair-v2-vibe",
            "commit (cherry-pick): standalone cherry-pick before the rebase",
        ];
        let mut app = app(&events.iter().map(|e| ("HEAD", *e)).collect::<Vec<_>>());
        assert_eq!(shown(&app), [0, 10]);
        assert_eq!(app.log_folds.label(0), " · 9 rebase steps");
        app.search = Some("commit (cherry-pick): refactor(test):".into());
        app.next_match(false);
        assert_eq!(app.selected, 3);
        assert_eq!(shown(&app).len(), events.len());
        app.apply_log_action(LogAction::Fold);
        assert_eq!(app.selected, 0);
        assert_eq!(shown(&app), [0, 10]);
        assert_eq!(app.log_folds.marker(10), None);
    }

    #[test]
    fn rebases_include_resets_that_split_commits() {
        let app = app(&[
            ("HEAD", "rebase (finish): returning to refs/heads/main"),
            ("HEAD", "commit: second half"),
            ("HEAD", "commit: first half"),
            ("HEAD", "reset: moving to HEAD^"),
            ("HEAD", "rebase: fast-forward"),
            ("HEAD", "rebase (start): checkout HEAD~2"),
            ("HEAD", "commit: before the rebase"),
        ]);
        assert_eq!(shown(&app), [0, 6]);
        assert_eq!(app.log_folds.label(0), " · 5 rebase steps");
    }

    #[test]
    fn pull_rebases_fold_like_rebases() {
        let app = app(&[
            (
                "HEAD",
                "pull -r origin main -q (finish): returning to refs/heads/main",
            ),
            ("HEAD", "pull -r origin main -q (pick): local change"),
            (
                "HEAD",
                "pull -r origin main -q (start): checkout 3d9b31fc2f44",
            ),
            (
                "HEAD",
                "pull --rebase=interactive (finish): returning to refs/heads/main",
            ),
            (
                "HEAD",
                "pull --rebase=interactive (start): checkout 3d9b31fc2f44",
            ),
            ("HEAD", "commit: before the pulls"),
        ]);
        assert_eq!(shown(&app), [0, 3, 5]);
        assert_eq!(app.log_folds.label(0), " · 2 rebase steps");
        assert_eq!(app.log_folds.label(3), " · 1 rebase step");
    }

    #[test]
    fn amend_chains_keep_refs_and_intervening_actions_separate() {
        let mut app = app(&[
            ("HEAD", "commit (amend): newest version"),
            ("topic", "commit (amend): other ref's newest version"),
            ("HEAD", "commit (amend): intermediate version"),
            ("topic", "commit (initial): other ref's original"),
            ("HEAD", "commit: original version"),
            ("HEAD", "commit: previous commit stays visible"),
            ("HEAD", "commit (amend): amendment after checkout"),
            ("HEAD", "checkout: moving from topic to main"),
            ("HEAD", "commit: before checkout"),
            ("HEAD", "commit (amend): newest before reset"),
            ("HEAD", "commit (amend): oldest before reset"),
            ("HEAD", "reset: moving to HEAD~1"),
            ("HEAD", "commit: before reset"),
            ("HEAD", "commit (amend): lone truncated amendment"),
        ]);
        assert_eq!(shown(&app), [0, 1, 5, 6, 7, 8, 9, 11, 12, 13]);
        assert_eq!(app.log_folds.label(0), " · 2 earlier versions");
        assert_eq!(app.log_folds.label(1), " · 1 earlier version");
        assert_eq!(app.log_folds.label(9), " · 1 earlier version");
        assert_eq!(app.log_folds.marker(6), None);
        assert_eq!(app.log_folds.marker(13), None);
        app.move_by(1, 1);
        app.move_by(1, 1);
        assert_eq!(app.selected, 5);
        app.search = Some("commit: original version".into());
        app.next_match(false);
        assert_eq!(app.selected, 4);
        assert!(app.log_folds.visible(2));
        assert!(app.log_folds.visible(4));
        assert!(!app.log_folds.visible(3));
        assert_eq!(app.log_folds.label(0), "");
        app.apply_log_action(LogAction::Fold);
        assert_eq!(app.selected, 0);
        assert_eq!(shown(&app), [0, 1, 5, 6, 7, 8, 9, 11, 12, 13]);
    }

    #[test]
    fn amend_chains_include_cherry_picked_reverted_and_merged_originals() {
        let app = app(&[
            ("HEAD", "commit (amend): amended cherry-pick"),
            ("HEAD", "cherry-pick: picked"),
            ("HEAD", "commit (amend): amended revert"),
            ("HEAD", "revert: Revert \"picked\""),
            ("HEAD", "commit (amend): amended merge"),
            ("HEAD", "merge side: Merge made by the 'ort' strategy."),
            ("HEAD", "commit (amend): amended pull"),
            (
                "HEAD",
                "pull origin main: Merge made by the 'ort' strategy.",
            ),
            ("HEAD", "commit (amend): amended fast-forward pull"),
            ("HEAD", "pull: Fast-forward"),
        ]);
        assert_eq!(shown(&app), [0, 2, 4, 6, 8]);
        for row in [0, 2, 4, 6, 8] {
            assert_eq!(app.log_folds.label(row), " · 1 earlier version");
        }
    }

    #[test]
    fn truncated_amend_chains_fold_only_the_available_versions() {
        let mut app = app(&[
            ("HEAD", "commit (amend): newest"),
            ("HEAD", "commit (amend): oldest available"),
        ]);
        assert_eq!(shown(&app), [0]);
        assert_eq!(app.log_folds.label(0), " · 1 earlier version");
        app.apply_log_action(LogAction::Fold);
        assert_eq!(shown(&app), [0, 1]);
    }

    #[test]
    fn amendments_inside_rebases_have_no_separate_folds() {
        let mut app = app(&[
            ("HEAD", "rebase (finish): returning to refs/heads/topic"),
            ("HEAD", "commit (amend): latest edit"),
            ("HEAD", "commit (amend): earlier edit"),
            ("HEAD", "rebase (pick): original"),
            ("HEAD", "rebase (start): checkout main"),
            ("HEAD", "commit: before rebase"),
        ]);
        assert_eq!(shown(&app), [0, 5]);
        app.apply_log_action(LogAction::Fold);
        assert_eq!(shown(&app), [0, 1, 2, 3, 4, 5]);
        assert_eq!(app.log_folds.marker(1), None);
        app.selected = 2;
        app.apply_log_action(LogAction::Fold);
        assert_eq!(app.selected, 0);
        assert_eq!(shown(&app), [0, 5]);
    }

    #[test]
    fn aborted_rebases_fold_at_the_abort_without_hiding_other_operations() {
        let mut app = app(&[
            (
                "HEAD",
                "rebase (abort): returning to refs/heads/autocomp-make-up-store",
            ),
            (
                "HEAD",
                "rebase (pick): refactor: loadInternalParameters takes the state as const",
            ),
            ("other", "commit: unrelated ref update"),
            ("HEAD", "commit (amend): abandoned edit"),
            ("HEAD", "commit (amend): abandoned earlier edit"),
            ("HEAD", "rebase (start): checkout powair-v2-vibe"),
            ("HEAD", "commit: before the aborted rebase"),
            ("HEAD", "rebase (finish): returning to refs/heads/topic"),
            ("HEAD", "rebase (pick): earlier successful rebase"),
            ("HEAD", "rebase (start): checkout main"),
            ("HEAD", "commit: before the successful rebase"),
        ]);
        assert_eq!(shown(&app), [0, 2, 6, 7, 10]);
        assert_eq!(app.log_folds.marker(0), Some("▶"));
        assert_eq!(app.log_folds.label(0), " · 4 rebase steps");
        app.apply_log_action(LogAction::Fold);
        assert_eq!(shown(&app), [0, 1, 2, 3, 4, 5, 6, 7, 10]);
        assert_eq!(app.log_folds.marker(3), None);
        app.selected = 4;
        app.apply_log_action(LogAction::Fold);
        assert_eq!(app.selected, 0);
        assert_eq!(shown(&app), [0, 2, 6, 7, 10]);
        app.search = Some("loadInternalParameters".into());
        app.next_match(false);
        assert_eq!(app.selected, 1);
        assert!(app.log_folds.visible(1));
        assert_eq!(app.log_folds.marker(7), Some("▶"));
    }

    #[test]
    fn incomplete_or_interrupted_rebases_stay_expanded() {
        for events in [
            vec!["rebase (pick): ongoing", "rebase (start): checkout main"],
            vec!["commit (amend): ongoing", "rebase (start): checkout main"],
            vec![
                "commit (amend): newest ongoing edit",
                "commit (amend): previous ongoing edit",
                "rebase (start): checkout main",
            ],
            // A count limit can omit the start of the ongoing rebase.
            vec![
                "commit (amend): newest ongoing edit",
                "commit (amend): previous ongoing edit",
            ],
            vec![
                "reset: moving to HEAD",
                "commit (amend): newest ongoing edit",
                "commit (amend): previous ongoing edit",
                "rebase (start): checkout main",
            ],
            vec![
                "commit (cherry-pick): ongoing",
                "rebase (start): checkout main",
            ],
            vec![
                "rebase (finish): returning to refs/heads/topic",
                "commit (amend): truncated",
                "rebase: fast-forward",
            ],
            vec![
                "rebase (finish): returning to refs/heads/topic",
                "rebase (pick): truncated",
            ],
            vec![
                "rebase (abort): returning to refs/heads/topic",
                "rebase (pick): abandoned",
            ],
            vec![
                "rebase (abort): returning to refs/heads/topic",
                "checkout: moving from main to topic",
                "rebase (start): checkout main",
            ],
            vec![
                "rebase (finish): returning to refs/heads/topic",
                "checkout: moving from main to topic",
                "rebase (start): checkout main",
            ],
            vec![
                "rebase (finish): returning to refs/heads/topic",
                "rebase (unknown): unexpected",
                "rebase (start): checkout main",
            ],
        ] {
            let events: Vec<_> = events.iter().map(|e| ("HEAD", *e)).collect();
            let mut app = app_during_rebase(&events, true);
            assert_eq!(shown(&app).len(), events.len(), "{events:?}");
            app.apply_log_action(LogAction::Fold);
            assert_eq!(shown(&app).len(), events.len(), "{events:?}");
            assert!(app.status.is_none());
            assert_eq!(app.log_folds.marker(0), None);
        }
        let app = app(&[
            ("topic", "rebase (finish): returning to refs/heads/topic"),
            ("HEAD", "rebase (start): checkout main"),
        ]);
        assert_eq!(shown(&app), [0, 1]);
    }

    #[test]
    fn ongoing_rebases_started_by_other_tools_leave_older_amendments_folded() {
        // Tools can name their rebases with GIT_REFLOG_ACTION.
        let app = app_during_rebase(
            &[
                ("HEAD", "commit (amend): newest ongoing edit"),
                ("HEAD", "commit (amend): previous ongoing edit"),
                ("HEAD", "autofix (start): checkout main"),
                ("HEAD", "commit (amend): before the rebase"),
                ("HEAD", "commit: original before the rebase"),
            ],
            true,
        );
        assert_eq!(shown(&app), [0, 1, 2, 3]);
        assert_eq!(app.log_folds.label(3), " · 1 earlier version");
    }
}
