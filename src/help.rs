//! Command-line help, separate from Git argument parsing and interactive key help.

use std::borrow::Cow;

use crate::{
    named_command, parse_command,
    prompt_operands::{Candidates, Kind},
    Command,
};

pub fn information(args: &[String]) -> Option<String> {
    // An invalid color option is reported when launching.
    let args = crate::print::skip_color_options(args).ok()?;
    let (command, command_args) = parse_command(args);
    match command_args {
        [flag] if flag == "--version" || flag == "-V" => {
            Some(concat!("glog ", env!("CARGO_PKG_VERSION")).into())
        }
        [flag] if is_help(flag) => {
            if args.len() == command_args.len() {
                Some(overview())
            } else {
                Some(page(command, None).render())
            }
        }
        [topic, flag]
            if is_help(flag)
                && matches!(
                    (command, topic.as_str()),
                    (Command::Stash, "list" | "show") | (Command::Bisect, "log")
                ) =>
        {
            Some(page(command, Some(topic)).render())
        }
        _ => None,
    }
}

fn is_help(arg: &str) -> bool {
    matches!(arg, "--help" | "-h")
}

/// Commands in overview order, with their summaries.
pub const COMMANDS: &[(&str, &str)] = &[
    ("log", "Browse commit history (the default)"),
    ("show", "View a commit or a file at a revision"),
    ("diff", "View working-tree, staged, or commit differences"),
    ("branch", "Browse local branches and shared ancestors"),
    ("status", "Watch working-tree changes"),
    ("reflog", "Browse local ref updates"),
    ("blame", "Browse line attribution for a file"),
    ("stash", "Browse saved work"),
    ("stash show", "View the changes in a stash"),
    ("bisect log", "Browse the current bisect session"),
    ("range-diff", "Compare two versions of a commit series"),
    ("grep", "Search repository text"),
    ("ls-files", "Browse tracked files"),
    ("gh search code", "Search code on GitHub"),
    ("gh repo read-file", "View a file from GitHub"),
];

fn overview() -> String {
    let mut text = String::from(OVERVIEW_HEAD);
    for (name, summary) in COMMANDS {
        text.push_str(&format!("  {name:<19}{summary}\n"));
    }
    text.pop();
    text.push_str(OVERVIEW_TAIL);
    text
}

const OVERVIEW_HEAD: &str = "glog — an interactive git log and git show browser

Usage: glog [git log arguments] [--] [pathspec...]
       glog <command> [arguments]
       glog <GitHub blame, file, or commit URL>

Commands:
";

const OVERVIEW_TAIL: &str = "

Common options:
  --exit-on-esc   Quit when Escape has nowhere to go back
                  Place immediately after the command or topic
  --no-pager      Print to the terminal instead of opening the TUI
                  Place before the command; log, branch, reflog, and stash support it
  --watch         Refresh automatically (W toggles)
  --date=STYLE    Format dates using Git (e.g. short, relative, iso)
  -h, --help      Print help
  -V, --version   Print version

Run glog <command> --help for command options and details.
Inside the TUI, press h for key help, Tab to switch views, and q to quit.";

struct Page {
    usage: &'static str,
    options: &'static [&'static [Opt]],
    /// Whether the session-wide patch options apply, which only take effect
    /// when glog starts.
    patch_options: bool,
    operands: Operands,
    sections: &'static [(&'static str, &'static str)],
}

/// An option as help documents it, such as `-n COUNT` or `--date=STYLE`.
/// Alternatives are separated by `, ` or ` / `.
struct Opt {
    usage: &'static str,
    text: &'static str,
}

impl Opt {
    fn render(&self) -> String {
        let mut lines = self.text.lines();
        let first = lines.next().unwrap_or("");
        let mut text = if self.usage.len() < 14 {
            format!("{:<14}{first}", self.usage)
        } else {
            format!("{}\n{:14}{first}", self.usage, "")
        };
        for line in lines {
            text.push_str(&format!("\n{:14}{line}", ""));
        }
        text
    }

    /// What typing each alternative starts with: placeholders after a
    /// space, `=`, `:`, or `[` are left for the user to fill in.
    fn flags(&self) -> impl Iterator<Item = &'static str> {
        self.usage.split([',', '/']).map(|alternative| {
            let flag = alternative.split_whitespace().next().unwrap_or("");
            let flag = flag.split('[').next().unwrap_or(flag);
            match flag.rfind(['=', ':']) {
                Some(end) if flag[end + 1..].bytes().all(|b| b.is_ascii_uppercase()) => {
                    &flag[..=end]
                }
                _ => flag,
            }
        })
    }
}

/// What a command takes besides options.
struct Operands {
    /// Whether a search pattern comes first.
    pattern: bool,
    /// What can follow without a `--`, in the order to offer it.
    kinds: &'static [Kind],
    /// Whether paths can follow a `--`.
    pathspecs: bool,
}

const NO_OPERANDS: Operands = Operands {
    pattern: false,
    kinds: &[],
    pathspecs: false,
};

impl Operands {
    /// What the word after `args` can be.
    fn after(&self, args: &[String]) -> &'static [Kind] {
        if args.iter().any(|arg| arg == "--") {
            return if self.pathspecs { &[Kind::Path] } else { &[] };
        }
        // The word is the value of an option.
        if args
            .last()
            .is_some_and(|arg| matches!(arg.as_str(), "-n" | "-L" | "-S" | "-G" | "-e" | "-f"))
        {
            return &[];
        }
        let has_pattern = args
            .iter()
            .any(|arg| !arg.starts_with('-') || arg.starts_with("-e"));
        if self.pattern && !has_pattern {
            return &[];
        }
        self.kinds
    }
}

/// A completion for the colon prompt: the new value up to the cursor, and
/// what to show for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Completion {
    pub value: String,
    pub label: Cow<'static, str>,
    pub summary: Cow<'static, str>,
}

/// The word the cursor is in or after, and what it can be.
struct AtCursor<'a> {
    /// The prompt up to the word.
    before: &'a str,
    word: &'a str,
    page: Page,
    kinds: Vec<Kind>,
    /// Whether to offer options rather than operands.
    options: bool,
    /// Whether a whole range-diff comparison can go here.
    comparison: bool,
}

