//! The keys each view offers: what they do, and how the interactive help
//! lists them.

use crate::{
    app::{App, History, Mode},
    item_actions,
    log_format::Field,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

mod details;
mod rebinding;
pub use details::details;
pub use rebinding::Rebinding;

/// The session that keys act in and help describes.
#[derive(Clone, Copy)]
pub enum HelpView {
    Log,
    Reflog,
    Bisect,
    Blame,
    Stash,
    /// Show, Diff, or Status without a Log to return to.
    Detail,
    File,
    Branches,
    RangeDiff,
    Grep,
    Files,
    GithubSearch,
    GithubFile,
}

/// The focused part of a session. Sessions without Show or Status are
/// always on their List.
#[derive(Clone, Copy)]
pub enum HelpPane {
    /// The session's own view, such as a Log, a Blame, or search results.
    List,
    Show,
    Status,
}

impl HelpPane {
    pub fn of(mode: Mode) -> Self {
        match mode {
            Mode::Show => Self::Show,
            Mode::Status => Self::Status,
            Mode::Log | Mode::Grep | Mode::GithubFile | Mode::RangeDiff => Self::List,
        }
    }
}

/// The session and pane that keys currently act in.
pub fn focus(app: &App) -> (HelpView, HelpPane) {
    let view = match app.history {
        History::RangeDiff => HelpView::RangeDiff,
        History::Grep if app.is_file_list() => HelpView::Files,
        History::Grep => HelpView::Grep,
        History::GithubSearch if app.mode == Mode::GithubFile => HelpView::GithubFile,
        History::GithubSearch => HelpView::GithubSearch,
        _ if !app.has_log_view() => HelpView::Detail,
        History::Log => HelpView::Log,
        History::Bisect => HelpView::Bisect,
        History::Reflog => HelpView::Reflog,
        History::Blame if app.file_view() => HelpView::File,
        History::Blame => HelpView::Blame,
        History::Stash => HelpView::Stash,
        History::Branches => HelpView::Branches,
    };
    (view, HelpPane::of(app.mode))
}

/// The sessions and panes that a key or its description applies to.
#[derive(Clone, Copy)]
struct Scope {
    views: u16,
    panes: u8,
}

impl Scope {
    fn contains(self, view: HelpView, pane: HelpPane) -> bool {
        self.overlaps(Self {
            views: view_bit(view),
            panes: pane_bit(pane),
        })
    }

    fn overlaps(self, other: Self) -> bool {
        self.views & other.views != 0 && self.panes & other.panes != 0
    }
}

const fn view_bit(view: HelpView) -> u16 {
    1 << view as u16
}

const fn pane_bit(pane: HelpPane) -> u8 {
    1 << pane as u8
}

const LOG: u16 = view_bit(HelpView::Log);
const REFLOG: u16 = view_bit(HelpView::Reflog);
const BISECT: u16 = view_bit(HelpView::Bisect);
const BLAME: u16 = view_bit(HelpView::Blame);
const STASH: u16 = view_bit(HelpView::Stash);
const DETAIL: u16 = view_bit(HelpView::Detail);
const FILE: u16 = view_bit(HelpView::File);
const BRANCHES: u16 = view_bit(HelpView::Branches);
const RANGE_DIFF: u16 = view_bit(HelpView::RangeDiff);
const GREP: u16 = view_bit(HelpView::Grep);
const GITHUB_SEARCH: u16 = view_bit(HelpView::GithubSearch);
const GITHUB_FILE: u16 = view_bit(HelpView::GithubFile);
const EVERY_VIEW: u16 = u16::MAX;
/// Sessions with Show and Status panes.
const DETAILED: u16 = LOG | REFLOG | BISECT | BLAME | STASH | DETAIL;
/// Sessions of commits, stashes, or branches, as opposed to text pagers.
const HISTORIES: u16 = DETAILED | FILE | BRANCHES;
const FILES: u16 = view_bit(HelpView::Files);
/// Views whose results fold by path.
const SEARCHES: u16 = GREP | GITHUB_SEARCH | FILES;
/// Plain text pagers.
const PAGERS: u16 = RANGE_DIFF | GITHUB_FILE;

const LIST: u8 = pane_bit(HelpPane::List);
const SHOW: u8 = pane_bit(HelpPane::Show);
const STATUS: u8 = pane_bit(HelpPane::Status);
const EVERY_PANE: u8 = LIST | SHOW | STATUS;

const fn on(views: u16, panes: u8) -> Scope {
    Scope { views, panes }
}

const fn list(views: u16) -> Scope {
    on(views, LIST)
}

const fn show(views: u16) -> Scope {
    on(views, SHOW)
}

const fn status(views: u16) -> Scope {
    on(views, STATUS)
}

const fn anywhere(views: u16) -> Scope {
    on(views, EVERY_PANE)
}

/// What a key does in menus, whatever it does in views.
pub fn menu_action(code: KeyCode) -> Option<Action> {
    Some(match code {
        KeyCode::Up => Action::Up,
        KeyCode::Down => Action::Down,
        KeyCode::Left => Action::Left,
        KeyCode::Right => Action::Right,
        KeyCode::PageUp => Action::PageUp,
        KeyCode::PageDown => Action::PageDown,
        KeyCode::Home => Action::Top,
        KeyCode::End => Action::Bottom,
        KeyCode::Enter => Action::Open,
        KeyCode::Esc => Action::Cancel,
        _ => return None,
    })
}

/// What a key asks for. A key that does unrelated things in different views
/// stands for a separate action in each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Up,
    Down,
    PageUp,
    PageDown,
    Top,
    Bottom,
    Left,
    Right,
    PreviousEntry,
    NextEntry,
    PreviousFile,
    NextFile,
    Open,
    /// Switch between a list and its detail.
    Switch,
    Back,
    Cancel,
    Command,
    ViewMenu,
    Help,
    Quit,
    Redraw,
    Search,
    SearchBackward,
    NextMatch,
    PreviousMatch,
    Toggle(Field),
    Wrap,
    LineNumbers,
    BlameColumns,
    /// Open the menu of the selected row's actions.
    Menu,
    Copy,
    Fold,
    FoldAll,
    /// Hide the selected commit type, file category, or extension.
    Hide,
    ClearFilters,
    Merges,
    Summary,
    CodeStats,
    StatUnit,
    MoreContext,
    LessContext,
    Watch,
    Edit,
    Github,
    Blame,
    BlameStatus,
    BlameParent,
    OpenFile,
    FileHistory,
    Bisect,
    RemoteDiff,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Key {
    code: KeyCode,
    modifiers: KeyModifiers,
}

const fn key(code: KeyCode) -> Key {
    Key {
        code,
        modifiers: KeyModifiers::NONE,
    }
}

const fn shift(code: KeyCode) -> Key {
    Key {
        code,
        modifiers: KeyModifiers::SHIFT,
    }
}

const fn char(c: char) -> Key {
    key(KeyCode::Char(c))
}

const fn ctrl(c: char) -> Key {
    Key {
        code: KeyCode::Char(c),
        modifiers: KeyModifiers::CONTROL,
    }
}

/// Keys that aren't characters, as the settings file names them.
const NAMED: &[(&str, KeyCode)] = &[
    ("space", KeyCode::Char(' ')),
    ("tab", KeyCode::Tab),
    ("backspace", KeyCode::Backspace),
    ("delete", KeyCode::Delete),
    ("insert", KeyCode::Insert),
    ("enter", KeyCode::Enter),
    ("esc", KeyCode::Esc),
    ("up", KeyCode::Up),
    ("down", KeyCode::Down),
    ("left", KeyCode::Left),
    ("right", KeyCode::Right),
    ("home", KeyCode::Home),
    ("end", KeyCode::End),
    ("page-up", KeyCode::PageUp),
    ("page-down", KeyCode::PageDown),
];

impl Key {
    /// The key pressed, however the terminal reports its modifiers.
    fn pressed(mut event: KeyEvent) -> Self {
        let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
        // Windows reports AltGr as Ctrl+Alt.
        if cfg!(windows)
            && matches!(event.code, KeyCode::Char(_))
            && event.modifiers.contains(altgr)
        {
            event.modifiers.remove(altgr);
        }
        Self::normalized(event)
    }

    /// The key, spelled the one way that bindings are compared by.
    fn normalized(event: KeyEvent) -> Self {
        let mut modifiers =
            event.modifiers & (KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT);
        let mut code = event.code;
        match &mut code {
            KeyCode::Char(c) => {
                // The character itself tells whether Shift is held.
                modifiers.remove(KeyModifiers::SHIFT);
                // Terminals can't tell Ctrl-X from Ctrl-Shift-X.
                if modifiers.contains(KeyModifiers::CONTROL) {
                    c.make_ascii_lowercase();
                }
            }
            KeyCode::BackTab => modifiers.remove(KeyModifiers::SHIFT),
            _ => {}
        }
        Self { code, modifiers }
    }

    /// Parse a key as the settings file spells it, such as `X` or `ctrl-e`.
    fn parse(text: &str) -> Option<Self> {
        let mut modifiers = KeyModifiers::NONE;
        let mut rest = text;
        while let Some((prefix, after)) =
            rest.split_once('-').filter(|(_, after)| !after.is_empty())
        {
            modifiers |= match prefix.to_ascii_lowercase().as_str() {
                "ctrl" => KeyModifiers::CONTROL,
                "alt" => KeyModifiers::ALT,
                "shift" => KeyModifiers::SHIFT,
                _ => break,
            };
            rest = after;
        }
        let mut characters = rest.chars();
        let code = match (characters.next()?, characters.as_str()) {
            (c, "") if modifiers.contains(KeyModifiers::SHIFT) => {
                KeyCode::Char(c.to_ascii_uppercase())
            }
            (c, "") => KeyCode::Char(c),
            _ => {
                let name = rest.to_ascii_lowercase();
                let named = NAMED.iter().find(|(named, _)| *named == name);
                match named {
                    Some((_, KeyCode::Tab)) if modifiers.contains(KeyModifiers::SHIFT) => {
                        KeyCode::BackTab
                    }
                    Some((_, code)) => *code,
                    None => KeyCode::F(name.strip_prefix('f')?.parse().ok()?),
                }
            }
        };
        // Which character Shift gives depends on the keyboard, except in letters.
        if modifiers.contains(KeyModifiers::SHIFT)
            && matches!(code, KeyCode::Char(c) if !c.is_ascii_uppercase())
        {
            return None;
        }
        Some(Self::normalized(KeyEvent::new(code, modifiers)))
    }

    /// How the settings file spells the key, if it can be used there.
    fn name(self) -> Option<String> {
        let mut name = String::new();
        for (modifier, prefix) in [
            (KeyModifiers::CONTROL, "ctrl-"),
            (KeyModifiers::ALT, "alt-"),
            (KeyModifiers::SHIFT, "shift-"),
        ] {
            if self.modifiers.contains(modifier) {
                name.push_str(prefix);
            }
        }
        match self.code {
            KeyCode::BackTab => name.push_str("shift-tab"),
            KeyCode::F(number) => name.push_str(&format!("f{number}")),
            code => match (NAMED.iter().find(|(_, named)| *named == code), code) {
                (Some((named, _)), _) => name.push_str(named),
                (None, KeyCode::Char(c)) => name.push(c),
                _ => return None,
            },
        }
        Some(name)
    }

    /// Whether the key can be given to an action. Ctrl-C can't, even with Alt,
    /// so that no settings can prevent quitting.
    fn assignable(self) -> bool {
        let KeyCode::Char(c) = self.code else {
            return true;
        };
        let ctrl = self.modifiers.contains(KeyModifiers::CONTROL);
        // Windows can't tell Ctrl-Alt with a character from typing with AltGr.
        let altgr = cfg!(windows) && ctrl && self.modifiers.contains(KeyModifiers::ALT);
        !(altgr || ctrl && c == 'c')
    }

    fn is_arrow(&self) -> bool {
        use KeyCode::{Down, Left, Right, Up};
        self.modifiers.is_empty() && matches!(self.code, Up | Down | Left | Right)
    }

    fn pages(&self) -> bool {
        use KeyCode::{End, Home, PageDown, PageUp};
        self.modifiers.is_empty() && matches!(self.code, Home | End | PageUp | PageDown)
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for (modifier, name) in [
            (KeyModifiers::CONTROL, "Ctrl-"),
            (KeyModifiers::ALT, "Alt-"),
            (KeyModifiers::SHIFT, "Shift-"),
        ] {
            if self.modifiers.contains(modifier) {
                f.write_str(name)?;
            }
        }
        match self.code {
            KeyCode::Char(' ') => f.write_str("Space"),
            KeyCode::Char(c) if self.modifiers.contains(KeyModifiers::CONTROL) => {
                write!(f, "{}", c.to_ascii_uppercase())
            }
            KeyCode::Char(c) => write!(f, "{c}"),
            KeyCode::Up => f.write_str("↑"),
            KeyCode::Down => f.write_str("↓"),
            KeyCode::Left => f.write_str("←"),
            KeyCode::Right => f.write_str("→"),
            // Crossterm names these differently on macOS.
            KeyCode::Enter => f.write_str("Enter"),
            KeyCode::Backspace => f.write_str("Backspace"),
            KeyCode::Delete => f.write_str("Delete"),
            KeyCode::BackTab => f.write_str("Shift-Tab"),
            code => write!(f, "{code}"),
        }
    }
}

/// An action, its keys, and where they apply.
struct Binding {
    action: Action,
    /// Its name in the settings file.
    name: &'static str,
    /// The default keys.
    keys: &'static [Key],
    scopes: &'static [Scope],
    /// Descriptions, the first whose scope contains the help screen's session
    /// and pane applying. Help omits an action without one there.
    help: &'static [(Scope, &'static str)],
}

