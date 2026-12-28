//! What actions do, in more words than their row of the help has room for.

use super::{Action, HelpPane, HelpView};
use crate::log_format::{agent_legend, Field};
use ratatui::text::{Line, Span, Text};

const PROMPT: &str = "It ignores case unless you type a capital letter. While typing, Ctrl-R \
                      switches to regular expressions, and ↑ brings back earlier searches.";
const FILE_HISTORY: &str = "That turns the file into a blame, which can take a moment to load.";
const SHARED_ROW: &str = "If several branches share this row, it prefers the current one.";
const EDITOR: &str = "It uses $VISUAL, or else $EDITOR.";

/// Explain an action as it works in the given session and pane. Keys can be
/// changed, so the text names other actions rather than their keys.
pub fn details(action: Action, view: HelpView, pane: HelpPane) -> Text<'static> {
    match (action, view) {
        (Action::Toggle(Field::Author), HelpView::Log | HelpView::Blame) => author().into(),
        _ => explain(action, view, pane).into(),
    }
}

fn explain(action: Action, view: HelpView, pane: HelpPane) -> String {
    use HelpPane::{List, Show, Status};
    use HelpView::*;
    match action {
        Action::Up | Action::Down => {
            let row = if action == Action::Up {
                "above"
            } else {
                "below"
            };
            match (pane, view) {
                (Show | Status, _) => format!(
                    "Moves to the line {row}. Other actions, such as blame, edit and fold, use the \
                     line or file that the cursor is on."
                ),
                (List, Grep | Files | GithubSearch) => format!(
                    "Moves to the row {row}, which can be a result, or a file or folder that \
                     groups them."
                ),
                (List, Branches) => format!(
                    "Moves to the row {row}: a branch, or an ancestor where branches meet."
                ),
                (List, Blame | File | RangeDiff | GithubFile) => {
                    format!("Moves to the line {row}.")
                }
                (List, _) => format!(
                    "Moves to the row {row}, skipping commits that are folded or hidden by a filter."
                ),
            }
        }
        Action::PageUp | Action::PageDown => match (pane, view) {
            (List, Log | Reflog | Bisect | Stash | Branches | Detail) => "Moves by 20 rows.".into(),
            _ => "Moves by one screen.".into(),
        },
        Action::Top => match (pane, view) {
            (List, Log | Reflog | Stash) => "Goes to the first row, usually the newest.".into(),
            _ => "Goes to the start.".into(),
        },
        Action::Bottom => match (pane, view) {
            (List, Log | Reflog | Stash) => "Goes to the last row, usually the oldest.".into(),
            _ => "Goes to the end.".into(),
        },
        Action::Left | Action::Right => match (pane, view) {
            (List, Bisect) => "Runs of commits between the tested ones are shown as a count, \
                               called a gap. This chooses a gap next to the selected commit, which \
                               open or fold then expands."
                .into(),
            (List, Grep | GithubSearch) => {
                "Chooses a folder in the path, so that fold closes that \
                                            folder rather than the file. Past the last one, it \
                                            scrolls long lines sideways."
                    .into()
            }
            (Show, _) => "Scrolls long lines sideways. On a file in the summary, it chooses part \
                          of the path instead, so that fold and hide act on a whole folder."
                .into(),
            _ => "Scrolls long lines sideways.".into(),
        },
        Action::Wrap => "Continues long lines on the next row instead of cutting them off. Show \
                         and Blame each remember their own setting."
            .into(),
        Action::PreviousEntry => match (pane, view) {
            (_, RangeDiff) => "Jumps up to the previous commit.".into(),
            (Status, _) => "Your uncommitted changes come before all commits, so there is nothing \
                            to go to from here."
                .into(),
            (_, Blame | File) => "Jumps up to the previous run of lines that another commit last \
                                  changed."
                .into(),
            (Show, Stash) => "Opens the stash above this one in the list, a newer one.".into(),
            (Show, _) => "Opens the entry above this one in the list, usually a newer commit, \
                          without going back to the list."
                .into(),
            (List, _) => "Selects the entry above, usually a newer one. In Show, the same key \
                          opens it directly."
                .into(),
        },
        Action::NextEntry => match (pane, view) {
            (_, RangeDiff) => "Jumps down to the next commit.".into(),
            (Status, _) => "Opens the newest commit.".into(),
            (_, Blame | File) => "Jumps down to the next run of lines that another commit last \
                                  changed."
                .into(),
            (Show, Stash) => "Opens the stash below this one in the list, an older one.".into(),
            (Show, _) => "Opens the entry below this one in the list, usually an older commit, \
                          without going back to the list."
                .into(),
            (List, _) => "Selects the entry below, usually an older one. In Show, the same key \
                          opens it directly."
                .into(),
        },
        Action::PreviousFile => "Jumps up to where the previous file's changes start.".into(),
        Action::NextFile => "Jumps down to where the next file's changes start.".into(),
        Action::MoreContext => "Shows one more unchanged line around each change. Other commits \
                                you open use the new number too, until you quit."
            .into(),
        Action::LessContext => "Shows one unchanged line less around each change. Other commits \
                                you open use the new number too, until you quit."
            .into(),
        Action::Toggle(field) => toggle(field, view),
        Action::Command => {
            let line = if matches!(view, Blame | File | GithubFile) && matches!(pane, List) {
                "Type a number to jump to that line. "
            } else {
                ""
            };
            format!(
                "{line}Opens anything glog can show: for example log --author=Alex, grep TODO, \
                 blame FILE, a file's path, or a GitHub link.\nTab completes what you type, ↑ \
                 brings back earlier commands, and help lists them all."
            )
        }
        Action::ViewMenu => {
            "Switches between Status and Log, Branches, Stashes, Reflog and Files, \
                             Bisect while bisecting, and the last commands you opened. Each one keeps your place."
                .into()
        }
        Action::Watch => {
            let changes = if matches!(view, Log) {
                " Unless the Log is limited to a revision or path, it also gets a row for your \
                 uncommitted changes."
            } else {
                ""
            };
            format!(
                "Keeps the view up to date when the repository changes. glog checks every second, \
                 or less often while the terminal is in the background.{changes}"
            )
        }
        Action::Github => match pane {
            Show => {
                "Opens the commit in your browser, at the selected file and line. This needs a \
                     GitHub remote, and the commit has to be pushed."
                    .into()
            }
            _ => {
                "Opens the commit in your browser. This needs a GitHub remote, and the commit has \
                  to be pushed."
                    .into()
            }
        },
        Action::FileHistory => match (pane, view) {
            (List, Blame | File) => "Opens a Log with only the commits that changed this file, up \
                                     to the version shown."
                .into(),
            (List, Grep) => "Opens a Log with only the commits that changed this file or folder. \
                             If you searched a revision, it goes up to that one."
                .into(),
            (List, _) => {
                "Opens a Log with only the commits that changed this file or folder.".into()
            }
            (Show, _) => {
                "Opens a Log with only the commits that changed this file, up to this one. In \
                     the summary, with a folder of the path chosen, it covers that folder."
                    .into()
            }
            (Status, _) => "Opens a Log with only the commits that changed this file.".into(),
        },
        Action::Blame => match view {
            Grep if matches!(pane, List) => "Opens the file at this match, showing which commit \
                                             last changed each line."
                .into(),
            Files if matches!(pane, List) => {
                "Opens the file, showing which commit last changed each line.".into()
            }
            _ => {
                "Shows which commit last changed each line of this file, starting at the selected \
                  line. For a deleted line, it opens the version from before this commit."
                    .into()
            }
        },
        Action::BlameColumns => match view {
            File => "Shows the commit, date and author that last changed each line. Loading them \
                     can take a moment."
                .into(),
            _ => "Hides the commit, date and author, leaving only the file's text.".into(),
        },
        Action::BlameStatus => "Shows which commit last changed each line of this file, starting \
                                at the selected line."
            .into(),
        Action::Bisect => "Shows how far git bisect has narrowed down the history, with the \
                           commits tested so far. It only works during a bisect, and doesn't \
                           change it."
            .into(),
        Action::OpenFile => "Opens the whole file as of this commit at the selected line, rather \
                             than only the changes. For a deleted line, it opens the version from \
                             before the commit."
            .into(),
        Action::Open => open(view, pane),
        Action::Switch => match view {
            Grep | Files | GithubSearch => open(view, pane),
            _ => "Goes back and forth between the list and the entry selected in it.".into(),
        },
        Action::Menu => {
            let branches = if matches!((pane, view), (List, Log)) {
                " For branches that leave the history there, it also offers their own logs."
            } else {
                ""
            };
            format!(
                "Opens a small menu of what you can do with the selected row, with the key for \
                 each where there is one.{branches} A right-click opens it too."
            )
        }
        Action::Copy => {
            let copied = match (pane, view) {
                (List, Branches) => {
                    "the branch's name, or the hash of an ancestor where branches meet"
                }
                (List, Files | Grep) => "the path of this file or folder",
                (List, File) => "the file's path",
                (Status, _) => "the path of this file, or the full hash of a commit",
                (_, Stash) => "the stash's full hash",
                _ => "the commit's full hash",
            };
            format!(
                "Copies {copied}, to paste elsewhere. Over SSH, this depends on your terminal \
                 supporting it."
            )
        }
        Action::Fold => match (pane, view) {
            (List, RangeDiff) => "Hides or shows how this commit's changes differ between the two \
                                  versions."
                .into(),
            (Status, _) => "Hides or shows what is in the section or file under the cursor.".into(),
            (Show, _) => "Hides or shows the changes of the current file. In the summary, with a \
                          folder of the path chosen, it folds that folder."
                .into(),
            (List, Reflog) => "Rebases, repeated amends, and repeated visits to a commit are \
                               grouped into one row. This opens or closes the group. For several \
                               rebases in a row, it goes through more and less detail."
                .into(),
            (List, Bisect) => "Lists the commits in the chosen gap, or closes it again.".into(),
            (List, Grep | GithubSearch) => "Hides or shows the results in this file, or in the \
                                            folder chosen in its path."
                .into(),
            (List, Files) => "Hides or shows the files in this folder.".into(),
            (List, _) => "On a merge, hides or shows the commits it brought in. On one of those \
                          commits, it folds the merge they came with."
                .into(),
        },
        Action::FoldAll => match view {
            RangeDiff => "Hides the differences of all commits, leaving only the list of commits, \
                          or shows them all when they are hidden."
                .into(),
            Grep | Files | GithubSearch => {
                "Folds all files and folders, or opens them all when they are folded.".into()
            }
            _ => {
                "Hides the commits that every merge brought in, leaving the main line of history. \
                  When all are folded, it opens them. The merges themselves stay visible."
                    .into()
            }
        },
        Action::Hide => match (pane, view) {
            (Show, _) => "Hides files like this one: those with the same extension, Go tests, or \
                          lock files. In the summary, with a folder of the path chosen, it hides \
                          that folder. The buttons at the top show what is hidden."
                .into(),
            (_, Grep | Files | GithubSearch) => {
                "Hides all files with the same extension as this one.".into()
            }
            _ => "Hides commits of the same type as this one: feat, fix, test and so on, from \
                  subjects like “fix: …”. Commits with a branch or tag stay visible. The buttons \
                  at the top show what is hidden."
                .into(),
        },
        Action::ClearFilters => match (pane, view) {
            (Show, _) => {
                "Shows all files again, including lock files, which are hidden at first.".into()
            }
            (_, Grep | Files | GithubSearch) => "Shows files with any extension again.".into(),
            _ => "Shows commits of all types again, including merges.".into(),
        },
        Action::Merges => {
            "Hides merge commits, but not the commits they brought in, or shows them \
                           again. To hide what they brought in instead, fold the merges."
                .into()
        }
        Action::BlameParent => "Shows the file as it was before the commit that last changed this \
                                line. Repeat it to go further back in the line's history."
            .into(),
        Action::LineNumbers => "Shows or hides line numbers. Without them, it's easier to copy \
                                code from the terminal."
            .into(),
        Action::Back => "Returns to where you followed a link, or opened a blame, file or branch, \
                         one step at a time."
            .into(),
        Action::Cancel => "Stops anything that is loading. Otherwise it goes up a level, such as \
                           from Show to Log, and then back to earlier views. It only quits if you \
                           start glog with --exit-on-esc."
            .into(),
        Action::Edit => match (pane, view) {
            (Show, _) => format!(
                "Opens the file as it is on disk in your editor. If it has changed since this \
                 commit, glog looks for the matching line. {EDITOR}"
            ),
            (List, Branches) => format!(
                "Opens the branch's pull request in your browser. This needs the GitHub CLI, gh, \
                 to be logged in. {SHARED_ROW}"
            ),
            (List, GithubSearch | GithubFile) => {
                "Opens the file on GitHub in your browser, at this line if possible.".into()
            }
            (List, Files) => format!("Opens the file in your editor. {EDITOR}"),
            _ => format!("Opens the file as it is on disk in your editor, at this line. {EDITOR}"),
        },
        Action::CodeStats => "Counts only code in the + and − numbers of the summary, leaving out \
                              blank lines and comments. Files in languages that glog doesn't know \
                              keep their normal counts."
            .into(),
        Action::StatUnit => "Switches the + and − numbers of the summary between changed lines, \
                             words and characters. Words and characters show better how small an \
                             edit is."
            .into(),
        Action::Summary => "Switches between the changes and a short list of the files, with how \
                            much each one changed. Open a file there to see only its changes."
            .into(),
        Action::Search | Action::SearchBackward => {
            let direction = if action == Action::Search {
                "down"
            } else {
                "up"
            };
            let (searched, elsewhere) = searched(view, pane);
            let elsewhere = elsewhere.map_or_else(String::new, |text| format!("\n{text}"));
            format!(
                "{searched}\nIt searches {direction} from here, then starts over at the other end. \
                 {PROMPT}{elsewhere}"
            )
        }
        Action::NextMatch | Action::PreviousMatch => {
            let direction = if action == Action::NextMatch {
                "in the direction you searched"
            } else {
                "against the direction you searched"
            };
            let first = if matches!(view, Grep) {
                " Until you search within the results, it goes through what grep found."
            } else {
                ""
            };
            format!("Goes to another match of your last search, {direction}.{first}")
        }
        Action::Redraw => {
            "Draws the screen again, in case something else has written over it.".into()
        }
        Action::Help => "Lists the actions of the current view. Other views have some of their \
                         own, so it's worth opening it there too."
            .into(),
        Action::Quit => {
            "Leaves glog from any view. In menus, it only closes them. Ctrl-C always quits.".into()
        }
        Action::RemoteDiff => format!(
            "Compares the branch with its pushed version, commit by commit, like git range-diff. \
             It helps to see what a rebase changed. It uses what you last fetched. {SHARED_ROW}"
        ),
    }
}

