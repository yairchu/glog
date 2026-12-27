//! The keys each view offers: what they do, and how the interactive help
//! lists them.

use crate::{
    app::{App, History, Mode},
    item_actions,
    log_format::Field,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::Deserialize;
use std::{collections::BTreeMap, fmt, fs, io};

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
    fn pressed(event: KeyEvent) -> Self {
        let mut modifiers =
            event.modifiers & (KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT);
        let mut code = event.code;
        match &mut code {
            KeyCode::Char(c) => {
                // The character itself tells whether Shift is held.
                modifiers.remove(KeyModifiers::SHIFT);
                // Windows reports AltGr as Ctrl+Alt.
                if modifiers == KeyModifiers::CONTROL | KeyModifiers::ALT {
                    modifiers = KeyModifiers::NONE;
                }
                // Terminals can't tell Ctrl-X from Ctrl-Shift-X.
                if modifiers == KeyModifiers::CONTROL {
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
        Some(Self::pressed(KeyEvent::new(code, modifiers)))
    }

    /// Whether the key can be given to an action. Ctrl-C can't, so that no
    /// settings can prevent quitting.
    fn assignable(self) -> bool {
        self != ctrl('c')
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
    /// A heading or note, shown verbatim.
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
/// Where rows have a menu of actions.
const IN_ITEMS: &[Scope] = &[
    list(LOG | BLAME | FILE | BRANCHES | RANGE_DIFF | GREP | FILES),
    on(EVERY_VIEW, SHOW | STATUS),
];
const FILTERABLE: &[Scope] = &[list(LOG | SEARCHES), show(EVERY_VIEW)];

const AUTHOR_BADGES: &str =
    "  Author badges: +꩜ Codex  +❋ Claude Code  +✦ Gemini  +N other coauthors";

/// Every action with its keys, in the order that help lists them.
const ROWS: &[Row] = &[
    text(anywhere(EVERY_VIEW), "Navigation"),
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
                "select the fold target to the left, or pan back",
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
                "select the fold target to the right; at the last one, pan",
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
    text(anywhere(EVERY_VIEW), ""),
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
    text(list(LOG | BLAME), AUTHOR_BADGES),
    Row::Selected,
    text(anywhere(EVERY_VIEW), "Views and search"),
    bind(
        Action::Command,
        "command",
        &[char(':')],
        EVERYWHERE,
        &[
            (
                list(BLAME | FILE | GITHUB_FILE),
                "type a line number to jump to, or a glog command (help lists them)",
            ),
            (
                anywhere(EVERY_VIEW),
                "type a glog command, such as grep TODO (help lists them)",
            ),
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
        IN_ITEMS,
        &[
            (
                list(BRANCHES),
                "copy branch name, or a shared ancestor's hash",
            ),
            (list(FILE | GREP | FILES), "copy path"),
            (status(DETAILED), "copy path, or a commit's hash"),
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
        "At a chain head: rebases / latest steps / folded chain",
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
            (
                list(BRANCHES),
                "open branch PR on GitHub (current branch first for shared tips)",
            ),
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
            (list(LOG), "return after following a commit link / cancel"),
            (
                show(LOG),
                "return after following a commit link / return to Log / cancel",
            ),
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
            (
                list(BRANCHES),
                "cancel range-diff loading / return here from a branch Log / cancel",
            ),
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
        &[(
            SEARCHABLE,
            "search forward (Ctrl-R toggles regex in prompt)",
        )],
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
            "range-diff with the stored remote counterpart (current branch first at shared tips)",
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

/// Each action's keys, as changed by the settings file.
#[derive(Clone)]
pub struct Keymap {
    bound: Vec<Bound>,
}

impl Default for Keymap {
    fn default() -> Self {
        Self {
            bound: bindings()
                .map(|binding| Bound {
                    binding,
                    keys: binding.keys.to_vec(),
                    chosen: false,
                })
                .collect(),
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
        let (keymap, problem) = match fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Default::default(),
            Err(error) => (Self::default(), Some(error.to_string())),
        };
        let problem = problem.map(|problem| format!("{problem} (in {})", path.display()));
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
        (keymap, problem)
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

    pub fn help_text(&self, view: HelpView, pane: HelpPane) -> String {
        let describe = |help: &'static [(Scope, &'static str)]| {
            help.iter()
                .find(|(scope, _)| scope.contains(view, pane))
                .map(|(_, text)| *text)
        };
        let describe_keys = |binding: &'static Binding| {
            let text = describe(binding.help)?;
            Some(format!("  {:<18}{text}", self.label(binding.action)))
        };
        // The menu of the selected row's actions comes last among them.
        let items = item_actions::of((view, pane));
        let mut selected: Vec<_> = items.iter().map(|item| item.action).collect();
        if !items.is_empty() {
            selected.push(Action::Menu);
        }
        let mut lines = Vec::new();
        for row in ROWS {
            match row {
                Row::Selected if selected.is_empty() => {}
                Row::Selected => {
                    lines.push("Selected row".to_owned());
                    let selected = selected.iter().map(|&action| self.bound(action).binding);
                    lines.extend(selected.filter_map(describe_keys));
                    lines.push(String::new());
                }
                Row::Text(scope, text) => {
                    lines.extend(scope.contains(view, pane).then(|| (*text).to_owned()));
                }
                Row::Other(input, help) => {
                    lines.extend(describe(help).map(|text| format!("  {input:<18}{text}")));
                }
                Row::Keys(binding) if selected.contains(&binding.action) => {}
                Row::Keys(binding) => lines.extend(describe_keys(binding)),
            }
        }
        lines.join("\n")
    }
}

fn join(keys: impl IntoIterator<Item = Key>) -> String {
    keys.into_iter()
        .map(|key| key.to_string())
        .collect::<Vec<_>>()
        .join("/")
}