/// A row of the interactive help.
enum Row {
    /// Where the actions on the selected row are listed together, in the
    /// order of its menu, in views whose rows have one.
    Selected,
    /// Starts a section in every view.
    Heading(&'static str),
    /// A note or blank line, shown verbatim.
    Text(Scope, &'static str),
    /// An input other than an action's keys, described as in `Binding`.
    Other(&'static str, &'static [(Scope, &'static str)]),
    Keys(Binding),
}

const fn text(scope: Scope, text: &'static str) -> Row {
    Row::Text(scope, text)
}

const fn other(input: &'static str, help: &'static [(Scope, &'static str)]) -> Row {
    Row::Other(input, help)
}

const fn bind(
    action: Action,
    name: &'static str,
    keys: &'static [Key],
    scopes: &'static [Scope],
    help: &'static [(Scope, &'static str)],
) -> Row {
    Row::Keys(Binding {
        action,
        name,
        keys,
        scopes,
        help,
    })
}

const EVERYWHERE: &[Scope] = &[anywhere(EVERY_VIEW)];
const IN_SHOW: &[Scope] = &[show(EVERY_VIEW)];
const IN_STATUS: &[Scope] = &[status(EVERY_VIEW)];
const IN_PATCHES: &[Scope] = &[on(EVERY_VIEW, SHOW | STATUS)];
const IN_BLAME: &[Scope] = &[list(BLAME | FILE)];
/// Status has no search.
const SEARCHABLE: Scope = on(EVERY_VIEW, LIST | SHOW);
/// Where rows have a commit, a branch, or a path to copy.
const COPYABLE: &[Scope] = &[
    list(HISTORIES | RANGE_DIFF | GREP | FILES),
    on(EVERY_VIEW, SHOW | STATUS),
];
const FILTERABLE: &[Scope] = &[list(LOG | SEARCHES), show(EVERY_VIEW)];

/// Every action with its keys, in the order that help lists them.
const ROWS: &[Row] = &[
    Row::Heading("Navigation"),
    bind(
        Action::Up,
        "up",
        &[key(KeyCode::Up), char('k')],
        EVERYWHERE,
        &[
            (list(LOG | REFLOG | BLAME | STASH), "previous"),
            (list(BISECT), "select the commit or range above"),
            (list(FILE), "previous line"),
            (list(BRANCHES), "select the branch or shared ancestor above"),
            (list(SEARCHES), "previous result or group"),
            (anywhere(DETAILED | PAGERS), "move cursor up"),
        ],
    ),
    bind(
        Action::Down,
        "down",
        &[key(KeyCode::Down), char('j')],
        EVERYWHERE,
        &[
            (list(LOG | REFLOG | BLAME | STASH), "next"),
            (list(BISECT), "select the commit or range below"),
            (list(FILE), "next line"),
            (list(BRANCHES), "select the branch or shared ancestor below"),
            (list(SEARCHES), "next result or group"),
            (anywhere(DETAILED | PAGERS), "move cursor down"),
        ],
    ),
    other(
        "Mouse wheel",
        &[
            (list(PAGERS), "scroll up / down"),
            (
                list(SEARCHES),
                "scroll; click to focus, click focused item again to act",
            ),
        ],
    ),
    bind(
        Action::PageUp,
        "page-up",
        &[key(KeyCode::PageUp), char('b')],
        EVERYWHERE,
        &[(anywhere(EVERY_VIEW), "page up")],
    ),
    bind(
        Action::PageDown,
        "page-down",
        &[key(KeyCode::PageDown), char(' '), char('f')],
        EVERYWHERE,
        &[(anywhere(EVERY_VIEW), "page down")],
    ),
    bind(
        Action::Left,
        "left",
        &[key(KeyCode::Left)],
        EVERYWHERE,
        &[
            (list(BISECT), "focus the commit gap to the left"),
            (list(BLAME | FILE), "pan source text left"),
            (list(FILES), "pan path left"),
            (
                list(GREP | GITHUB_SEARCH),
                "choose the previous folder in the path, or pan back",
            ),
            (
                show(DETAILED),
                "pan left; choose the parent folder on summary paths",
            ),
            (status(DETAILED), "pan left"),
        ],
    ),
    bind(
        Action::Right,
        "right",
        &[key(KeyCode::Right)],
        EVERYWHERE,
        &[
            (list(BISECT), "focus the commit gap to the right"),
            (list(BLAME | FILE), "pan source text right"),
            (list(FILES), "pan path right"),
            (
                list(GREP | GITHUB_SEARCH),
                "choose the next folder in the path, or pan",
            ),
            (
                show(DETAILED),
                "pan right; choose the next folder or file on summary paths",
            ),
            (status(DETAILED), "pan right"),
        ],
    ),
    bind(
        Action::Wrap,
        "wrap",
        &[char('S')],
        &[list(BLAME | FILE), show(EVERY_VIEW)],
        &[
            (list(BLAME | FILE), "toggle line wrapping"),
            (show(DETAILED), "toggle line wrapping"),
        ],
    ),
    bind(
        Action::PreviousEntry,
        "previous-entry",
        &[shift(KeyCode::Left)],
        &[anywhere(HISTORIES | RANGE_DIFF)],
        &[
            (list(RANGE_DIFF), "previous commit"),
            (anywhere(LOG | BISECT), "previous commit"),
            (anywhere(REFLOG), "previous reflog entry"),
            (anywhere(BLAME), "previous commit chunk"),
            (anywhere(STASH), "previous stash"),
        ],
    ),
    bind(
        Action::NextEntry,
        "next-entry",
        &[shift(KeyCode::Right)],
        &[anywhere(HISTORIES | RANGE_DIFF)],
        &[
            (list(RANGE_DIFF), "next commit"),
            (anywhere(LOG | BISECT), "next commit"),
            (anywhere(REFLOG), "next reflog entry"),
            (anywhere(BLAME), "next commit chunk"),
            (anywhere(STASH), "next stash"),
        ],
    ),
    bind(
        Action::PreviousFile,
        "previous-file",
        &[char('[')],
        IN_SHOW,
        &[(show(DETAILED), "previous changed file")],
    ),
    bind(
        Action::NextFile,
        "next-file",
        &[char(']')],
        IN_SHOW,
        &[(show(DETAILED), "next changed file")],
    ),
    bind(
        Action::MoreContext,
        "more-context",
        &[char('+'), char('=')],
        IN_SHOW,
        &[(show(DETAILED), "more context lines")],
    ),
    bind(
        Action::LessContext,
        "less-context",
        &[char('-')],
        IN_SHOW,
        &[(show(DETAILED), "fewer context lines")],
    ),
    // Show links nothing in stash messages.
    other(
        "Click link",
        &[(show(DETAILED & !STASH), "follow a commit or open a link")],
    ),
    bind(
        Action::Top,
        "top",
        &[key(KeyCode::Home), char('g'), char('<')],
        EVERYWHERE,
        &[(anywhere(EVERY_VIEW), "top")],
    ),
    bind(
        Action::Bottom,
        "bottom",
        &[key(KeyCode::End), char('G'), char('>')],
        EVERYWHERE,
        &[(anywhere(EVERY_VIEW), "bottom")],
    ),
    // Only where columns can be toggled.
    text(list(LOG | BISECT | BLAME | FILE | STASH | BRANCHES), ""),
    bind(
        Action::Toggle(Field::Author),
        "author",
        &[char('a')],
        &[list(LOG | BISECT | BLAME | FILE | STASH)],
        &[
            (list(LOG | BISECT | BLAME | STASH), "toggle author"),
            (list(FILE), "show author; enable line history"),
        ],
    ),
    bind(
        Action::Toggle(Field::Date),
        "date",
        &[char('d')],
        &[list(LOG | BISECT | BLAME | FILE | STASH | BRANCHES)],
        &[
            (list(LOG | BISECT | BLAME | STASH), "toggle date"),
            (list(FILE), "show date; enable line history"),
            (list(BRANCHES), "show / hide dates"),
        ],
    ),
    bind(
        Action::Toggle(Field::Refs),
        "refs",
        &[char('r')],
        &[list(LOG | BISECT)],
        &[(list(LOG | BISECT), "toggle refs")],
    ),
    bind(
        Action::Toggle(Field::Hash),
        "hash",
        &[char('x')],
        &[list(LOG | BISECT | BLAME | FILE)],
        &[
            (list(LOG | BISECT | BLAME), "toggle hash"),
            (list(FILE), "show hash; enable line history"),
        ],
    ),
    bind(
        Action::Toggle(Field::Subject),
        "subject",
        &[char('s')],
        &[list(LOG | BISECT)],
        &[(list(LOG | BISECT), "toggle subject")],
    ),
    text(
        list(BISECT),
        "  HEAD checked out   ! culprit   ? possible culprit",
    ),
    Row::Selected,
    text(anywhere(EVERY_VIEW), ""),
    Row::Heading("Views and search"),
    bind(
        Action::Command,
        "command",
        &[char(':')],
        EVERYWHERE,
        &[
            (
                list(BLAME | FILE | GITHUB_FILE),
                "type a line number or a glog command",
            ),
            (anywhere(EVERY_VIEW), "type a glog command"),
        ],
    ),
    bind(
        Action::ViewMenu,
        "views",
        &[char('V')],
        EVERYWHERE,
        &[(anywhere(EVERY_VIEW), "open the view menu")],
    ),
    bind(
        Action::Watch,
        "watch",
        &[char('W')],
        &[on(HISTORIES | FILES, LIST | SHOW)],
        &[
            (
                on(LOG | REFLOG | BISECT | STASH, LIST | SHOW),
                "toggle watch",
            ),
            (list(BRANCHES | FILES), "toggle watch"),
        ],
    ),
    // Stashes and working tree changes have no GitHub commit page.
    bind(
        Action::Github,
        "github",
        &[char('O')],
        &[anywhere(HISTORIES)],
        &[
            (
                show(DETAILED & !STASH),
                "open commit on GitHub at this file/line",
            ),
            (
                list(DETAILED & !STASH | FILE | BRANCHES),
                "open commit on GitHub",
            ),
        ],
    ),
    bind(
        Action::FileHistory,
        "file-history",
        &[char('H')],
        &[
            list(BLAME | FILE | GREP | FILES),
            on(EVERY_VIEW, SHOW | STATUS),
        ],
        &[
            (list(FILES), "show file or folder history"),
            (
                show(DETAILED),
                "show file or folder history up to this commit",
            ),
            (
                list(GREP),
                "show file or folder history, up to a searched revision",
            ),
            (
                list(BLAME | FILE),
                "show file history, up to the version shown",
            ),
            (status(DETAILED), "show file history"),
        ],
    ),
    bind(
        Action::Blame,
        "blame",
        &[char('B')],
        &[list(GREP | FILES), show(EVERY_VIEW)],
        &[
            (show(DETAILED), "blame line"),
            (list(GREP), "open match in Blame"),
            (list(FILES), "open file in Blame"),
        ],
    ),
    bind(
        Action::BlameColumns,
        "blame-columns",
        &[char('B')],
        IN_BLAME,
        &[
            (list(FILE), "show blame columns"),
            (list(BLAME), "hide blame columns"),
        ],
    ),
    bind(
        Action::Bisect,
        "bisect",
        &[char('B')],
        IN_STATUS,
        &[(status(DETAILED), "open bisect graph, when bisecting")],
    ),
    bind(
        Action::OpenFile,
        "open-file",
        &[char('F')],
        IN_SHOW,
        &[(show(DETAILED), "open the committed file at the patch line")],
    ),
    bind(
        Action::BlameStatus,
        "blame-status",
        &[char('A')],
        IN_STATUS,
        &[(status(DETAILED), "blame selected file or patch line")],
    ),
    bind(
        Action::Open,
        "open",
        &[key(KeyCode::Enter)],
        EVERYWHERE,
        &[
            (list(LOG | REFLOG | BLAME), "open commit"),
            (list(BISECT), "open commit / expand focused gap"),
            (list(STASH), "open stash"),
            (show(STASH), "toggle section or file"),
            (
                show(DETAILED),
                "follow message link or toggle section or file",
            ),
            (status(DETAILED), "open commit / toggle section or file"),
            (list(BRANCHES), "open its Log up to the next shared node"),
            (list(GREP), "open file at match / fold group"),
            (list(FILES), "open file / fold group"),
            (list(GITHUB_SEARCH), "open remote file / fold group"),
            (
                list(RANGE_DIFF),
                "open commit, in its new version if it has one",
            ),
        ],
    ),
    bind(
        Action::Menu,
        "menu",
        &[char('.')],
        // Says so in views whose rows have no menu.
        EVERYWHERE,
        &[
            (
                list(LOG),
                "open a menu of these and of branches leaving here (also right-click)",
            ),
            (
                list(BLAME | FILE | BRANCHES | RANGE_DIFF | GREP | FILES),
                "open a menu of these actions (also right-click)",
            ),
            (
                on(EVERY_VIEW, SHOW | STATUS),
                "open a menu of these actions (also right-click)",
            ),
        ],
    ),
    bind(
        Action::Copy,
        "copy",
        &[char('y')],
        COPYABLE,
        &[
            (
                list(BRANCHES),
                "copy branch name, or a shared ancestor's hash",
            ),
            (list(FILE | GREP | FILES), "copy path"),
            (status(DETAILED), "copy path, or a commit's hash"),
            (anywhere(STASH), "copy stash hash"),
            (anywhere(EVERY_VIEW), "copy commit hash"),
        ],
    ),
    bind(
        Action::Fold,
        "fold",
        &[char('z')],
        &[
            list(LOG | REFLOG | BISECT | SEARCHES | RANGE_DIFF),
            on(EVERY_VIEW, SHOW | STATUS),
        ],
        &[
            (list(LOG), "toggle merge or fold enclosing merged branch"),
            (
                list(REFLOG),
                "fold rebase, rebase chain, amend chain, or visits",
            ),
            (list(BISECT), "expand / collapse a commit gap"),
            (list(FILES), "toggle folder or fold enclosing folder"),
            (
                list(GREP | GITHUB_SEARCH),
                "fold file or folder highlighted by the path cursor",
            ),
            (show(DETAILED), "toggle file or folder fold"),
            (list(RANGE_DIFF), "fold / expand the commit's changes"),
            (status(DETAILED), "toggle section or file"),
        ],
    ),
    text(
        list(REFLOG),
        "  At a chain head: rebases / latest steps / folded chain",
    ),
    bind(
        Action::FoldAll,
        "fold-all",
        &[char('Z')],
        &[list(LOG | SEARCHES | RANGE_DIFF)],
        &[
            (list(RANGE_DIFF), "expand / fold all changes"),
            (list(LOG), "expand / fold all merges"),
            (list(SEARCHES), "expand / fold all files and folders"),
        ],
    ),
    bind(
        Action::Hide,
        "hide",
        &[char('t')],
        FILTERABLE,
        &[
            (list(LOG), "hide commits of this type"),
            (show(DETAILED), "hide file category"),
            (list(GREP | FILES), "hide files with this extension"),
            (list(GITHUB_SEARCH), "hide selected extension"),
        ],
    ),
    bind(
        Action::ClearFilters,
        "clear-filters",
        &[char('T')],
        FILTERABLE,
        &[
            (list(LOG), "clear commit type filters"),
            (show(DETAILED), "clear file filters"),
            (list(GREP | FILES), "clear extension filters"),
            (list(GITHUB_SEARCH), "clear filters"),
        ],
    ),
    other(
        "click gap",
        &[(
            list(BISECT),
            "focus a commit count; click again to expand / collapse",
        )],
    ),
    other(
        "click path",
        &[(
            show(DETAILED),
            "focus folder or file on summaries; click again to fold",
        )],
    ),
    other(
        "click filter",
        &[(
            show(DETAILED),
            "toggle file category; summary totals follow visible files",
        )],
    ),
    bind(
        Action::Merges,
        "merges",
        &[char('M')],
        &[list(LOG)],
        &[(list(LOG), "hide / show merge commits")],
    ),
    bind(
        Action::BlameParent,
        "blame-parent",
        &[char('p')],
        &[list(BLAME)],
        &[(list(BLAME), "blame the file before this commit")],
    ),
    bind(
        Action::LineNumbers,
        "line-numbers",
        &[char('L')],
        IN_BLAME,
        &[(list(BLAME | FILE), "toggle line numbers")],
    ),
    bind(
        Action::Back,
        "back",
        &[key(KeyCode::Backspace)],
        EVERYWHERE,
        &[
            // A followed reference opens as a Log, whatever it was followed from.
            (
                anywhere(LOG),
                "return after following a link or opening blame",
            ),
            (anywhere(REFLOG | DETAIL), "return after opening blame"),
            (show(BISECT), "return to Bisect"),
            (anywhere(BISECT), "return to the previous view"),
            (anywhere(BLAME), "return to the previous blame or review"),
            (list(FILE), "return to the previous blame, if any"),
            (
                list(GITHUB_FILE),
                "return to GitHub search results, if opened from search",
            ),
            (list(RANGE_DIFF), "return to the previous view, if any"),
            (list(BRANCHES), "return here from a branch Log"),
        ],
    ),
    bind(
        Action::Edit,
        "edit",
        &[char('e')],
        &[
            list(BLAME | FILE | BRANCHES | SEARCHES | GITHUB_FILE),
            on(EVERY_VIEW, SHOW | STATUS),
        ],
        &[
            (list(GREP), "open working file at matching line in editor"),
            (list(FILES), "open working file in editor"),
            (list(GITHUB_SEARCH), "open selected result on GitHub"),
            (list(GITHUB_FILE), "open selected line on GitHub"),
            (list(BRANCHES), "open branch PR on GitHub"),
            (
                list(BLAME | FILE),
                "open working file at selected line in editor",
            ),
            (
                on(DETAILED, SHOW | STATUS),
                "open working file at cursor in editor",
            ),
        ],
    ),
    bind(
        Action::CodeStats,
        "code-stats",
        &[char('C')],
        IN_PATCHES,
        &[(
            on(DETAILED, SHOW | STATUS),
            "toggle code / all-line statistics in summaries",
        )],
    ),
    bind(
        Action::StatUnit,
        "stat-unit",
        &[char('U')],
        IN_PATCHES,
        &[(
            on(DETAILED, SHOW | STATUS),
            "cycle line, Unicode word, and character statistics",
        )],
    ),
    bind(
        Action::Summary,
        "summary",
        &[char('s')],
        IN_PATCHES,
        &[(on(DETAILED, SHOW | STATUS), "toggle file summary / patch")],
    ),
    bind(
        Action::Cancel,
        "cancel",
        &[key(KeyCode::Esc)],
        EVERYWHERE,
        &[
            (list(LOG), "go back / cancel"),
            (show(LOG), "go back / cancel"),
            (status(LOG), "return to Log / cancel"),
            (on(REFLOG, SHOW | STATUS), "return to Reflog / cancel"),
            (on(BISECT, SHOW | STATUS), "return to Bisect / cancel"),
            (list(BISECT), "return to Status / cancel"),
            (show(BLAME), "return to Blame / cancel"),
            (
                list(BLAME),
                "return to the previous blame or review / cancel",
            ),
            (show(STASH), "return to Stash / cancel"),
            (list(REFLOG | STASH), "cancel"),
            (list(FILE | GREP), "close help / cancel search"),
            (
                list(RANGE_DIFF),
                "return to previous view / close help / cancel search",
            ),
            (
                list(GITHUB_SEARCH),
                "cancel file loading / close help / cancel search",
            ),
            (
                list(GITHUB_FILE),
                "return to search results / close help / cancel search",
            ),
            (list(BRANCHES), "go back / cancel"),
        ],
    ),
    bind(
        Action::Switch,
        "switch",
        &[key(KeyCode::Tab)],
        EVERYWHERE,
        &[
            (list(LOG | BLAME), "switch to detail"),
            (list(REFLOG | BISECT | STASH), "switch to Show"),
            (on(LOG, SHOW | STATUS), "switch to Log"),
            (on(REFLOG, SHOW | STATUS), "switch to Reflog"),
            (on(BISECT, SHOW | STATUS), "switch to Bisect"),
            (on(BLAME, SHOW | STATUS), "switch to Blame"),
            (on(STASH, SHOW | STATUS), "switch to Stash"),
            (list(GREP), "open file at match / fold group"),
            (list(FILES), "open file / fold group"),
            (list(GITHUB_SEARCH), "open remote file / fold group"),
        ],
    ),
    bind(
        Action::Search,
        "search",
        &[char('/')],
        &[SEARCHABLE],
        &[(SEARCHABLE, "search forward")],
    ),
    bind(
        Action::SearchBackward,
        "search-backward",
        &[char('?')],
        &[SEARCHABLE],
        &[(SEARCHABLE, "search backward")],
    ),
    bind(
        Action::NextMatch,
        "next-match",
        &[char('n')],
        &[SEARCHABLE],
        &[(SEARCHABLE, "repeat search")],
    ),
    bind(
        Action::PreviousMatch,
        "previous-match",
        &[char('N')],
        &[SEARCHABLE],
        &[(SEARCHABLE, "reverse search")],
    ),
    bind(
        Action::Redraw,
        "redraw",
        &[ctrl('l')],
        EVERYWHERE,
        &[(anywhere(EVERY_VIEW), "redraw the screen")],
    ),
    text(anywhere(EVERY_VIEW), ""),
    bind(
        Action::Help,
        "help",
        &[char('h')],
        EVERYWHERE,
        &[(anywhere(EVERY_VIEW), "close help")],
    ),
    bind(
        Action::Quit,
        "quit",
        &[char('q')],
        EVERYWHERE,
        &[(anywhere(EVERY_VIEW), "quit glog (or close help)")],
    ),
    text(list(BRANCHES), ""),
    text(list(BRANCHES), "  Refs use the same decorations as Log."),
    text(
        list(BRANCHES),
        "  Branches at the same commit share a node.",
    ),
    bind(
        Action::RemoteDiff,
        "remote-diff",
        &[char('r')],
        &[list(BRANCHES)],
        &[(
            list(BRANCHES),
            "compare with the pushed version (range-diff)",
        )],
    ),
    text(
        list(BRANCHES),
        "  Remote ranges replace the local branch in branching-point resolution.",
    ),
    text(
        list(BRANCHES),
        "  Patch summaries count distinct equivalent patches on shown branches.",
    ),
    text(
        list(BRANCHES),
        "  Shared commits, merges, and empty commits do not count.",
    ),
    text(
        list(BRANCHES),
        "  PR badges load using gh authentication; click a badge to open it.",
    ),
    text(
        list(BRANCHES),
        "  Badges match the remote branch that git push targets.",
    ),
    text(
        list(BRANCHES),
        "  Dates show the latest ref update, or the commit date.",
    ),
    text(
        list(BRANCHES),
        "  The remote default tip is labelled, e.g. origin/main.",
    ),
    text(
        list(BRANCHES),
        "  ◆ current branch   ● local branch   ○ remote tip",
    ),
    text(list(BRANCHES), "  ● shared ancestor (where histories meet)"),
    text(list(BRANCHES), "  Merged branches open their full history."),
    text(
        list(BRANCHES),
        "  Merged tips alone do not cut off other Logs.",
    ),
];

fn bindings() -> impl Iterator<Item = &'static Binding> {
    ROWS.iter().filter_map(|row| match row {
        Row::Keys(binding) => Some(binding),
        _ => None,
    })
}

impl Binding {
    /// Whether both actions can be available at once, and so need
    /// different keys.
    fn overlaps(&self, other: &Self) -> bool {
        self.scopes
            .iter()
            .any(|a| other.scopes.iter().any(|b| a.overlaps(*b)))
    }

    /// What the action does where the other one is available too.
    fn description_beside(&self, other: &Self) -> &'static str {
        let (_, text) = self
            .help
            .iter()
            .find(|(scope, _)| other.scopes.iter().any(|other| scope.overlaps(*other)))
            .or(self.help.first())
            .expect("every action has a description");
        text
    }
}

#[derive(Clone)]
struct Bound {
    binding: &'static Binding,
    keys: Vec<Key>,
    /// Whether the settings file has them, rather than their being defaults.
    chosen: bool,
}

impl Bound {
    fn clashes(&self, binding: &Binding, keys: &[Key]) -> bool {
        self.binding.action != binding.action
            && self.binding.overlaps(binding)
            && self.keys.iter().any(|key| keys.contains(key))
    }
}

/// The actions that can't be left without a key: those to get to where keys are
/// changed, and out of anywhere.
const NEED_KEYS: [Action; 3] = [Action::Help, Action::Quit, Action::Cancel];

/// Each action's keys, as changed by the settings file.
#[derive(Clone)]
pub struct Keymap {
    bound: Vec<Bound>,
    /// The keys as last loaded or saved, to tell which are yet to be saved.
    saved: Vec<Bound>,
    /// The settings file, if changes are to be saved.
    path: Option<PathBuf>,
}

impl Default for Keymap {
    fn default() -> Self {
        let bound: Vec<_> = bindings()
            .map(|binding| Bound {
                binding,
                keys: binding.keys.to_vec(),
                chosen: false,
            })
            .collect();
        Self {
            saved: bound.clone(),
            bound,
            path: None,
        }
    }
}

impl Keymap {
    /// Read the settings file, also returning what is wrong with it, if
    /// anything. The rest of it still applies.
    pub fn load() -> (Self, Option<String>) {
        let Some(path) = crate::dirs::config().map(|dir| dir.join("keys.json")) else {
            return Default::default();
        };
        let (mut keymap, problem) = match fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Default::default(),
            Err(error) => (Self::default(), Some(error.to_string())),
        };
        let problem = problem.map(|problem| format!("{problem} (in {})", path.display()));
        keymap.path = Some(path);
        (keymap, problem)
    }

    /// Settings map action names to a key or a list of keys.
    fn parse(text: &str) -> (Self, Option<String>) {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Keys {
            One(String),
            Several(Vec<String>),
        }
        let mut keymap = Self::default();
        if text.trim().is_empty() {
            return (keymap, None);
        }
        let settings: BTreeMap<String, serde_json::Value> = match serde_json::from_str(text) {
            Ok(settings) => settings,
            Err(error) => return (keymap, Some(error.to_string())),
        };
        let mut problem = None;
        for (name, value) in settings {
            let Some(index) = keymap
                .bound
                .iter()
                .position(|bound| bound.binding.name == name)
            else {
                problem = Some(format!("no action is named {name}"));
                continue;
            };
            let binding = keymap.bound[index].binding;
            let names = match serde_json::from_value(value) {
                Ok(Keys::One(key)) => vec![key],
                Ok(Keys::Several(keys)) => keys,
                Err(_) => {
                    problem = Some(format!("{name} needs a key or a list of keys"));
                    continue;
                }
            };
            let disabled = names.is_empty();
            let mut keys = Vec::new();
            for name in names {
                let Some(key) = Key::parse(&name).filter(|key| key.assignable()) else {
                    problem = Some(format!("{name} can't be used for {}", binding.name));
                    continue;
                };
                let other = keymap
                    .bound
                    .iter()
                    .find(|other| other.chosen && other.clashes(binding, &[key]));
                if let Some(other) = other {
                    problem = Some(format!(
                        "{name} is used for both {} and {}",
                        other.binding.name, binding.name
                    ));
                } else if !keys.contains(&key) {
                    keys.push(key);
                }
            }
            if disabled || !keys.is_empty() {
                keymap.bound[index].keys = keys;
                keymap.bound[index].chosen = true;
            }
        }
        keymap.settle();
        while let Some(name) = keymap.restore_needed_key() {
            problem = Some(format!("{name} can't be left without a key"));
        }
        keymap.saved.clone_from(&keymap.bound);
        (keymap, problem)
    }

    fn choose(&mut self, index: usize, keys: Vec<Key>) {
        let bound = &mut self.bound[index];
        bound.chosen = keys != bound.binding.keys;
        bound.keys = keys;
    }

    /// Have chosen keys take precedence over other actions' defaults.
    fn settle(&mut self) {
        let chosen: Vec<_> = self
            .bound
            .iter()
            .filter(|bound| bound.chosen)
            .cloned()
            .collect();
        for bound in self.bound.iter_mut().filter(|bound| !bound.chosen) {
            bound.keys = bound.binding.keys.to_vec();
            bound.keys.retain(|key| {
                !chosen
                    .iter()
                    .any(|other| other.clashes(bound.binding, &[*key]))
            });
        }
    }

    /// Give the default keys back to an action that can't be without any,
    /// returning its name if there was one. Each time leaves fewer chosen keys,
    /// so repeating this ends.
    fn restore_needed_key(&mut self) -> Option<&'static str> {
        let index = (self.bound.iter())
            .position(|bound| bound.keys.is_empty() && NEED_KEYS.contains(&bound.binding.action))?;
        let binding = self.bound[index].binding;
        self.bound[index].chosen = false;
        for other in &mut self.bound {
            if other.chosen && other.clashes(binding, binding.keys) {
                other.keys.retain(|key| !binding.keys.contains(key));
                other.chosen = !other.keys.is_empty();
            }
        }
        self.settle();
        Some(binding.name)
    }

    /// Update the settings file with the keys changed since it was last loaded
    /// or saved, keeping the rest of it, and return its path.
    pub fn save(&mut self) -> Result<Option<&Path>, String> {
        let Some(path) = &self.path else {
            return Ok(None);
        };
        let changed = self
            .bound
            .iter()
            .zip(&self.saved)
            .filter(|(new, old)| (&new.keys, new.chosen) != (&old.keys, old.chosen))
            .map(|(new, _)| new);
        update(path, changed).map_err(|error| format!("{error} (in {})", path.display()))?;
        self.saved.clone_from(&self.bound);
        Ok(Some(path))
    }

    /// The action a key stands for in a view.
    pub fn action(&self, event: KeyEvent, (view, pane): (HelpView, HelpPane)) -> Option<Action> {
        let find = |pressed: Key| {
            self.bound
                .iter()
                .find(|Bound { binding, keys, .. }| {
                    keys.contains(&pressed)
                        && binding
                            .scopes
                            .iter()
                            .any(|scope| scope.contains(view, pane))
                })
                .map(|bound| bound.binding.action)
        };
        // Modifiers without a binding of their own are ignored.
        let ignoring = |modifiers| Key {
            code: event.code,
            modifiers,
        };
        find(Key::pressed(event))
            .or_else(|| find(ignoring(event.modifiers & KeyModifiers::SHIFT)))
            .or_else(|| find(ignoring(KeyModifiers::NONE)))
    }

    fn bound(&self, action: Action) -> &Bound {
        self.bound
            .iter()
            .find(|bound| bound.binding.action == action)
            .expect("every action has a binding")
    }

    fn bound_mut(&mut self, action: Action) -> &mut Bound {
        self.bound
            .iter_mut()
            .find(|bound| bound.binding.action == action)
            .expect("every action has a binding")
    }

    pub fn same(&self, other: &Self) -> bool {
        let keys = |keymap: &Self| -> Vec<_> {
            let bound = keymap.bound.iter();
            bound.map(|bound| bound.keys.clone()).collect()
        };
        keys(self) == keys(other)
    }

    /// How many keys an action has.
    pub fn count(&self, action: Action) -> usize {
        self.bound(action).keys.len()
    }

    /// An action's keys for the help cursor to choose from, the last choice
    /// being to add one.
    pub fn choices(&self, action: Action, cursor: usize) -> Vec<Part> {
        let keys = &self.bound(action).keys;
        let mut parts = Vec::new();
        for (index, key) in keys.iter().enumerate() {
            if index > 0 {
                parts.push(Part::new("/", Mark::None));
            }
            let mark = if index == cursor {
                Mark::Cursor
            } else {
                Mark::None
            };
            parts.push(Part::new(key.to_string(), mark));
        }
        if parts.is_empty() {
            parts.push(Part::new("none", Mark::None));
        }
        parts.push(Part::new("  ", Mark::None));
        let mark = if cursor == keys.len() {
            Mark::Cursor
        } else {
            Mark::None
        };
        parts.push(Part::new("+", mark));
        parts
    }

    /// The label of a button that an action's key presses too.
    pub fn button(&self, action: Action, text: &str) -> String {
        match self.hint(&[action]).as_str() {
            "" => format!("[{text}] "),
            key => format!("[{key} {text}] "),
        }
    }

    /// An action's key in brackets, following a label for what it acts on.
    pub fn tag(&self, action: Action) -> String {
        match self.hint(&[action]).as_str() {
            "" => String::new(),
            key => format!(" [{key}]"),
        }
    }

    /// How to cancel what is loading, following text that says so.
    pub fn cancels(&self) -> String {
        match self.hint(&[Action::Cancel]).as_str() {
            "" => String::new(),
            key => format!(" {key} cancels"),
        }
    }

    /// Advice to press an action's key, following other text, or nothing
    /// if it has none.
    pub fn advice(&self, action: Action, purpose: &str) -> String {
        match self.label(action).as_str() {
            "" => String::new(),
            keys => format!(" Press {keys} to {purpose}."),
        }
    }

    /// All of an action's keys.
    pub fn label(&self, action: Action) -> String {
        join(self.bound(action).keys.iter().copied())
    }

    /// The main keys of actions described together, for a one-line hint.
    pub fn hint(&self, actions: &[Action]) -> String {
        let labels: Vec<_> = actions
            .iter()
            .filter_map(|&action| {
                let keys = &self.bound(action).keys;
                // The paging keys go without saying beside another key.
                let main = keys.iter().filter(|key| !key.pages());
                let first = main.clone().next().or(keys.first())?;
                // Both ways to move are worth a mention.
                let other = main
                    .filter(|key| first.is_arrow() && !key.is_arrow())
                    .take(1);
                Some(join([first].into_iter().chain(other).copied()))
            })
            .collect();
        if labels.iter().any(|label| label.contains('/')) {
            return labels.join(" ");
        }
        // Name a modifier that all share only once.
        let shift = "Shift-";
        if labels.len() > 1 && labels.iter().all(|label| label.starts_with(shift)) {
            return format!("{shift}{}", labels.join("/").replace(shift, ""));
        }
        labels.join("/")
    }

    pub fn help_rows(&self, view: HelpView, pane: HelpPane) -> Vec<HelpRow> {
        let describe = |help: &'static [(Scope, &'static str)]| {
            help.iter()
                .find(|(scope, _)| scope.contains(view, pane))
                .map(|(_, text)| *text)
        };
        let text = |text| HelpRow {
            action: None,
            cell: None,
            text,
            heading: false,
        };
        let heading = |title| HelpRow {
            heading: true,
            ..text(title)
        };
        let action = |binding: &'static Binding| {
            let keys = match self.label(binding.action) {
                none if none.is_empty() => "none".into(),
                keys => keys,
            };
            Some(HelpRow {
                action: Some(binding.action),
                cell: Some(vec![Part::new(keys, Mark::None)]),
                ..text(describe(binding.help)?)
            })
        };
        // The menu of the selected row's actions comes last among them.
        let items = item_actions::of((view, pane));
        let mut selected: Vec<_> = items.iter().map(|item| item.action).collect();
        if !items.is_empty() {
            selected.push(Action::Menu);
        }
        let mut rows = Vec::new();
        for row in ROWS {
            match row {
                Row::Selected if selected.is_empty() => {}
                Row::Selected => {
                    rows.push(text(""));
                    rows.push(heading("Selected row"));
                    let selected = selected.iter().map(|&action| self.bound(action).binding);
                    rows.extend(selected.filter_map(action));
                }
                Row::Heading(title) => rows.push(heading(title)),
                Row::Text(scope, note) => {
                    rows.extend(scope.contains(view, pane).then(|| text(note)));
                }
                Row::Other(input, help) => rows.extend(describe(help).map(|note| HelpRow {
                    cell: Some(vec![Part::new(*input, Mark::None)]),
                    ..text(note)
                })),
                Row::Keys(binding) if selected.contains(&binding.action) => {}
                Row::Keys(binding) => rows.extend(action(binding)),
            }
        }
        rows
    }
}