/// Explain the author column where it has badges.
fn author() -> Line<'static> {
    let mut spans = vec![Span::raw(
        "Shows or hides who wrote each commit. A + after the name marks coauthors: ",
    )];
    for (icon, name) in agent_legend() {
        spans.push(icon);
        spans.push(Span::raw(format!(" for {name}, ")));
    }
    spans.push(Span::raw("or else how many there are."));
    spans.into()
}

fn toggle(field: Field, view: HelpView) -> String {
    match (field, view) {
        (Field::Author, HelpView::File) => {
            format!("Shows who last changed each line. {FILE_HISTORY}")
        }
        (Field::Date, HelpView::File) => {
            format!("Shows when each line last changed. {FILE_HISTORY}")
        }
        (Field::Hash, HelpView::File) => {
            format!("Shows which commit last changed each line. {FILE_HISTORY}")
        }
        (Field::Author, _) => "Shows or hides who wrote each commit.".into(),
        (Field::Date, HelpView::Branches) => "Shows or hides when each branch last moved, or its \
                                              commit's date where that isn't known."
            .into(),
        (Field::Date, _) => {
            "Shows or hides the date. To change how dates look, start glog with an \
                             option such as --date=relative."
                .into()
        }
        (Field::Refs, _) => {
            "Shows or hides the branches and tags that point to each commit.".into()
        }
        (Field::Hash, _) => "Shows or hides each commit's short hash.".into(),
        (Field::Subject, _) => "Shows or hides the first line of each commit message.".into(),
    }
}