impl<'a> AtCursor<'a> {
    fn new(value: &'a str, rest: &str) -> Self {
        let (before, word) = value.split_at(last_word_start(value));
        let words = shell_words::split(before).unwrap_or_default();
        let (command, args) = parse_command(&words);
        let page = page(command, args.first().map(String::as_str));
        // Unlike options, operands don't imply Log, which the prompt requires naming.
        let mut kinds = if named_command(&words).is_some() {
            page.operands.after(args).to_vec()
        } else if words.is_empty() && !word.is_empty() {
            // The prompt also opens files by their paths.
            vec![Kind::Path]
        } else {
            Vec::new()
        };
        let literal = args.iter().any(|arg| arg == "--");
        if !literal && rest.split_whitespace().any(|word| word == "--") {
            // Paths go after the separator.
            kinds.retain(|kind| *kind != Kind::Path);
        }
        let mut comparison = false;
        if command == Command::RangeDiff && !literal {
            let mut revisions = args.iter().filter(|arg| !arg.starts_with('-')).peekable();
            comparison = revisions.peek().is_none() && !word.starts_with('-');
            if compares_two_series(revisions.map(String::as_str)) {
                kinds.clear();
            }
        }
        let options = !literal
            && (word.starts_with('-')
                || (word.is_empty() && !words.is_empty() && kinds.is_empty()));
        Self {
            before,
            word,
            page,
            kinds,
            options,
            comparison,
        }
    }
}

/// Whether range-diff's revisions already form one of the ways to name two
/// series, so that no more can follow.
fn compares_two_series<'a>(revisions: impl Iterator<Item = &'a str>) -> bool {
    let (mut count, mut ranges) = (0, 0);
    for revision in revisions {
        if revision.contains("...") {
            return true;
        }
        count += 1;
        ranges += usize::from(revision.contains(".."));
    }
    ranges == 2 || count == 3
}

/// Whether the cursor is where a range-diff's revisions start.
pub fn takes_comparison(value: &str, rest: &str) -> bool {
    AtCursor::new(value, rest).comparison
}

/// The start of a commit hash being typed at the cursor, to look up.
pub fn hash_prefix(value: &str, rest: &str) -> Option<String> {
    let at = AtCursor::new(value, rest);
    at.kinds
        .contains(&Kind::Revision)
        .then(|| crate::prompt_operands::hash_prefix(&unquote(at.word)))?
}

/// Commands and files whose names continue what was typed, then, after a
/// command, its operands, or its options at a `-` or if it takes no operand there.
/// Options that only apply at startup are omitted. `value` ends at the
/// cursor, with `rest` after it.
///
/// Before an existing word there are none, as it isn't clear whether to
/// replace it. Nor are any of several words offered before other words, which
/// they may repeat.
pub fn completions(value: &str, rest: &str, candidates: &Candidates) -> Vec<Completion> {
    let full = format!("{value}{rest}");
    let later = after_completion_word(&full, value.len());
    if last_word_start(value) == value.len() && later.len() < rest.len() {
        return Vec::new();
    }
    let mut completions = completions_at_end(value, rest, candidates);
    if !later.trim().is_empty() {
        let typed = word_separators(value.trim_start()).count();
        completions
            .retain(|completion| word_separators(trim_command(&completion.value)).count() <= typed);
    }
    completions
}

fn completions_at_end(value: &str, rest: &str, candidates: &Candidates) -> Vec<Completion> {
    if let Some(topic) = value.strip_prefix("help ") {
        return command_completions(topic)
            .map(|completion| Completion {
                value: format!("help {}", completion.value),
                ..completion
            })
            .collect();
    }
    let mut completions: Vec<_> = command_completions(value).collect();
    let AtCursor {
        before,
        word,
        page,
        kinds,
        options,
        comparison,
    } = AtCursor::new(value, rest);
    if comparison {
        for suggestion in candidates.comparisons() {
            let args: Vec<_> = suggestion.args.iter().map(|arg| quote(arg)).collect();
            let args = args.join(" ");
            if args.starts_with(word) {
                completions.push(Completion {
                    value: format!("{before}{args} "),
                    label: suggestion.args.join(" ").into(),
                    summary: suggestion.summary.clone().into(),
                });
            }
        }
    }
    if options {
        for option in page.options.iter().copied().flatten() {
            let summary = option.text.lines().next().unwrap_or("");
            for flag in option.flags().filter(|flag| flag.starts_with(word)) {
                let space = if flag.ends_with(['=', ':']) { "" } else { " " };
                completions.push(Completion {
                    value: format!("{before}{flag}{space}"),
                    label: flag.into(),
                    summary: summary.into(),
                });
            }
        }
    } else if !kinds.is_empty() {
        for found in candidates.matches(&unquote(word), &kinds) {
            // A directory is left open for what it contains, and a file
            // opened by its path for a :LINE.
            let open = found.word.ends_with('/') || before.trim().is_empty();
            let space = if open { "" } else { " " };
            completions.push(Completion {
                value: format!("{before}{}{space}", quote(&found.word)),
                label: found.label.into(),
                summary: found.summary,
            });
        }
    }
    completions
}

/// The usage of the command typed so far, as typed at the prompt, once
/// its name is complete.
pub fn usage(value: &str) -> Vec<&'static str> {
    let start = last_word_start(value);
    let words = shell_words::split(&value[..start]).unwrap_or_default();
    let typed = words.join(" ");
    // Wait while the words may still begin a longer command, such as gh.
    if words.is_empty()
        || words[0] == "help"
        || (!COMMANDS.iter().any(|(name, _)| *name == typed)
            && command_completions(value).next().is_some())
    {
        return Vec::new();
    }
    let (command, args) = parse_command(&words);
    page(command, args.first().map(String::as_str))
        .usage
        .lines()
        .map(|line| {
            let line = line.trim_start();
            line.strip_prefix("glog ").unwrap_or(line)
        })
        .collect()
}

