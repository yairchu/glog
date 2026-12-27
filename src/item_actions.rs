//! What can be done with the row selected in Files or Show. Key handling and
//! key help both read these definitions.
use crate::{
    app::{App, Mode},
    grep,
};
use crossterm::event::KeyCode;

pub(crate) struct Action {
    pub key: KeyCode,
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

pub(crate) const FILES: &[Action] = &[
    Action {
        key: KeyCode::Enter,
        help: |_| Some("open file / fold group"),
        run: App::open_grep_match,
    },
    Action {
        key: KeyCode::Char('B'),
        help: |_| Some("open file in Blame"),
        run: App::blame_grep_match,
    },
    Action {
        key: KeyCode::Char('H'),
        help: |_| Some("show file or folder history"),
        run: App::open_path_history,
    },
    Action {
        key: KeyCode::Char('e'),
        help: |_| Some("open working file in editor"),
        run: App::request_editor,
    },
    Action {
        key: KeyCode::Char('z'),
        help: |_| Some("toggle folder or fold enclosing folder"),
        run: |app| app.grep_action(grep::Action::Fold),
    },
    Action {
        key: KeyCode::Char('t'),
        help: |_| Some("hide files with this extension"),
        run: |app| app.grep_action(grep::Action::HideExtension),
    },
];

pub(crate) const SHOW: &[Action] = &[
    Action {
        key: KeyCode::Enter,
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
        help: |_| Some("open the committed file at the patch line"),
        run: App::open_show_file,
    },
    Action {
        key: KeyCode::Char('B'),
        help: |_| Some("blame line"),
        run: App::blame_show_line,
    },
    Action {
        key: KeyCode::Char('H'),
        help: |_| Some("show file or folder history up to this commit"),
        run: App::open_selected_history,
    },
    Action {
        key: KeyCode::Char('e'),
        help: |_| Some("open working file at cursor in editor"),
        run: App::request_editor,
    },
    Action {
        key: KeyCode::Char('z'),
        help: |_| Some("toggle file or folder fold"),
        run: App::toggle_show_file,
    },
    Action {
        key: KeyCode::Char('t'),
        help: |_| Some("hide file category"),
        run: App::hide_selected_file_category,
    },
    Action {
        key: KeyCode::Char('O'),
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