fn open(view: HelpView, pane: HelpPane) -> String {
    use HelpPane::{List, Show, Status};
    use HelpView::*;
    match (pane, view) {
        (Status, _) => {
            "Opens the commit under the cursor. On a section or file, it hides or shows what is in \
             it."
        }
        (Show, Stash) => "Hides or shows the section or file under the cursor.",
        (Show, _) => {
            "Follows a link in the message, such as a commit's hash or a file's path. Elsewhere, \
             it hides or shows the changes of the current file."
        }
        (List, Blame) => {
            "Opens the commit that last changed this line. For a line you haven't committed, it \
             opens your uncommitted changes."
        }
        (List, Bisect) => {
            "Opens the commit's message and changes. With a gap chosen, it lists the commits in it."
        }
        (List, Stash) => "Opens the stash's staged, unstaged and untracked changes.",
        (List, Branches) => {
            "Opens a Log of the branch's own commits, up to where it meets another one."
        }
        (List, Grep) => {
            "Opens the whole file at this match. On a file or folder, it hides or shows the \
             results in it."
        }
        (List, Files) => "Opens the file. On a folder, it hides or shows the files in it.",
        (List, GithubSearch) => {
            "Loads the whole file from GitHub, without needing a clone. On a file or folder, it \
             hides or shows the results in it."
        }
        (List, Log) => {
            "Opens the commit's message and changes. On the working tree's row, it opens your \
             uncommitted changes."
        }
        (List, RangeDiff) => {
            "Opens the commit's message and changes, in the new version if there is one."
        }
        (List, _) => "Opens the commit's message and changes.",
    }
    .into()
}