/// Where the word being typed begins, separating words as `shell_words`
/// does: whitespace that is quoted or escaped is part of a word.
fn last_word_start(value: &str) -> usize {
    word_separators(value).last().map_or(0, |index| index + 1)
}

/// Keep the arguments after the word being completed. Scan from the start so
/// quotes and escapes that begin before the cursor still affect that word.
pub fn after_completion_word(value: &str, cursor: usize) -> &str {
    let end = word_separators(value)
        .find(|&index| index >= cursor)
        .unwrap_or(value.len());
    &value[end..]
}

fn word_separators(value: &str) -> impl Iterator<Item = usize> + '_ {
    let mut quote = None;
    let mut escaped = false;
    value.char_indices().filter_map(move |(index, c)| {
        if escaped {
            escaped = false;
            return None;
        }
        match (quote, c) {
            (Some('\''), '\\') => {}
            (_, '\\') => escaped = true,
            (Some(open), _) if c == open => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, ' ' | '\t' | '\n') => return Some(index),
            _ => {}
        }
        None
    })
}

/// What a word stands for, even while its quotation is still open.
fn unquote(word: &str) -> String {
    ["", "\"", "'"]
        .iter()
        .find_map(|close| shell_words::split(&format!("{word}{close}")).ok())
        .and_then(|words| words.into_iter().next())
        .unwrap_or_else(|| word.to_owned())
}

/// Trim whitespace around a command, besides an escaped character at its end.
pub fn trim_command(value: &str) -> &str {
    let value = value.trim_start();
    let trimmed = value.trim_end();
    let backslashes = trimmed.len() - trimmed.trim_end_matches('\\').len();
    let escaped = if backslashes % 2 == 1 {
        value[trimmed.len()..].chars().next()
    } else {
        None
    };
    &value[..trimmed.len() + escaped.map_or(0, char::len_utf8)]
}

/// Escape a word with backslashes, leaving it easy to continue typing.
fn quote(word: &str) -> String {
    if word.contains('\n') {
        return shell_words::quote(word).into_owned();
    }
    let mut quoted = String::with_capacity(word.len());
    for c in word.chars() {
        if c.is_whitespace() || matches!(c, '\\' | '\'' | '"' | '#') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted
}

fn command_completions(value: &str) -> impl Iterator<Item = Completion> + '_ {
    let typed = value.trim_start();
    COMMANDS
        .iter()
        .filter(move |(name, _)| name.starts_with(typed))
        .map(|&(name, summary)| Completion {
            value: format!("{name} "),
            label: name.into(),
            summary: summary.into(),
        })
}

impl Page {
    fn render(&self) -> String {
        let mut text = format!("Usage: {}\n", self.usage);
        text.push_str("\nOptions:\n");
        let patch_options = if self.patch_options {
            PATCH_OPTIONS
        } else {
            &[]
        };
        for option in self
            .options
            .iter()
            .copied()
            .flatten()
            .chain(patch_options)
            .chain(EXIT_ON_ESC)
        {
            indent(&mut text, &option.render());
        }
        for (title, body) in self
            .sections
            .iter()
            .copied()
            .chain([("Navigation", NAVIGATION), ("Environment", ENVIRONMENT)])
        {
            text.push_str(&format!("\n{title}:\n"));
            indent(&mut text, body);
        }
        text.push_str("\nRun glog --help for the command overview.");
        text
    }
}

fn indent(text: &mut String, body: &str) {
    for line in body.lines() {
        text.push_str("  ");
        text.push_str(line);
        text.push('\n');
    }
}