/// Write the actions' keys to the settings file, leaving out defaults.
fn update<'a>(path: &Path, changed: impl Iterator<Item = &'a Bound>) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // Sessions take turns using a file of its own, as saving replaces the
    // settings file.
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    // Read it again under the lock, as another session may have changed it.
    let text = match fs::read_to_string(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        text => text?,
    };
    let mut settings: serde_json::Map<String, serde_json::Value> = if text.trim().is_empty() {
        Default::default()
    } else {
        serde_json::from_str(&text)?
    };
    for bound in changed {
        let mut names: Vec<_> = bound.keys.iter().filter_map(|key| key.name()).collect();
        if !bound.chosen {
            settings.remove(bound.binding.name);
        } else if names.len() == 1 {
            settings.insert(bound.binding.name.into(), names.remove(0).into());
        } else {
            settings.insert(bound.binding.name.into(), names.into());
        }
    }
    let text = serde_json::to_string_pretty(&settings)? + "\n";
    replace(path, &text)
}

/// Replace a file's contents, keeping the old ones if writing fails.
fn replace(path: &Path, text: &str) -> io::Result<()> {
    // Keep a link to settings stored elsewhere, such as with other dotfiles.
    let target = match fs::canonicalize(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => path.to_owned(),
        target => target?,
    };
    let parent = target
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut new = tempfile::NamedTempFile::new_in(parent)?;
    if let Ok(metadata) = fs::metadata(&target) {
        new.as_file().set_permissions(metadata.permissions())?;
    }
    new.write_all(text.as_bytes())?;
    new.as_file().sync_all()?;
    new.persist(target)?;
    Ok(())
}

