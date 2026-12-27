//! The keys each view offers, as listed by the interactive help.

use crate::app::Mode;

/// The session a help screen describes.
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

/// The sessions and panes a key description applies to.
#[derive(Clone, Copy)]
struct Scope {
    views: u16,
    panes: u8,
}

impl Scope {
    fn contains(self, view: HelpView, pane: HelpPane) -> bool {
        self.views & view_bit(view) != 0 && self.panes & pane_bit(pane) != 0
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

/// A key and its descriptions; the first scope containing the help screen's
/// session and pane applies, and a row without one is omitted there. Rows
/// without a key are shown verbatim.
type HelpRow = (&'static str, &'static [(Scope, &'static str)]);

const AUTHOR_BADGES: &str =
    "  Author badges: +꩜ Codex  +❋ Claude Code  +✦ Gemini  +N other coauthors";

const HELP_ROWS: &[HelpRow] = &[
    ("", &[(anywhere(EVERY_VIEW), "Navigation")]),
    (
        "↑/k, ↓/j",
        &[
            (list(LOG | REFLOG | BLAME | STASH), "previous / next"),
            (list(BISECT), "select a commit or range"),
            (on(DETAILED, SHOW | STATUS), "move cursor"),
            (list(FILE), "previous / next line"),
            (list(BRANCHES), "select a branch or shared ancestor"),
            (list(PAGERS), "move cursor"),
            (list(SEARCHES), "previous / next result or group"),
        ],
    ),
    (
        "Mouse wheel",
        &[
            (list(PAGERS), "scroll up / down"),
            (
                list(SEARCHES),
                "scroll; click to focus, click focused item again to act",
            ),
        ],
    ),
    ("Page Up/b", &[(anywhere(EVERY_VIEW), "page up")]),
    ("Page Down/Space/f", &[(anywhere(EVERY_VIEW), "page down")]),
    (
        ":number",
        &[(list(BLAME | FILE | GITHUB_FILE), "jump to a source line")],
    ),
    (
        "←/→",
        &[
            (list(BISECT), "focus a commit gap"),
            (list(BLAME | FILE), "pan source text"),
            (list(FILES), "pan path"),
            (
                list(GREP | GITHUB_SEARCH),
                "select fold target; at last target, → pans and ← pans back",
            ),
            (
                show(DETAILED),
                "pan; choose folder or file on summary paths",
            ),
            (status(DETAILED), "pan"),
        ],
    ),
    (
        "S",
        &[
            (list(BLAME | FILE), "toggle line wrapping"),
            (show(DETAILED), "toggle line wrapping"),
        ],
    ),
    (
        "Shift-←/→",
        &[
            (anywhere(LOG | BISECT), "previous / next commit"),
            (list(RANGE_DIFF), "previous / next commit"),
            (anywhere(REFLOG), "previous / next reflog entry"),
            (anywhere(BLAME), "previous / next commit chunk"),
            (anywhere(STASH), "previous / next stash"),
        ],
    ),
    ("[, ]", &[(show(DETAILED), "previous / next changed file")]),
    ("+, -", &[(show(DETAILED), "more / fewer context lines")]),
    // Show links nothing in stash messages.
    (
        "Click link",
        &[(show(DETAILED & !STASH), "follow a commit or open a link")],
    ),
    (
        "g/<, G/>",
        &[(anywhere(EVERY_VIEW), "top / bottom (also Home/End)")],
    ),
    ("", &[(anywhere(EVERY_VIEW), "")]),
    (
        "a/d/r/x/s",
        &[(list(LOG | BISECT), "toggle author/date/refs/hash/subject")],
    ),
    (
        "a/d/x",
        &[
            (list(BLAME), "toggle author/date/hash"),
            (list(FILE), "show author/date/hash; enable line history"),
        ],
    ),
    ("d", &[(list(BRANCHES), "show / hide dates")]),
    (
        "",
        &[(
            list(BISECT),
            "  HEAD checked out   ! culprit   ? possible culprit",
        )],
    ),
    ("a/d", &[(list(STASH), "toggle author/date")]),
    ("", &[(list(LOG | BLAME), AUTHOR_BADGES)]),
];

/// Keys listed after those acting on the selected row.
const VIEW_HELP_ROWS: &[HelpRow] = &[
    ("", &[(anywhere(EVERY_VIEW), "Views and search")]),
    (
        ":command",
        &[(
            anywhere(EVERY_VIEW),
            "open a glog command (e.g. :grep TODO; :help lists them); Esc returns",
        )],
    ),
    ("V", &[(anywhere(EVERY_VIEW), "open the view menu")]),
    (
        "W",
        &[
            (
                on(LOG | REFLOG | BISECT | STASH, LIST | SHOW),
                "toggle watch",
            ),
            (list(BRANCHES | FILES), "toggle watch"),
        ],
    ),
    // Stashes and working tree changes have no GitHub commit page.
    (
        "O",
        &[(
            list(DETAILED & !(LOG | STASH | BLAME)),
            "open commit on GitHub",
        )],
    ),
    (
        "B",
        &[
            (list(BLAME), "hide blame columns"),
            (status(DETAILED), "open bisect graph, when bisecting"),
        ],
    ),
    (
        "Enter",
        &[
            (list(REFLOG), "open commit"),
            (list(BISECT), "open commit / expand focused gap"),
            (list(STASH), "open stash"),
            (list(GITHUB_SEARCH), "open remote file / fold group"),
        ],
    ),
    (
        "z",
        &[
            (
                list(REFLOG),
                "fold rebase, rebase chain, amend chain, or visits",
            ),
            (list(BISECT), "expand / collapse a commit gap"),
            (
                list(GITHUB_SEARCH),
                "fold file or folder highlighted by the path cursor",
            ),
        ],
    ),
    (
        "",
        &[(
            list(REFLOG),
            "At a chain head: rebases / latest steps / folded chain",
        )],
    ),
    (
        "Z",
        &[
            (list(LOG), "expand / fold all merges"),
            (list(RANGE_DIFF), "expand / fold all changes"),
            (list(SEARCHES), "expand / fold all files and folders"),
        ],
    ),
    (
        "t / T",
        &[(
            list(GITHUB_SEARCH),
            "hide selected extension / clear filters",
        )],
    ),
    (
        "T",
        &[
            (list(LOG), "clear commit type filters"),
            (show(DETAILED), "clear file filters"),
            (list(FILES | GREP), "clear extension filters"),
        ],
    ),
    (
        "click gap",
        &[(
            list(BISECT),
            "focus a commit count; click again or Enter/z expands / collapses",
        )],
    ),
    (
        "click path",
        &[(
            show(DETAILED),
            "focus folder or file on summaries; click again to fold",
        )],
    ),
    (
        "click filter",
        &[(
            show(DETAILED),
            "toggle file category; summary totals follow visible files",
        )],
    ),
    ("M", &[(list(LOG), "hide / show merge commits")]),
    ("L", &[(list(BLAME | FILE), "toggle line numbers")]),
    (
        "Backspace",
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
                "return to GitHub search results, if opened from search (also Esc)",
            ),
            (
                list(RANGE_DIFF),
                "return to the previous view, if any (also Esc)",
            ),
            (list(BRANCHES), "return here from a branch Log"),
        ],
    ),
    (
        "e",
        &[
            (list(GITHUB_SEARCH), "open selected result on GitHub"),
            (list(GITHUB_FILE), "open selected line on GitHub"),
        ],
    ),
    (
        "C",
        &[(
            on(DETAILED, SHOW | STATUS),
            "toggle code / all-line statistics in summaries",
        )],
    ),
    (
        "U",
        &[(
            on(DETAILED, SHOW | STATUS),
            "cycle line, Unicode word, and character statistics",
        )],
    ),
    (
        "s",
        &[(on(DETAILED, SHOW | STATUS), "toggle file summary / patch")],
    ),
    (
        "Escape",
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
    (
        "Tab",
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
    // Status has no search.
    (
        "/, ?",
        &[(
            on(EVERY_VIEW, LIST | SHOW),
            "search forward / backward (Ctrl-R toggles regex in prompt)",
        )],
    ),
    (
        "n, N",
        &[(on(EVERY_VIEW, LIST | SHOW), "repeat / reverse search")],
    ),
    ("Ctrl-L", &[(anywhere(EVERY_VIEW), "redraw the screen")]),
    ("", &[(anywhere(EVERY_VIEW), "")]),
    ("h", &[(anywhere(EVERY_VIEW), "close help")]),
    ("q", &[(anywhere(EVERY_VIEW), "quit glog (or close help)")]),
    ("", &[(list(BRANCHES), "")]),
    (
        "",
        &[(list(BRANCHES), "  Refs use the same decorations as Log.")],
    ),
    (
        "",
        &[(
            list(BRANCHES),
            "  Branches at the same commit share a node.",
        )],
    ),
    (
        "",
        &[(
            list(BRANCHES),
            "  Remote ranges replace the local branch in branching-point resolution.",
        )],
    ),
    (
        "",
        &[(
            list(BRANCHES),
            "  Patch summaries count distinct equivalent patches on shown branches.",
        )],
    ),
    (
        "",
        &[(
            list(BRANCHES),
            "  Shared commits, merges, and empty commits do not count.",
        )],
    ),
    (
        "",
        &[(
            list(BRANCHES),
            "  PR badges load using gh authentication; click a badge or e to open.",
        )],
    ),
    (
        "",
        &[(
            list(BRANCHES),
            "  Badges match the remote branch that git push targets.",
        )],
    ),
    (
        "",
        &[(
            list(BRANCHES),
            "  Dates show the latest ref update, or the commit date.",
        )],
    ),
    (
        "",
        &[(
            list(BRANCHES),
            "  The remote default tip is labelled, e.g. origin/main.",
        )],
    ),
    (
        "",
        &[(
            list(BRANCHES),
            "  ◆ current branch   ● local branch   ○ remote tip",
        )],
    ),
    (
        "",
        &[(list(BRANCHES), "  ● shared ancestor (where histories meet)")],
    ),
    (
        "",
        &[(list(BRANCHES), "  Merged branches open their full history.")],
    ),
    (
        "",
        &[(
            list(BRANCHES),
            "  Merged tips alone do not cut off other Logs.",
        )],
    ),
];

pub fn help_text(view: HelpView, pane: HelpPane) -> String {
    let rows = |rows: &[HelpRow]| -> Vec<String> {
        rows.iter()
            .filter_map(|(key, texts)| {
                let (_, text) = texts.iter().find(|(scope, _)| scope.contains(view, pane))?;
                Some(help_row(key, text))
            })
            .collect()
    };
    let mut lines = rows(HELP_ROWS);
    lines.extend(item_help(view, pane));
    lines.extend(rows(VIEW_HELP_ROWS));
    lines.join("\n")
}

fn help_row(key: &str, text: &str) -> String {
    if key.is_empty() {
        text.to_owned()
    } else {
        format!("  {key:<18}{text}")
    }
}

/// The keys acting on the selected row, where rows have such actions.
fn item_help(view: HelpView, pane: HelpPane) -> Vec<String> {
    let actions = match (view, pane) {
        _ if show(DETAILED).contains(view, pane) => crate::item_actions::SHOW,
        _ if status(DETAILED).contains(view, pane) => crate::item_actions::STATUS,
        (HelpView::Blame, HelpPane::List) => crate::item_actions::BLAME,
        (HelpView::File, HelpPane::List) => crate::item_actions::FILE,
        (HelpView::Grep, HelpPane::List) => crate::item_actions::GREP,
        (HelpView::Files, HelpPane::List) => crate::item_actions::FILES,
        (HelpView::Log, HelpPane::List) => crate::item_actions::LOG,
        (HelpView::Branches, HelpPane::List) => crate::item_actions::BRANCHES,
        (HelpView::RangeDiff, HelpPane::List) => crate::item_actions::RANGE_DIFF_PAIRS,
        _ => return Vec::new(),
    };
    let stash = matches!(view, HelpView::Stash);
    let mut lines = vec!["Selected row".to_owned()];
    lines.extend(
        actions
            .iter()
            .filter_map(|action| Some(help_row(&action.key_label(), (action.help)(stash)?))),
    );
    lines.push(help_row(
        ".",
        if matches!((view, pane), (HelpView::Log, HelpPane::List)) {
            "open a menu of these and of branches leaving here (also right-click)"
        } else {
            "open a menu of these actions (also right-click)"
        },
    ));
    lines.push(String::new());
    lines
}