/// What a search looks at, and how to search what it doesn't.
fn searched(view: HelpView, pane: HelpPane) -> (&'static str, Option<&'static str>) {
    use HelpPane::{List, Show};
    use HelpView::*;
    match (pane, view) {
        (Show, _) => (
            "Looks for text in the commit's message and changes, including folded files, but not \
             those hidden by a filter.",
            None,
        ),
        (List, Log) => (
            "Looks for text in the rows as you see them: hash, date, author, refs and subject. It \
             skips columns you turned off and commits hidden by a filter, but not folded ones.",
            Some(
                "To search whole messages or changes, use the command prompt: log --grep=TEXT or \
                 log -S TEXT.",
            ),
        ),
        (List, Reflog) => (
            "Looks for text in the entries' descriptions and hashes, including folded ones.",
            None,
        ),
        (List, Blame | File) => (
            "Looks for text in the code and in the columns shown beside it.",
            None,
        ),
        (List, Grep) => (
            "Looks for text within these results, including folded ones.",
            Some("To search the repository again, use the command prompt: grep TEXT."),
        ),
        (List, GithubSearch) => (
            "Looks for text within these results, including folded ones.",
            None,
        ),
        (List, Files) => (
            "Looks for text in the files' paths, including those in folded folders.",
            None,
        ),
        (List, RangeDiff | GithubFile) => ("Looks for text in everything shown here.", None),
        _ => ("Looks for text in the rows as you see them.", None),
    }
}