/// A row of the interactive help, as shown.
#[derive(Clone)]
pub struct HelpRow {
    /// The action whose keys the row lists, if any.
    pub action: Option<Action>,
    /// The keys or other input described, except in headings and notes.
    pub cell: Option<Vec<Part>>,
    pub text: &'static str,
    pub heading: bool,
}

/// A stretch of text among the keys of a help row.
#[derive(Clone)]
pub struct Part {
    pub text: String,
    pub mark: Mark,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    None,
    /// What Enter acts on.
    Cursor,
    /// Another choice beside the cursor's.
    Choice,
    /// A change already made.
    Done,
}

impl Part {
    fn new(text: impl Into<String>, mark: Mark) -> Self {
        Self {
            text: text.into(),
            mark,
        }
    }
}

fn join(keys: impl IntoIterator<Item = Key>) -> String {
    keys.into_iter()
        .map(|key| key.to_string())
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(not(windows))]
    fn ctrl_alt_keys_are_told_apart_from_plain_ones() {
        let modifiers = KeyModifiers::CONTROL | KeyModifiers::ALT;
        let pressed = Key::pressed(KeyEvent::new(KeyCode::Char('b'), modifiers));
        assert_ne!(pressed, char('b'));
        assert_eq!(pressed.name().as_deref(), Some("ctrl-alt-b"));
        assert_eq!(Key::parse("ctrl-alt-b"), Some(pressed));
    }

    #[test]
    fn shift_is_rejected_where_it_would_be_ignored() {
        for name in ["shift-space", "shift-1", "ctrl-shift-space"] {
            assert_eq!(Key::parse(name), None, "{name}");
        }
        assert_eq!(Key::parse("shift-x"), Some(char('X')));
        assert!(Key::parse("shift-tab").is_some());
        assert!(Key::parse("shift-left").is_some());
    }

    #[test]
    fn saving_keys_preserves_an_existing_temporary_filename() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("keys.json");
        let other = directory.path().join("keys.json.new");
        fs::write(&other, "unrelated contents").unwrap();

        replace(&path, "{}").unwrap();

        assert_eq!(fs::read_to_string(&other).unwrap(), "unrelated contents");
        assert_eq!(fs::read_to_string(&path).unwrap(), "{}");
    }

    #[test]
    fn a_failed_save_keeps_the_settings() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("keys.json");
        let old = "{\"hide\": \"ctrl-e\"}";
        fs::write(&path, old).unwrap();
        let blocker = directory.path().join("keys.lock");
        // A directory in place of the lock prevents saving.
        fs::create_dir(&blocker).unwrap();
        let keymap = Keymap::default();
        let bound = Bound {
            chosen: true,
            ..keymap.bound(Action::Copy).clone()
        };
        assert!(update(&path, [&bound].into_iter()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), old);

        fs::remove_dir(&blocker).unwrap();
        update(&path, [&bound].into_iter()).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("ctrl-e") && saved.contains(bound.binding.name));
    }

    #[test]
    fn a_change_that_failed_to_save_is_saved_with_the_next_one() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("keys.json");
        // A directory in place of the lock prevents saving.
        let blocker = directory.path().join("keys.lock");
        fs::create_dir(&blocker).unwrap();
        let mut keymap = Keymap {
            path: Some(path.clone()),
            ..Keymap::default()
        };
        let mut change = |action, key| {
            let bound = keymap.bound_mut(action);
            bound.keys = vec![key];
            bound.chosen = true;
            keymap.save().is_ok()
        };
        assert!(!change(Action::Copy, key(KeyCode::F(5))));
        fs::remove_dir(&blocker).unwrap();
        assert!(change(Action::Github, key(KeyCode::F(6))));
        let (saved, _) = Keymap::parse(&fs::read_to_string(&path).unwrap());
        assert_eq!(saved.bound(Action::Copy).keys, [key(KeyCode::F(5))]);
        assert_eq!(saved.bound(Action::Github).keys, [key(KeyCode::F(6))]);
    }

    #[test]
    fn keys_bound_to_closing_help_close_it() {
        use ratatui::{backend::TestBackend, Terminal};

        let mut app = App::new(Vec::new());
        let (keys, problem) = Keymap::parse("{\"help\": \"?\", \"search-backward\": \"ctrl-b\"}");
        assert_eq!(problem, None);
        app.keys = keys;
        app.open_help();
        let mut terminal = Terminal::new(TestBackend::new(200, 20)).unwrap();
        // Drawing selects the first action.
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let screen = terminal.backend().to_string();
        assert!(screen.contains("+ add"), "{screen}");
        assert!(!screen.contains("? explain"), "{screen}");
        let press = crossterm::event::Event::Key(KeyEvent::from(KeyCode::Char('?')));
        crate::input::handle(press, &mut app);
        assert!(app.help.is_none());
    }

    #[test]
    fn settings_cannot_leave_help_or_quit_without_a_key() {
        for text in [
            r#"{"github": "h"}"#,
            r#"{"copy": "q"}"#,
            r#"{"help": []}"#,
            // Giving Quit its key back takes the one that Help has.
            r#"{"help": "q", "github": "h"}"#,
        ] {
            let (keymap, problem) = Keymap::parse(text);
            assert!(problem.is_some(), "{text}");
            for action in NEED_KEYS {
                assert!(keymap.count(action) > 0, "{text}: {action:?}");
            }
            assert_eq!(keymap.bound(Action::Github).keys, [char('O')], "{text}");
        }
        let (keymap, problem) = Keymap::parse(r#"{"github": "h", "help": "f1"}"#);
        assert_eq!(problem, None);
        assert_eq!(keymap.bound(Action::Github).keys, [char('h')]);
    }

    #[test]
    fn a_blank_settings_file_is_not_a_problem() {
        assert!(Keymap::parse("\n").1.is_none());
    }
}
