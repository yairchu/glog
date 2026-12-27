//! What can be done with the row selected in Log, Branches, Range-diff, Files, or Show. Key handling, key
//! help, and the menu of a row's actions all read these definitions.
use crate::{
    app::{App, History, LogAction, LogLink, Mode},
    branches::Branch,
    git, grep,
};
use crossterm::event::KeyCode;
use ratatui::layout::{Position, Rect};

pub(crate) struct Action {
    pub key: KeyCode,
    /// Its menu entry, if it applies to the row.
    label: fn(&Item) -> Option<String>,
    /// Its key help, if it applies, given whether the view shows a stash.
    pub help: fn(stash: bool) -> Option<&'static str>,
    pub run: fn(&mut App),
}

impl Action {
    pub fn key_label(&self) -> String {
        match self.key {
            // Shown as Return on macOS otherwise, unlike elsewhere in glog.
            KeyCode::Enter => "Enter".into(),
            key => key.to_string(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Folder,
    /// A submodule's own entry, or a row outside any file.
    Other,
}

/// The selected row, as far as its actions depend on it.
#[derive(Clone, Debug)]
pub(crate) struct Item {
    /// Names the row in the menu, and tells whether it is still selected.
    pub title: String,
    pub kind: Kind,
    /// What folding does to the row, if anything.
    pub fold: Option<&'static str>,
    /// The file category, extension, or commit type that hiding acts on.
    pub category: Option<String>,
    pub link: bool,
    /// Whether the selected line is in a committed file.
    pub committed: bool,
    pub blamable: bool,
    pub history: bool,
    pub github: bool,
    /// The branches whose own commits leave the Log's history here.
    pub forks: Vec<git::Fork>,
    /// The commit a fixup is for, with its hash.
    pub fixup: Option<(LogLink, String)>,
    /// Whether the row is of a commit, whose hash can be copied.
    pub commit: bool,
    /// The branch the row's keys act on, in Branches.
    pub branch: Option<String>,
    pub pull_request: bool,
    /// Branches here that diverged from where they are pushed, the one that
    /// comparing acts on first.
    pub diverged: Vec<Branch>,
    /// The old version of a commit in Range-diff that also has a new one.
    pub old_version: Option<String>,
    /// Other text to copy, each with what it is.
    pub texts: Vec<(String, String)>,
}

impl Item {
    pub fn new(title: String, kind: Kind) -> Self {
        Self {
            title,
            kind,
            fold: None,
            category: None,
            link: false,
            committed: false,
            blamable: false,
            history: false,
            github: false,
            forks: Vec::new(),
            fixup: None,
            commit: false,
            branch: None,
            pull_request: false,
            diverged: Vec::new(),
            old_version: None,
            texts: Vec::new(),
        }
    }

    pub fn file(&self) -> bool {
        self.kind == Kind::File
    }

    fn fold_label(&self) -> Option<String> {
        self.fold.map(str::to_owned)
    }

    fn hide_label(&self) -> Option<String> {
        Some(format!("Hide {}", self.category.as_ref()?))
    }

    fn copy_label(&self) -> Option<String> {
        match &self.branch {
            Some(branch) => Some(format!("Copy {branch}")),
            None => self.commit.then(|| "Copy hash".into()),
        }
    }

    fn selected(app: &mut App) -> Option<Self> {
        match app.mode {
            Mode::Show => app.show_item(),
            Mode::Grep => app.grep_view.as_ref()?.item(),
            Mode::Log if app.history == History::Branches => app.branch_item(),
            Mode::Log => app.log_item(),
            Mode::RangeDiff => app.range_diff_item(),
            _ => None,
        }
    }
}

#[derive(Clone)]
enum Run {
    Action(&'static Action),
    /// Open the log of a branch.
    Fork(git::Fork),
    /// Go to the commit the selected fixup is for.
    Fixup,
    /// Compare a branch with where it is pushed.
    RangeDiff(Branch),
    Show(String),
    Copy(String),
    Submenu {
        title: String,
        entries: Vec<Entry>,
    },
}

#[derive(Clone)]
pub(crate) struct Entry {
    pub label: String,
    run: Run,
}

impl Entry {
    /// The key that also does this outside the menu, if any.
    pub fn action(&self) -> Option<&'static Action> {
        match self.run {
            Run::Action(action) => Some(action),
            Run::Fork(_)
            | Run::Fixup
            | Run::RangeDiff(_)
            | Run::Show(_)
            | Run::Copy(_)
            | Run::Submenu { .. } => None,
        }
    }
}

/// The open menu of the selected row's actions.
pub(crate) struct Menu {
    item: Item,
    title: String,
    pub entries: Vec<Entry>,
    pub selected: usize,
    /// Where the row was clicked, to open the menu there.
    pub anchor: Option<Position>,
    /// Where the entries were last drawn, and the first one shown.
    pub drawn: Option<(Rect, usize)>,
    /// The menu this one was opened from.
    parent: Option<Box<Menu>>,
}

impl Menu {
    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn move_by(&mut self, delta: isize) {
        self.selected = self
            .selected
            .saturating_add_signed(delta)
            .min(self.entries.len() - 1);
    }

    /// The entry drawn at a position.
    pub fn entry_at(&self, position: Position) -> Option<Entry> {
        let (area, offset) = self.drawn?;
        let index = offset + usize::from(position.y.checked_sub(area.y)?);
        let entry = self.entries.get(index)?;
        area.contains(position).then(|| entry.clone())
    }

    pub fn selected_entry(&self) -> Option<Entry> {
        self.entries.get(self.selected).cloned()
    }

    /// The entry with this key, here or in a submenu.
    pub fn entry_for(&self, key: KeyCode) -> Option<Entry> {
        fn find(entries: &[Entry], key: KeyCode) -> Option<&Entry> {
            entries.iter().find_map(|entry| match &entry.run {
                Run::Submenu { entries, .. } => find(entries, key),
                _ => entry
                    .action()
                    .is_some_and(|action| action.key == key)
                    .then_some(entry),
            })
        }
        find(&self.entries, key).cloned()
    }

    /// Go back to the menu this one was opened from, if any.
    pub fn back(self) -> Option<Self> {
        self.parent.map(|parent| *parent)
    }
}

/// What can be done with each branch at a commit of Log or leaving there. When
/// there are several, each has a submenu, which also takes over copying its
/// name.
fn branch_entries(item: &mut Item) -> Vec<Entry> {
    struct Group {
        name: String,
        refname: String,
        fork: Option<git::Fork>,
        diverged: Option<Branch>,
    }
    let mut groups: Vec<_> = item
        .forks
        .iter()
        .map(|fork| Group {
            name: fork.name.clone(),
            refname: fork.refname.clone(),
            fork: Some(fork.clone()),
            diverged: None,
        })
        .collect();
    // In Branches, these belong to the action comparing them.
    if item.branch.is_none() {
        for branch in &item.diverged {
            let refname = branch.refname();
            match groups.iter_mut().find(|group| group.refname == refname) {
                Some(group) => group.diverged = Some(branch.clone()),
                None => groups.push(Group {
                    name: branch.name.clone(),
                    refname,
                    fork: None,
                    diverged: Some(branch.clone()),
                }),
            }
        }
    }
    let several = groups.len() > 1;
    let mut entries = Vec::new();
    for group in groups {
        let mut actions = Vec::new();
        if let Some(fork) = group.fork {
            actions.push(Entry {
                label: if several {
                    "Log".into()
                } else {
                    format!("Log of {}", group.name)
                },
                run: Run::Fork(fork),
            });
        }
        if let Some(branch) = group.diverged {
            actions.extend(range_diff_label(&branch).map(|label| Entry {
                label,
                run: Run::RangeDiff(branch),
            }));
        }
        if several {
            item.texts.retain(|(_, text)| *text != group.name);
            actions.push(Entry {
                label: "Copy name".into(),
                run: Run::Copy(group.name.clone()),
            });
            entries.push(Entry {
                label: format!("{}…", group.name),
                run: Run::Submenu {
                    title: group.name,
                    entries: actions,
                },
            });
        } else {
            entries.append(&mut actions);
        }
    }
    entries
}

fn range_diff_label(branch: &Branch) -> Option<String> {
    Some(format!("Range-diff with {}", branch.remote_name()?))
}

/// Open the menu of the selected row's actions, if it has any.
pub(crate) fn open_menu(app: &mut App, anchor: Option<Position>) {
    app.cancel_editor_diagnosis();
    app.cancel_message_link();
    let Some(mut item) = Item::selected(app) else {
        return;
    };
    if app.mode == Mode::Log && app.history == History::Log {
        item.diverged = app.log_diverged();
    }
    let mut entries: Vec<_> = of(app)
        .iter()
        .filter_map(|action| {
            Some(Entry {
                label: (action.label)(&item)?,
                run: Run::Action(action),
            })
        })
        .collect();
    // The key compares only one of the branches sharing a commit.
    if let Some(position) = entries.iter().position(|entry| {
        entry
            .action()
            .is_some_and(|action| action.key == RANGE_DIFF)
    }) {
        let others = item.diverged.iter().skip(1).filter_map(|branch| {
            Some(Entry {
                label: range_diff_label(branch)?,
                run: Run::RangeDiff(branch.clone()),
            })
        });
        entries.splice(position + 1..position + 1, others);
    }
    // Below what Enter does, as these have no keys of their own.
    let links = branch_entries(&mut item);
    let links = links
        .into_iter()
        .chain(item.fixup.iter().map(|(_, hash)| Entry {
            label: format!("Go to target {hash}"),
            run: Run::Fixup,
        }));
    let links = links.chain(item.old_version.iter().map(|hash| Entry {
        label: "Show old version".into(),
        run: Run::Show(hash.clone()),
    }));
    let position = entries.len().min(1);
    entries.splice(position..position, links);
    // Keep the menu short by gathering what can be copied, if there is a
    // choice.
    let (mut copies, mut entries): (Vec<_>, Vec<_>) = entries
        .into_iter()
        .partition(|entry| entry.action().is_some_and(|action| action.key == COPY));
    copies.extend(item.texts.iter().map(|(name, text)| Entry {
        label: format!("Copy {name}"),
        run: Run::Copy(text.clone()),
    }));
    if copies.len() > 1 {
        entries.push(Entry {
            label: "Copy…".into(),
            run: Run::Submenu {
                title: item.title.clone(),
                entries: copies,
            },
        });
    } else {
        entries.append(&mut copies);
    }
    if entries.is_empty() {
        app.status = Some("Nothing to do with this row; press h for all keys".into());
        return;
    }
    app.item_menu = Some(Menu {
        title: item.title.clone(),
        item,
        entries,
        selected: 0,
        anchor,
        drawn: None,
        parent: None,
    });
}

/// Close the menu and run one of its entries, or open its submenu.
pub(crate) fn choose(app: &mut App, entry: Entry) {
    let Some(menu) = app.item_menu.take() else {
        return;
    };
    // Watching may have replaced the row while the menu was open.
    let current = Item::selected(app).filter(|item| item.title == menu.item.title);
    let Some(current) = current else {
        app.status = Some(format!("{} is no longer selected", menu.item.title));
        return;
    };
    match entry.run {
        Run::Action(action) => (action.run)(app),
        Run::Fork(fork) => app.open_fork(&fork),
        // Its target may have moved since the menu opened.
        Run::Fixup => {
            if let Some((link, _)) = current.fixup {
                app.follow_fixup(link);
            }
        }
        Run::RangeDiff(branch) => app.request_range_diff_of(&branch),
        Run::Show(hash) => app.follow_reference(&hash),
        Run::Copy(text) => app.pending_copy = Some(text),
        Run::Submenu { title, entries } => {
            app.item_menu = Some(Menu {
                title,
                item: menu.item.clone(),
                entries,
                selected: 0,
                anchor: menu.anchor,
                drawn: None,
                parent: Some(Box::new(menu)),
            });
        }
    }
}

const COPY: KeyCode = KeyCode::Char('y');
const RANGE_DIFF: KeyCode = KeyCode::Char('r');

const COPY_HASH: Action = Action {
    key: COPY,
    label: Item::copy_label,
    help: |_| Some("copy commit hash"),
    run: App::copy_hash,
};

pub(crate) const LOG: &[Action] = &[
    Action {
        key: KeyCode::Enter,
        label: |_| Some("Show".into()),
        help: |_| Some("open commit"),
        run: App::open_log_row,
    },
    Action {
        key: KeyCode::Char('z'),
        label: Item::fold_label,
        help: |_| Some("toggle merge or fold enclosing merged branch"),
        run: |app| app.apply_log_action(LogAction::Fold),
    },
    Action {
        key: KeyCode::Char('t'),
        label: Item::hide_label,
        help: |_| Some("hide commits of this type"),
        run: |app| app.apply_log_action(LogAction::HideSelectedType),
    },
    Action {
        key: KeyCode::Char('O'),
        label: |item| item.github.then(|| "Open on GitHub".into()),
        help: |_| Some("open commit on GitHub"),
        run: App::open_github_commit,
    },
    COPY_HASH,
];

pub(crate) const RANGE_DIFF_PAIRS: &[Action] = &[
    Action {
        key: KeyCode::Enter,
        label: |item| {
            Some(if item.old_version.is_some() {
                "Show new version".into()
            } else {
                "Show".into()
            })
        },
        help: |_| Some("open commit, in its new version if it has one"),
        run: App::open_range_diff_commit,
    },
    Action {
        key: KeyCode::Char('z'),
        label: Item::fold_label,
        help: |_| Some("fold / expand the commit's changes"),
        run: App::fold_range_diff_changes,
    },
    Action {
        key: COPY,
        label: Item::copy_label,
        help: |_| Some("copy commit hash"),
        run: App::copy_range_diff_hash,
    },
];

pub(crate) const BRANCHES: &[Action] = &[
    Action {
        key: KeyCode::Enter,
        label: |_| Some("Log".into()),
        help: |_| Some("open its Log up to the next shared node"),
        run: App::open_branch,
    },
    Action {
        key: RANGE_DIFF,
        label: |item| range_diff_label(item.diverged.first()?),
        help: |_| {
            Some(
                "range-diff with the stored remote counterpart (current branch first at shared tips)",
            )
        },
        run: App::request_branch_diff,
    },
    Action {
        key: KeyCode::Char('e'),
        label: |item| item.pull_request.then(|| "Open PR".into()),
        help: |_| Some("open branch PR on GitHub (current branch first for shared tips)"),
        run: App::request_editor,
    },
    Action {
        key: KeyCode::Char('O'),
        label: |item| item.github.then(|| "Open commit on GitHub".into()),
        help: |_| Some("open commit on GitHub"),
        run: App::open_github_commit,
    },
    Action {
        key: COPY,
        label: Item::copy_label,
        help: |_| Some("copy branch name, or a shared ancestor's hash"),
        run: App::copy_branch,
    },
];

pub(crate) const FILES: &[Action] = &[
    Action {
        key: KeyCode::Enter,
        label: |item| item.file().then(|| "Open file".into()),
        help: |_| Some("open file / fold group"),
        run: App::open_grep_match,
    },
    Action {
        key: KeyCode::Char('B'),
        label: |item| item.file().then(|| "Blame".into()),
        help: |_| Some("open file in Blame"),
        run: App::blame_grep_match,
    },
    Action {
        key: KeyCode::Char('H'),
        label: |_| Some("History".into()),
        help: |_| Some("show file or folder history"),
        run: App::open_path_history,
    },
    Action {
        key: KeyCode::Char('e'),
        label: |item| item.file().then(|| "Edit".into()),
        help: |_| Some("open working file in editor"),
        run: App::request_editor,
    },
    Action {
        key: KeyCode::Char('z'),
        label: Item::fold_label,
        help: |_| Some("toggle folder or fold enclosing folder"),
        run: |app| app.grep_action(grep::Action::Fold),
    },
    Action {
        key: KeyCode::Char('t'),
        label: Item::hide_label,
        help: |_| Some("hide files with this extension"),
        run: |app| app.grep_action(grep::Action::HideExtension),
    },
    Action {
        key: COPY,
        label: |_| Some("Copy path".into()),
        help: |_| Some("copy path"),
        run: App::copy_listed_path,
    },
];

pub(crate) const SHOW: &[Action] = &[
    Action {
        key: KeyCode::Enter,
        label: |item| item.link.then(|| "Open link".into()),
        help: |stash| {
            Some(if stash {
                "toggle section or file"
            } else {
                "follow message link or toggle section or file"
            })
        },
        run: App::open_show_link_or_toggle_file,
    },
    Action {
        key: KeyCode::Char('F'),
        label: |item| item.committed.then(|| "Open file".into()),
        help: |_| Some("open the committed file at the patch line"),
        run: App::open_show_file,
    },
    Action {
        key: KeyCode::Char('B'),
        label: |item| item.blamable.then(|| "Blame".into()),
        help: |_| Some("blame line"),
        run: App::blame_show_line,
    },
    Action {
        key: KeyCode::Char('H'),
        label: |item| item.history.then(|| "History".into()),
        help: |_| Some("show file or folder history up to this commit"),
        run: App::open_selected_history,
    },
    Action {
        key: KeyCode::Char('e'),
        label: |item| item.file().then(|| "Edit".into()),
        help: |_| Some("open working file at cursor in editor"),
        run: App::request_editor,
    },
    Action {
        key: KeyCode::Char('z'),
        label: Item::fold_label,
        help: |_| Some("toggle file or folder fold"),
        run: App::toggle_show_file,
    },
    Action {
        key: KeyCode::Char('t'),
        label: Item::hide_label,
        help: |_| Some("hide file category"),
        run: App::hide_selected_file_category,
    },
    Action {
        key: KeyCode::Char('O'),
        label: |item| item.github.then(|| "Open commit on GitHub".into()),
        help: |stash| (!stash).then_some("open commit on GitHub at this file/line"),
        run: App::open_github_commit,
    },
    COPY_HASH,
];

/// The actions of the current view, if its rows have any.
pub(crate) fn of(app: &App) -> &'static [Action] {
    match app.mode {
        Mode::Show => SHOW,
        Mode::Log if app.history == History::Log => LOG,
        Mode::Log if app.history == History::Branches => BRANCHES,
        Mode::RangeDiff => RANGE_DIFF_PAIRS,
        Mode::Grep if app.is_file_list() => FILES,
        _ => &[],
    }
}