fn page(command: Command, topic: Option<&str>) -> Page {
    use Command::*;
    match (command, topic) {
        (Log, _) => Page {
            usage: "glog [log] [options] [git log arguments] [--] [pathspec...]",
            options: &[LOG_OPTIONS, DATE, WATCH, UNIFIED],
            patch_options: true,
            operands: Operands { pattern: false, kinds: &[Kind::Revision, Kind::Path], pathspecs: true },
            sections: &[("History", LOG), ("Graph", GRAPH), ("Printing", PRINT)],
        },
        (Branch, _) => Page {
            usage: "glog branch [--watch] [--date=STYLE]",
            options: &[WATCH, DATE],
            patch_options: false,
            operands: NO_OPERANDS,
            sections: &[("Branches", BRANCH), ("Printing", PRINT), ("Comparing series", BRANCH_RANGE_DIFF)],
        },
        (Bisect, _) => Page {
            usage: "glog bisect log [--watch] [--date=STYLE]",
            options: &[WATCH, DATE],
            patch_options: false,
            operands: NO_OPERANDS,
            sections: &[("Bisect graph", BISECT)],
        },
        (Reflog, _) => Page {
            usage: "glog reflog [--watch] [ref] [--all] [-n COUNT] [--date=STYLE]",
            options: &[WATCH, DATE, &[Opt { usage: "--all", text: "Show updates across all refs" }, Opt { usage: "-n COUNT", text: "Limit the number of entries" }]],
            patch_options: false,
            operands: Operands { pattern: false, kinds: &[Kind::Revision], pathspecs: false },
            sections: &[("Ref updates", REFLOG), ("Printing", PRINT)],
        },
        (Blame, _) => Page {
            usage: "glog blame [-L LINE] [--date=STYLE] [revision] [--] file",
            options: &[&[Opt { usage: "-L LINE", text: "Open Blame at a line" }], DATE],
            patch_options: false,
            operands: Operands { pattern: false, kinds: &[Kind::Path, Kind::Revision], pathspecs: true },
            sections: &[("Line attribution", BLAME)],
        },
        (Stash, Some("show")) => Page {
            usage: "glog stash show [--stat] [stash]",
            options: &[&[Opt { usage: "--stat", text: "Start with expandable file summaries" }]],
            patch_options: true,
            operands: NO_OPERANDS,
            sections: &[("Saved changes", STASH_SHOW), ("Moved code", MOVED_CODE), ("Code statistics", STATS)],
        },
        (Stash, Some("list")) => Page {
            usage: "glog stash list [--watch] [-n COUNT] [--date=STYLE]",
            options: &[WATCH, DATE, &[Opt { usage: "-n COUNT", text: "Limit the number of stashes" }]],
            patch_options: false,
            operands: NO_OPERANDS,
            sections: &[("Saved work", STASH_LIST), ("Printing", PRINT)],
        },
        (Stash, _) => Page {
            usage: "glog stash [list [--watch] [-n COUNT] [--date=STYLE]]\n       glog stash show [--stat] [stash]",
            options: &[WATCH, DATE, &[Opt { usage: "-n COUNT", text: "Limit the number of stashes (stash list)" }]],
            patch_options: false,
            operands: NO_OPERANDS,
            sections: &[("Saved work", STASH_LIST), ("Printing", PRINT), ("Saved changes", STASH_SHOW)],
        },
        (Show, _) => Page {
            usage: "glog show [--stat] [commit] [-- pathspec...]\n       glog show REV:path",
            options: &[&[Opt { usage: "--stat", text: "Start with expandable file summaries" }], UNIFIED],
            patch_options: true,
            operands: Operands { pattern: false, kinds: &[Kind::Revision], pathspecs: true },
            sections: &[("Commits", SHOW), ("Links", LINKS), ("Files", FILE), ("Summaries", SUMMARY), ("Moved code", MOVED_CODE), ("Code statistics", STATS)],
        },
        (Diff, _) => Page {
            usage: "glog diff [--cached] [--stat] [-UN] [revision [revision]] [[--] pathspec...]",
            options: &[&[Opt { usage: "--cached", text: "Show staged changes" }, Opt { usage: "--stat", text: "Start with expandable file summaries" }, Opt { usage: "--unified=N", text: "Show N context lines for this diff (short form: -UN)" }]],
            patch_options: true,
            operands: Operands { pattern: false, kinds: &[Kind::Revision, Kind::Path], pathspecs: true },
            sections: &[("Differences", DIFF), ("Summaries", SUMMARY), ("Moved code", MOVED_CODE), ("Code statistics", STATS)],
        },
        (RangeDiff, _) => Page {
            usage: "glog range-diff [options] BASE OLD_TIP NEW_TIP [-- pathspec...]\n       glog range-diff [options] OLD_BASE..OLD_TIP NEW_BASE..NEW_TIP [-- pathspec...]\n       glog range-diff [options] OLD_TIP...NEW_TIP [-- pathspec...]",
            options: &[&[
                Opt { usage: "--creation-factor=PERCENT", text: "How different commits can be and still be paired\n(default 60; raise it when rewritten commits show as unrelated)" },
                Opt { usage: "-s", text: "List the commits without their changes" },
                Opt { usage: "--left-only", text: "Leave out commits that only the new version has" },
                Opt { usage: "--right-only", text: "Leave out commits that only the old version has" },
            ]],
            patch_options: false,
            operands: Operands { pattern: false, kinds: &[Kind::Revision], pathspecs: true },
            sections: &[("Comparing series", RANGE_DIFF), ("Branch comparison", BRANCH_RANGE_DIFF)],
        },
        (LsFiles, _) => Page {
            usage: "glog ls-files [--watch] [-- pathspec...]",
            options: &[WATCH],
            patch_options: false,
            operands: Operands { pattern: false, kinds: &[Kind::Path], pathspecs: true },
            sections: &[("Tracked files", "Press Enter to open a file, B for blame, or e to edit.
Press H for the history of a file or folder.
Use / or ? to search paths, and z or Z to fold directories.")],
        },
        (Grep, _) => Page {
            usage: "glog grep [matching options] [-e] pattern [revision...] [-- pathspec...]",
            options: &[&[Opt { usage: "--cached", text: "Search the index" }, Opt { usage: "--untracked", text: "Include untracked files" }, Opt { usage: "-i, -w, -F, -E, -e, -f", text: "Matching options passed to git grep" }]],
            patch_options: false,
            operands: Operands { pattern: true, kinds: &[Kind::Revision, Kind::Path], pathspecs: true },
            sections: &[("Text search", GREP)],
        },
        (GithubSearch, _) => Page {
            usage: "glog gh search code [query] [gh search code options]",
            options: &[&[Opt { usage: "--repo REPO, --owner OWNER, --language LANGUAGE, --limit COUNT", text: "Search options passed to gh search code" }]],
            patch_options: false,
            operands: NO_OPERANDS,
            sections: &[("GitHub code search", GITHUB)],
        },
        (GithubReadFile, _) => Page {
            usage: "glog gh repo read-file PATH[:LINE] [--repo [HOST/]OWNER/REPO] [--ref REF]",
            options: &[&[Opt { usage: "-R, --repo", text: "Select a GitHub repository (defaults to the current repository)" }], &[Opt { usage: "--ref REF", text: "Read a branch, tag, or commit (defaults to the default branch)" }]],
            patch_options: false,
            operands: NO_OPERANDS,
            sections: &[("GitHub files", "Uses GitHub CLI's gh repo read-file command (gh 2.95.0 or later). If the exact path is absent, PATH:LINE starts at a line. Use -- to request only the literal path. Press : to jump to a source line and e to open it in your browser.")],
        },
        (OpenFile, _) => Page {
            usage: "glog --open-file [options] -- PATH[:LINE]",
            options: &[],
            patch_options: true,
            operands: Operands { pattern: false, kinds: &[Kind::Path], pathspecs: false },
            sections: &[],
        },
        (Status, _) => Page {
            usage: "glog status",
            options: &[],
            patch_options: true,
            operands: NO_OPERANDS,
            sections: &[("Working tree", "Status opens the Working tree detail view in a watch session.
Press A to blame the selected file or patch line, or H for its history. Return with Esc or Backspace."), ("Bisect graph", "When bisecting, click the bisect indicator or press B to open its graph.
Return with Esc or Backspace. See glog bisect log --help for graph details."), ("Moved code", MOVED_CODE), ("Code statistics", STATS)],
        },
    }
}

const EXIT_ON_ESC: &[Opt] = &[Opt {
    usage: "--exit-on-esc",
    text: "Quit when Escape has nowhere to go back\nPlace immediately after the command or topic",
}];
const WATCH: &[Opt] = &[Opt {
    usage: "--watch",
    text: "Refresh automatically; W toggles watching",
}];
const DATE: &[Opt] = &[Opt {
    usage: "--date=STYLE",
    text: "Format dates using Git (e.g. short, relative, iso)",
}];
const LOG_OPTIONS: &[Opt] = &[
    Opt {
        usage: "--pretty=format:FORMAT / --format=FORMAT",
        text: "Format Log rows (%h %H %ad %an %ae %d %D %s %%)",
    },
    Opt {
        usage: "--oneline",
        text: "Use the compact hash, refs, and subject layout",
    },
    Opt {
        usage: "--ascii-graph",
        text: "Use Git-style ASCII paths instead of Unicode lines",
    },
    Opt {
        usage: "--fold-merges",
        text: "Start Log with merge histories collapsed; z expands a merge",
    },
    Opt {
        usage: "--hide-merges",
        text: "Hide merge commits; M toggles this filter",
    },
    Opt {
        usage: "--hide-types=TYPES",
        text: "Hide comma-separated commit types (e.g. test,refactor,docs);\nT clears filters",
    },
];
const UNIFIED: &[Opt] = &[Opt {
    usage: "--unified=N",
    text: "Same as --context=N (short form: -UN)",
}];

const PATCH_OPTIONS: &[Opt] = &[Opt { usage: "--color-moved[=MODE]", text: "Highlight moved code for this session (bare flag: zebra).\nModes: no, default, plain, blocks, zebra, dimmed-zebra" }, Opt { usage: "--no-color-moved", text: "Disable moved-code highlighting for this session" }, Opt { usage: "--color-moved-ws=MODES", text: "Set moved-code whitespace matching (comma-separated):\nno, ignore-space-at-eol, ignore-space-change, ignore-all-space,\nor allow-indentation-change (cannot combine with ignore modes)" }, Opt { usage: "--no-color-moved-ws", text: "Match moved-code whitespace exactly for this session" }, Opt { usage: "--context=N", text: "Show N context lines around changes for this session;\n+ and - in Show adjust it" }];

const BISECT: &str =
    "When bisecting, click the bisect indicator in Status or press B to open its graph.
Return from the graph to Status with Esc or Backspace.
The header shows Git's estimated steps after the current test. HEAD is cyan;
recorded good/bad results keep their own colors. HEAD and culprit have separate
columns: ! marks the culprit, ? a possible culprit. Commit columns align like Log;
refs retain branches, remotes, and tags without repeating the HEAD decoration.
Bisect log shows recorded results and HEAD in a compact ancestry graph. Step
numbers preserve decision order; shared ancestors connect divergent histories.
Range rows between landmarks exclude endpoints and count each commit once.
Select a commit or range with Up/Down; Enter opens the commit or expands the
range. Click a range to focus, then click again to expand; Enter/z toggles it.
z within a gap collapses it. Left/Right also select a source commit's gaps, and
Shift-Left/Right move between commits.
Enter opens the selected commit; Esc or Backspace returns. --watch or W refreshes
as the session changes. This view does not change bisect results or checkout.";

const BRANCH: &str =
    "Branch lists local branches and shared ancestors in a compact graph, including
origin's stored default tip (origin/HEAD, or origin/main / origin/master).
Rows use Git's standard ref decorations and show the last branch-ref update
from its reflog, or the newest update when branch tips coincide. Shared
ancestors and tips without reflogs use the commit date as a fallback.
Use --date=STYLE or d to format or hide dates.
Enter or click opens the commits since the next shared node; Backspace or
Escape returns from that Log. Roots and merged branches show full history.
Merged tips do not cut off other Logs unless they are also a shared ancestor
of open branches. Merged status uses the local branch named by origin/HEAD,
falling back to main or master. With only the current branch (or no branches),
print git branch output and exit, unless --watch keeps the picker open.
On quitting, leave the branch graph in the terminal for reference and copying.";

const LOG: &str = "Log shows committed history, loaded once unless --watch or W enables refresh.
Watching preserves revision/path arguments; Logs that name no revision or path
also include a Working tree item. W toggles watching in Log, Branches, Stashes, Reflog, Files, and Bisect.
Use glog log show (or glog log diff) to browse a branch named after a command.
Log arguments are passed through to git log.
Paths after -- filter both Show patches and the Log history.
Press F to read the committed file at the selected patch line without blame
columns. Deleted lines open in the parent. Press H for the history, up to the
shown commit, of the selected file or folder. Esc or Backspace returns.";

const GRAPH: &str = "Graphs use rounded paths, ● for commits, • for empty non-merge commits or a
clean working tree with nothing in progress, ⦵ for shared ancestors with other
local or remote branches when no branch ref points there, and ○ for boundary
commits. Interchanges take precedence over empty-commit markers; comparison and
boundary markers stay intact. ⑂ before a subject names the branches leaving the
history there, all of them on the selected row; click a name, or press . to
choose one, for its commits. ┼ crosses paths without joining them.";

const REFLOG: &str =
    "Reflog shows local ref updates with their update times; Enter opens the commit.
Its graph keeps event order: ▲/▼ and sideways ◀/▶ nodes point from parents
into commits. ◆ marks merges, and ○ marks checkout/reset visits. ● has no
shown parent; ↕ has shown parents on both sides. • marks a repeated visit to
the same commit. Side-path arrowheads point into child commits.
Paths use the nearest parent visit on the same ref when available, and pass
through folded steps without adding rows.
Finished or aborted rebases, amend chains, and consecutive visits to the same
commit start folded in Reflog, represented by the commit-producing entry when
available. Fold controls follow the hash: ▶ is closed; ▲/▼/↕ show expanded
entries above/below/both. z cycles visits, nested amend versions, then closed
when they share a header. Search reveals hidden entries.";

const STASH_LIST: &str =
    "Stash lists saved work; Enter opens its changes, including saved untracked files.";

const STASH_SHOW: &str = "Stash show opens a stash by index or reference (the latest by default),
including saved untracked files.";

const BLAME: &str = "Blame shows which commit last changed each line; Enter opens it, p blames
the file before that commit (at HEAD for uncommitted lines), and Backspace returns.
Use -L LINE to start at a line, or file:LINE if that exact path is absent.
Press H for the file's history, B to toggle blame columns, and L to toggle line numbers in Blame or File.
Use -- to request only the literal path. In Blame or File, press : and enter a source line number.";

const GITHUB: &str =
    "GitHub code search uses gh authentication and accepts gh search code query options,
including --repo, --owner, --language, and --limit. Results group by repository,
folder, and file. Enter opens the exact remote file; e opens it on GitHub.
Inside a remote file, e opens the selected line; Esc or Backspace returns.
Files load on demand without a checkout. Output options (--json, --jq, --template,
--web) are reserved for glog's interface. GitHub's API uses legacy code search;
results can differ from the website and regular expressions are not supported.";

const GREP: &str = "Grep searches tracked text files, --cached searches the index, and --untracked
also searches untracked files. Accept matching options such as -i, -w, -F, -E,
-e and -f, compound expressions, and commit revisions. Binary files are skipped.
Results group by folder and file: Enter opens the file at a match or toggles a
group, B opens a match in Blame, and H shows a file or folder's history. z folds the current group or a match's
file, and Z folds/expands all.
t hides the selected file extension; T clears filters. Click extension buttons
to toggle filters. Left/right pan; / and ? search within results and reveal folds.
Use n or N to visit Git's matches until you enter a pager search. A single
case-sensitive literal pattern carries into Blame and Show when used without
word matching or negation.
Grep supplies the output layout; context, count, file-only, textconv, and
submodule-recursion output modes are not supported.";

const RANGE_DIFF: &str =
    "Range-diff compares two versions of a commit series, such as a branch before and
after a rebase, pairing up their commits. Each pair's line has = if they match
or ! if they differ, followed by how. < marks a commit only in the old version,
and > one only in the new version.

  glog range-diff main topic@{1} topic      since topic's last update
  glog range-diff main origin/topic topic   since topic was pushed

BASE is what both versions branched from, so its own commits are left out.
With OLD_TIP...NEW_TIP, commits that a rebase moved onto show as new ones.
At the : prompt, Tab suggests comparisons for the current branch from its reflog.
Enter or a click shows a commit, in its new version if it has one. Click the old
hash, or press ., for the old version. z folds a commit's changes and Z folds
them all, for an overview. Shift-Left/Right moves between commits.
Scroll with the mouse wheel or paging keys; / and ? search.
Git's other options work too.";

const PRINT: &str = "\
Use glog --no-pager before the command, or redirect or pipe the output, to print
the list instead of opening it. Folded entries stay folded. Colors
are for terminals unless --color=WHEN says otherwise (always, auto, or never).";
const BRANCH_RANGE_DIFF: &str =
    "In Branches, r or the Range-diff button compares the selected branch with the
remote branch git push sends it to, using its remote-tracking ref.
Both series require a single resolved branching point. The remote range is
resolved with its tip replacing the local branch; no fetch is performed.
In Log, the . menu offers it at a branch's tip and where the branch leaves the
history.";

const SHOW: &str = "Show opens HEAD or the specified commit, with history available via Tab.
Breaking-change markers, section headings, and footer labels are emphasized.
Paths after -- filter both Show patches and the Log history.
Press F to read the committed file at the selected patch line without blame
columns. Deleted lines open in the parent. Press H for the history, up to the
shown commit, of the selected file or folder. Esc or Backspace returns.";

const MOVED_CODE: &str = "Patches highlight moved blocks using diff.colorMoved, or zebra if unset.
Git's diff.colorMovedWS controls whitespace matching unless --color-moved-ws
or --no-color-moved-ws overrides it. Session moved-code options apply across
views, including watch mode.";

const LINKS: &str =
    "Click underlined commit hashes in Show messages to follow them; Backspace returns.
Hashes use lowercase hex: 7+ characters, or with a # prefix, 7+ or 4-5
including a letter. On GitHub repositories, # plus 1-5 digits opens an issue
in the browser. Click path or path:LINE to open a file from that commit.
Use backticks around paths with spaces. Click double-quoted text to grep
for the phrase in that commit.
If it has no matches there, grep its parents. Esc returns to Show.
In patches of stack.yaml, CMake, Cargo and flake.lock files, click a changed
dependency revision to offer comparing it with the previous one on GitHub.
Submodules whose commits are not available locally offer the same.";

const FILE: &str = "Show REV:path reads the complete text file; x/d/a show the hash/date/author
column and turn it into a blame, loading attribution only then.";

const DIFF: &str = "Diff opens unstaged changes (including untracked files), or staged changes
with --cached. Revisions compare commits (A..B, A...B, A B) or a commit
against the working tree (A); omitted range endpoints default to HEAD.
Diffs open standalone, without a Log tab or adjacent-commit navigation.
Diff exits if empty.";

const STATS: &str = "C toggles code statistics in Show, Diff, and Status summaries. This excludes
blank and comment-only lines in supported languages, and Python module, class,
and function docstrings. Mixed code/comment lines and other strings still count.
Unsupported languages, combined diffs, oversized files, and unavailable snapshots
keep ordinary counts. Counts follow Git's changed lines,
not just the difference in file size. Normal Git line counts remain the default.";

const NAVIGATION: &str = "Press h for key help, where Enter changes the selected action's key and
Backspace restores its default, while ? explains the action. Press Tab to
switch between Log and its detail view, Ctrl-L to redraw the screen, and q or
Ctrl-C to quit.
Type a glog command after : (e.g. :grep 'two words' or :log --author=Alex).
Enter opens it. Esc cancels input or goes back one level. q quits glog.
Type restart after : to reopen the view in a newly installed glog.
Type a file's path, or path:LINE, after : to read the file; B there shows blame.
Press . or right-click in Log, Branches, Range-diff, Show, Status, Blame, Files,
or Grep for a menu of the selected row's actions. Press y to copy the hash of a
commit, the name of a branch in Branches, or the path in Status, Files, and Grep.
The menu also copies branch and tag names, paths with line numbers, and GitHub
links. Over SSH, copying takes a terminal that supports OSC 52.
Press V to switch between Status and Log, Branches, Stashes, Reflog, and Files,
keeping your place. It also lists Bisect while bisecting.
The last three commands typed at : are listed there too, until Esc closes them.
Views opened through V watch by default; W freezes or resumes each view.
Use Up/Down at : to recall commands or at / and ? to recall searches.
Each history keeps the last 100 entries across sessions and repositories.";

const ENVIRONMENT: &str = "GLOG_TITLE=0 disables terminal titles.
glog saves search_history and command_history in $XDG_STATE_HOME/glog,
falling back to $HOME/.local/state/glog (Windows: %LOCALAPPDATA%/glog).
GLOG_HISTFILE sets the search history path. Commands use that path with
.commands appended. Set GLOG_HISTFILE=- to disable saving both histories.
Changed keys are saved to keys.json in $XDG_CONFIG_HOME/glog, falling back to
$HOME/.config/glog (Windows: %APPDATA%/glog).";

const SUMMARY: &str = "Add --stat to Show or Diff to start with expandable file summaries;
press s in Show to toggle summary / patch.";

#[cfg(test)]
mod tests {
    use super::*;

    fn information_for(args: &[&str]) -> Option<String> {
        information(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn color_options_before_a_command_keep_its_help() {
        for args in [&["--help"][..], &["--version"], &["branch", "--help"]] {
            let colored = [&["--color=never", "--no-color"], args].concat();
            assert!(information_for(args).is_some());
            assert_eq!(information_for(&colored), information_for(args));
        }
    }

    #[test]
    fn prompt_usage_appears_once_a_command_is_named() {
        assert!(usage("").is_empty());
        assert!(usage("sho").is_empty());
        assert_eq!(
            usage("show "),
            ["show [--stat] [commit] [-- pathspec...]", "show REV:path"]
        );
        assert_eq!(
            usage("diff HEAD~ --s")[0],
            "diff [--cached] [--stat] [-UN] [revision [revision]] [[--] pathspec...]"
        );
        assert_eq!(usage("stash show ")[0], "stash show [--stat] [stash]");
        // Log is the default command; gh may still become gh search code.
        assert_eq!(
            usage("main ")[0],
            "[log] [options] [git log arguments] [--] [pathspec...]"
        );
        assert!(usage("gh ").is_empty());
        assert!(usage("gh search code ")[0].starts_with("gh search code [query]"));
        assert!(usage("help grep ").is_empty());
    }

    fn values(value: &str) -> Vec<String> {
        values_among(value, &[])
    }

    /// Completions at the `|`, or else at the end.
    fn values_among(value: &str, paths: &[&str]) -> Vec<String> {
        let candidates = Candidates::from_paths(paths).with_branches(&["main", "topic/src"]);
        let (value, rest) = value.split_once('|').unwrap_or((value, ""));
        completions(value, rest, &candidates)
            .into_iter()
            .map(|completion| completion.value)
            .collect()
    }

    #[test]
    fn prompt_completes_commands_topics_and_their_options() {
        assert_eq!(values("").len(), COMMANDS.len());
        assert_eq!(values("gr"), ["grep "]);
        assert_eq!(values("gh s"), ["gh search code "]);
        assert_eq!(
            values("help st"),
            ["help status ", "help stash ", "help stash show "]
        );
        // After a command, its topics and options; while typing a pattern, nothing.
        let stash = values("stash ");
        assert!(stash.contains(&"stash show ".into()));
        assert!(stash.contains(&"stash --watch ".into()));
        assert!(values("grep TOD").is_empty());
        assert_eq!(values("grep TODO --c"), ["grep TODO --cached "]);
        assert_eq!(values("stash show --s"), ["stash show --stat "]);
        // Log is the default command; placeholders are left to fill in.
        assert_eq!(values("--da"), ["--date="]);
        assert_eq!(values("log --pre"), ["log --pretty=format:"]);
        assert_eq!(values("reflog -n"), ["reflog -n "]);
        // Patch options only apply when glog starts.
        assert!(values("show --color").is_empty());
    }

    #[test]
    fn prompt_completes_paths_where_commands_take_them() {
        let paths = ["My Dir/it's.c", "TODO.md", "src/main.rs"];
        let among = |value| values_among(value, &paths);
        assert_eq!(among("blame s"), ["blame src/"]);
        assert_eq!(among("blame src/"), ["blame src/main.rs "]);
        assert_eq!(among("blame HEAD -- T"), ["blame HEAD -- TODO.md "]);
        // Spaces and quotes survive splitting, however the word was typed.
        assert_eq!(among("blame My"), [r"blame My\ Dir/"]);
        for typed in [r"blame My\ Dir/", "blame 'My Dir/", "blame \"My Dir/i"] {
            let completed = among(typed);
            assert_eq!(completed, [r"blame My\ Dir/it\'s.c "]);
            assert_eq!(
                shell_words::split(&completed[0]).unwrap(),
                ["blame", paths[0]]
            );
        }
        // Before a separator, only revisions fit.
        assert_eq!(
            among("blame | -- src/main.rs"),
            ["blame main ", "blame topic/src "]
        );
        // Patterns, commits, and option values aren't paths.
        assert!(among("grep T").is_empty());
        assert!(among("grep -e T").is_empty());
        assert_eq!(among("grep -e x T"), ["grep -e x TODO.md "]);
        assert_eq!(among("grep x T"), ["grep x TODO.md "]);
        assert!(among("show s").is_empty());
        assert_eq!(among("show m"), ["show main "]);
        // Two series leave nothing more to name.
        assert_eq!(among("range-diff main m"), ["range-diff main main "]);
        for typed in ["main...main", "a..b c..d", "main a b"] {
            assert!(values_among(&format!("range-diff {typed} m"), &paths).is_empty());
            assert!(values_among(&format!("range-diff {typed} "), &paths)[0].contains(" --"));
        }
        // Either end of a range completes, but not after --.
        assert_eq!(among("log main..t"), ["log main..topic/src "]);
        assert_eq!(among("log main...t"), ["log main...topic/src "]);
        assert_eq!(among("log ^m"), ["log ^main "]);
        assert!(among("log -- topic").is_empty());
        // Blame needs a file, so files come first.
        assert_eq!(among("blame ").last().unwrap(), "blame topic/src ");
        assert_eq!(among("log ")[0], "log main ");
        assert_eq!(among("show -- s"), ["show -- src/"]);
        assert!(among("blame -L s").is_empty());
        assert!(among("branch s").is_empty());
        // A leading - still asks for options, until -- ends them.
        assert_eq!(among("blame --d"), ["blame --date="]);
        assert!(among("blame -- --d").is_empty());
        // A path alone opens the file, and can continue with a line number.
        assert_eq!(among("sr"), ["src/"]);
        assert_eq!(among("src/"), ["src/main.rs"]);
        assert_eq!(among("s").last().unwrap(), "src/");
    }

    #[test]
    fn completed_paths_keep_tabs_and_newlines() {
        let paths = ["tab\tfile.txt", "newline\nit's.txt"];
        for (prefix, path) in ["tab", "newline"].into_iter().zip(paths) {
            let completed = values_among(&format!("blame -- {prefix}"), &paths);
            assert_eq!(completed.len(), 1);
            assert_eq!(
                shell_words::split(&completed[0]).unwrap(),
                ["blame", "--", path]
            );
        }
    }

    #[test]
    fn prompt_accepts_multibyte_whitespace() {
        // Option+Space on macOS types a no-break space.
        for value in ["log\u{a0}", "log\u{a0}--s", "log\u{3000}"] {
            values(value);
            usage(value);
        }
    }

    #[test]
    fn documented_options_complete_to_bare_flags() {
        let mut pages = vec![
            page(Command::Stash, Some("list")),
            page(Command::Stash, Some("show")),
        ];
        pages.extend(COMMANDS.iter().map(|(name, _)| {
            let words: Vec<String> = name.split(' ').map(str::to_owned).collect();
            let (command, args) = parse_command(&words);
            page(command, args.first().map(String::as_str))
        }));
        for page in pages {
            for option in page.options.iter().copied().flatten() {
                for flag in option.flags() {
                    let name = flag.trim_end_matches(['=', ':']);
                    assert!(
                        flag.starts_with('-')
                            && name.len() > 1
                            && !name.contains([' ', '[', ']'])
                            && !name.ends_with(|c: char| c.is_ascii_uppercase() && name.len() > 2),
                        "{flag:?} from {:?}",
                        option.usage
                    );
                }
            }
        }
    }

    #[test]
    fn overview_points_to_command_help() {
        assert_eq!(
            information_for(&["--help"]).as_deref(),
            Some(overview().as_str())
        );
        assert_eq!(
            information_for(&["-h"]).as_deref(),
            Some(overview().as_str())
        );
        assert!(overview().contains("glog <command> --help"));
        assert!(!overview().contains("--color-moved"));
    }

    #[test]
    fn help_follows_the_selected_command_and_nested_topic() {
        for (command, usage, detail) in [
            (vec!["log"], "glog [log]", "--fold-merges"),
            (vec!["branch"], "glog branch", "Merged tips"),
            (vec!["bisect"], "glog bisect log", "estimated steps"),
            (vec!["bisect", "log"], "glog bisect log", "estimated steps"),
            (vec!["reflog"], "glog reflog", "repeated visit"),
            (vec!["blame"], "glog blame", "-L LINE"),
            (vec!["stash"], "glog stash", "saved work"),
            (vec!["stash", "list"], "glog stash", "-n COUNT"),
            (vec!["stash", "show"], "glog stash show", "--color-moved"),
            (vec!["show"], "glog show", "REV:path"),
            (vec!["diff"], "glog diff", "--cached"),
            (vec!["range-diff"], "glog range-diff", "OLD_BASE..OLD_TIP"),
            (vec!["grep"], "glog grep", "compound expressions"),
            (
                vec!["gh", "search", "code"],
                "glog gh search code",
                "--repo",
            ),
            (
                vec!["gh", "repo", "read-file"],
                "glog gh repo read-file",
                "--ref",
            ),
            (vec!["status"], "glog status", "Working tree"),
        ] {
            for flag in ["--help", "-h"] {
                let mut args = command.clone();
                args.push(flag);
                let help = information_for(&args).unwrap();
                assert!(help.starts_with(&format!("Usage: {usage}")), "{args:?}");
                assert!(help.contains(detail), "{args:?}");
                assert_ne!(help, overview());
                assert!(help.lines().all(|line| line.is_empty()
                    || line.starts_with(' ')
                    || line.starts_with("Usage:")
                    || line.ends_with(':')
                    || line == "Run glog --help for the command overview."));
            }
        }
        let branch = information_for(&["branch", "--help"]).unwrap();
        assert!(!branch.contains("--color-moved"));
        assert!(!branch.contains("GitHub code search"));
    }

    #[test]
    fn help_does_not_consume_git_arguments_or_search_patterns() {
        for args in [
            vec!["--all"],
            vec!["--help", "main"],
            vec!["log", "--help", "main"],
            vec!["log", "--", "--help"],
            vec!["show", "HEAD:--help"],
            vec!["grep", "-e", "--help"],
            vec!["grep", "--", "--help"],
            vec!["gh", "search", "code", "query", "--help"],
            vec!["bisect", "start", "--help"],
            vec!["stash", "drop", "--help"],
        ] {
            assert_eq!(information_for(&args), None, "{args:?}");
        }
    }

    #[test]
    fn version_remains_available() {
        for args in [vec!["--version"], vec!["-V"], vec!["log", "--version"]] {
            assert_eq!(
                information_for(&args).as_deref(),
                Some(concat!("glog ", env!("CARGO_PKG_VERSION")))
            );
        }
    }
}
