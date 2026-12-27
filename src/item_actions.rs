//! What can be done with the row selected in Files or Show. Key handling, key
//! help, and the menu of a row's actions all read these definitions.
use crate::{
    app::{App, Mode},
    grep,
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
    pub foldable: bool,
    /// The file category or extension that hiding acts on.
    pub category: Option<String>,
    pub link: bool,
    /// Whether the selected line is in a committed file.
    pub committed: bool,
    pub blamable: bool,
    pub history: bool,
    pub github: bool,
}

impl Item {
    pub fn new(title: String, kind: Kind) -> Self {
        Self {
            title,
            kind,
            foldable: false,
            category: None,
            link: false,
            committed: false,
            blamable: false,
            history: false,
            github: false,
        }
    }

    pub fn file(&self) -> bool {
        self.kind == Kind::File
    }

    fn hide_label(&self) -> Option<String> {
        Some(format!("Hide {}", self.category.as_ref()?))
    }

    fn selected(app: &mut App) -> Option<Self> {
        match app.mode {
            Mode::Show => app.show_item(),
            Mode::Grep => app.grep_view.as_ref()?.item(),
            _ => None,
        }
    }
}

/// The open menu of the selected row's actions.
pub(crate) struct Menu {
    item: Item,
    pub entries: Vec<(&'static Action, String)>,
    pub selected: usize,
    /// Where the row was clicked, to open the menu there.
    pub anchor: Option<Position>,
    /// Where the entries were last drawn, and the first one shown.
    pub drawn: Option<(Rect, usize)>,
}

impl Menu {
    pub fn title(&self) -> &str {
        &self.item.title
    }

    pub fn move_by(&mut self, delta: isize) {
        self.selected = self
            .selected
            .saturating_add_signed(delta)
            .min(self.entries.len() - 1);
    }

    /// The entry drawn at a position.
    pub fn entry_at(&self, position: Position) -> Option<usize> {
        let (area, offset) = self.drawn?;
        let index = offset + usize::from(position.y.checked_sub(area.y)?);
        (area.contains(position) && index < self.entries.len()).then_some(index)
    }

    pub fn entry_for(&self, key: KeyCode) -> Option<usize> {
        self.entries
            .iter()
            .position(|(action, _)| action.key == key)
    }
}

/// Open the menu of the selected row's actions, if it has any.
pub(crate) fn open_menu(app: &mut App, anchor: Option<Position>) {
    app.cancel_editor_diagnosis();
    app.cancel_message_link();
    let Some(item) = Item::selected(app) else {
        return;
    };
    let entries: Vec<_> = of(app)
        .iter()
        .filter_map(|action| Some((action, (action.label)(&item)?)))
        .collect();
    if entries.is_empty() {
        app.status = Some("Nothing to do with this row; press h for all keys".into());
        return;
    }
    app.item_menu = Some(Menu {
        item,
        entries,
        selected: 0,
        anchor,
        drawn: None,
    });
}

/// Close the menu and run one of its entries.
pub(crate) fn choose(app: &mut App, index: usize) {
    let Some(menu) = app.item_menu.take() else {
        return;
    };
    // Watching may have replaced the row while the menu was open.
    if Item::selected(app).is_none_or(|item| item.title != menu.item.title) {
        app.status = Some(format!("{} is no longer selected", menu.item.title));
        return;
    }
    if let Some((action, _)) = menu.entries.get(index) {
        (action.run)(app);
    }
}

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
        label: |item| {
            item.foldable.then(|| {
                if item.file() {
                    "Fold enclosing folder".into()
                } else {
                    "Fold / expand".into()
                }
            })
        },
        help: |_| Some("toggle folder or fold enclosing folder"),
        run: |app| app.grep_action(grep::Action::Fold),
    },
    Action {
        key: KeyCode::Char('t'),
        label: Item::hide_label,
        help: |_| Some("hide files with this extension"),
        run: |app| app.grep_action(grep::Action::HideExtension),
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
        label: |item| item.foldable.then(|| "Fold / expand".into()),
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
];

/// The actions of the current view, if its rows have any.
pub(crate) fn of(app: &App) -> &'static [Action] {
    match app.mode {
        Mode::Show => SHOW,
        Mode::Grep if app.is_file_list() => FILES,
        _ => &[],
    }
}
