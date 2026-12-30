//! Printing a view as ordinary output instead of opening it, as Git does
//! when it skips its pager.

use crate::{
    ansi,
    app::{App, History, Mode},
    branches, git, launch_in, parse_command, ui, Command, Launch, LaunchOutput, OPEN_WHEN_EMPTY,
};
use ratatui::text::Line;
use std::{
    io::{self, IsTerminal, Write},
    sync::OnceLock,
};

/// When to color printed output, as Git's `--color` sets it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorWhen {
    #[default]
    Unspecified,
    Auto,
    Always,
    Never,
}

impl ColorWhen {
    /// The setting `arg` makes, if it is a color option.
    pub fn from_arg(arg: &str) -> Option<Result<Self, String>> {
        Some(match arg {
            "--no-color" => Ok(Self::Never),
            "--color" => Ok(Self::Always),
            _ => match arg.strip_prefix("--color=")? {
                // Git ignores case here.
                when if when.eq_ignore_ascii_case("auto") => Ok(Self::Auto),
                when if when.eq_ignore_ascii_case("always") => Ok(Self::Always),
                when if when.eq_ignore_ascii_case("never") => Ok(Self::Never),
                when => Err(format!(
                    "invalid --color value {when:?}; expected always, auto, or never"
                )),
            },
        })
    }

    /// This setting, or `fallback` if there is none.
    pub fn or(self, fallback: Self) -> Self {
        match self {
            Self::Unspecified => fallback,
            set => set,
        }
    }

    /// The option making this setting, if there is one.
    pub fn arg(self) -> Option<&'static str> {
        match self {
            Self::Unspecified => None,
            Self::Auto => Some("--color=auto"),
            Self::Always => Some("--color=always"),
            Self::Never => Some("--color=never"),
        }
    }

    /// Whether to color a view that is open, which is always on a terminal.
    pub fn colors_view(self) -> bool {
        self != Self::Never
    }

    /// The option for Git to color what an open view shows.
    pub fn view_arg(self) -> &'static str {
        match self.colors_view() {
            true => "--color=always",
            false => "--color=never",
        }
    }

    /// Whether to color what `command` prints on a terminal. As in Git, an
    /// explicit setting overrides the configured one.
    pub fn colors_terminal(self, command: Command) -> bool {
        match self {
            Self::Unspecified => git_colors_terminal(command, false),
            Self::Auto => git_colors_terminal(command, true),
            Self::Always => true,
            Self::Never => false,
        }
    }
}

static SESSION_COLOR: OnceLock<ColorWhen> = OnceLock::new();

pub fn initialize_session_color(color: ColorWhen) {
    SESSION_COLOR
        .set(color)
        .expect("session color initialized once");
}

/// The color setting glog was started with, before or after its command. It
/// holds for every view that takes one, unless its own command overrides it.
pub fn session_color() -> ColorWhen {
    SESSION_COLOR.get().copied().unwrap_or_default()
}

/// Whether Git would color `command` on a terminal, going by `TERM` and its
/// configuration, which `auto` overrides as `--color=auto` does.
fn git_colors_terminal(command: Command, auto: bool) -> bool {
    let slot = match command {
        Command::Branch => "color.branch",
        _ => "color.diff",
    };
    let mut git = git::read_command();
    if auto {
        git.args(["-c", &format!("{slot}=auto")]);
    }
    git.args(["config", "--get-colorbool", slot, "true"])
        .output()
        .map_or(true, |output| output.stdout.trim_ascii() != b"false")
}

/// The options before the command, in any order.
#[derive(Debug, PartialEq, Eq)]
pub struct LeadingOptions<'a> {
    pub no_pager: bool,
    pub color: ColorWhen,
    /// The arguments from the command on.
    pub args: &'a [String],
}

/// Split off `--no-pager`, which like Git's goes before the command, and any
/// color options beside it. Either would otherwise hide the command.
pub fn leading_options(args: &[String]) -> Result<LeadingOptions<'_>, String> {
    let mut leading = LeadingOptions {
        no_pager: false,
        color: ColorWhen::default(),
        args,
    };
    while let Some((first, rest)) = leading.args.split_first() {
        if first == "--no-pager" {
            leading.no_pager = true;
        } else if let Some(when) = ColorWhen::from_arg(first) {
            leading.color = when?;
        } else {
            break;
        }
        leading.args = rest;
    }
    Ok(leading)
}

/// Split off the color options, which Git would otherwise apply to the output
/// that glog reads. They override `color`.
pub fn color_option(
    command: Command,
    args: &[String],
    mut color: ColorWhen,
) -> Result<(ColorWhen, Vec<String>), String> {
    let mut rest = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if git::is_options_end(arg) {
            rest.push(arg.clone());
            rest.extend(args.cloned());
            break;
        }
        if command.git_options().takes_value(arg) {
            rest.push(arg.clone());
            rest.extend(args.next().cloned());
        } else if let Some(when) = ColorWhen::from_arg(arg) {
            color = when?;
        } else {
            rest.push(arg.clone());
        }
    }
    Ok((color, rest))
}

/// The option asking Git to show changes with each commit, if any. As in Git,
/// a later `--no-patch` cancels it, and one anywhere suppresses the patch
/// implied by line history or a merge diff mode. Quiet mode also suppresses
/// those implicit patches while leaving explicit output formats in effect.
fn changes_option(command: Command, args: &[String]) -> Option<&str> {
    let mut found = None;
    let mut merges = None;
    let mut line_history = None;
    let mut no_patch = false;
    let mut quiet = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if git::is_options_end(arg) {
            break;
        }
        if arg.starts_with("-L") {
            line_history = Some(arg.as_str());
        }
        match arg.as_str() {
            "--quiet" => quiet = true,
            "--no-quiet" => quiet = false,
            // Git also accepts -q before other short flags, as in -qw.
            _ if arg.starts_with("-q") => quiet = true,
            _ => {}
        }
        match shows_changes(arg) {
            Some(true) => found = Some(arg.as_str()),
            Some(false) => {
                found = None;
                no_patch = true;
            }
            None => {}
        }
        let value = if command.git_options().takes_value(arg) {
            args.next().map(String::as_str)
        } else {
            None
        };
        let implies_patch = |format| !matches!(format, "off" | "none");
        let merge_patch = match arg.as_str() {
            // -m selects Git's default merge diff mode without implying -p.
            "-m" | "--no-diff-merges" => Some(false),
            "-c" | "--cc" | "--dd" | "--remerge-diff" => Some(true),
            "--diff-merges" => value.map(implies_patch),
            _ => arg.strip_prefix("--diff-merges=").map(implies_patch),
        };
        if let Some(merge_patch) = merge_patch {
            merges = merge_patch.then_some(arg.as_str());
        }
    }
    found.or(line_history.or(merges).filter(|_| !no_patch && !quiet))
}

/// Whether `arg` turns showing changes on or off, if it does either.
fn shows_changes(arg: &str) -> Option<bool> {
    if let Some(long) = arg.strip_prefix("--") {
        let name = long.split_once('=').map_or(long, |(name, _)| name);
        return match name {
            "no-patch" => Some(false),
            "binary" | "check" | "compact-summary" | "cumulative" | "name-only" | "name-status"
            | "numstat" | "raw" | "shortstat" | "summary" | "unified" => Some(true),
            _ => ["patch", "stat", "dirstat"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
                .then_some(true),
        };
    }
    let (flags, option) = crate::log_format::diff_bundle(arg)?;
    if option.starts_with(['U', 'X']) {
        return Some(true);
    }
    let last = flags.chars().rfind(|flag| "pus".contains(*flag))?;
    Some(last != 's')
}

/// Reject patch output after Log has consumed its own options.
pub(crate) fn validate_log_options(git_args: &[String]) -> Result<(), String> {
    if let Some(option) = changes_option(Command::Log, git_args) {
        return Err(format!(
            "cannot print changes for {option}; add --no-patch to print only the commits"
        ));
    }
    Ok(())
}

const UNSUPPORTED: &str =
    "only log, branch, reflog, and stash lists can be printed; other views need a terminal";

/// Print the view that the arguments name, colored as `color` says unless they
/// set it too.
pub fn print(args: &[String], color: ColorWhen) -> Result<(), String> {
    let (command, _) = parse_command(args);
    // Checked before loading, which can be slow.
    if !matches!(
        command,
        Command::Log | Command::Branch | Command::Reflog | Command::Stash
    ) {
        return Err(UNSUPPORTED.into());
    }
    let (color, args) = color_option(command, args, color)?;
    let lines = lines(command, args, true)?;
    match write_lines(command, color, lines) {
        // The reader, such as head, has what it needs.
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        written => written.map_err(|error| format!("could not write output: {error}")),
    }
}

/// Write the rows of `command` to the standard output, colored as `color` says.
pub fn write_lines(
    command: Command,
    color: ColorWhen,
    lines: Vec<Line<'static>>,
) -> io::Result<()> {
    let stdout = io::stdout();
    let styled = match color {
        ColorWhen::Unspecified | ColorWhen::Auto => {
            stdout.is_terminal() && color.colors_terminal(command)
        }
        ColorWhen::Always => {
            // An explicit request takes precedence over NO_COLOR.
            crossterm::style::force_color_output(true);
            true
        }
        ColorWhen::Never => false,
    };
    let mut output = io::BufWriter::new(stdout.lock());
    if styled {
        ansi::write_lines(&mut output, lines)?;
    } else {
        ansi::write_plain_lines(&mut output, lines)?;
    }
    output.flush()
}

/// The rows of the list that `args`, without color options, name. `startup`
/// sets the session's options, which a process can do only once.
fn lines(
    command: Command,
    mut args: Vec<String>,
    startup: bool,
) -> Result<Vec<Line<'static>>, String> {
    if command == Command::Branch {
        // Rather than Git's own output for a single branch, which has its
        // format and configured colors.
        args.insert(0, OPEN_WHEN_EMPTY.into());
    }
    let mut app = match launch_in(
        &args,
        ColorWhen::Unspecified,
        startup,
        LaunchOutput::Print,
        None,
        &git::Cancel::default(),
    )? {
        Launch::Interactive(app) => app,
        Launch::Empty(message) => {
            eprintln!("glog: {message}");
            return Ok(Vec::new());
        }
        Launch::Print(_) => unreachable!("only Branches prints Git's output, unless told to open"),
    };
    // Such as a stash's patch or a linked file.
    if app.mode != Mode::Log {
        return Err(UNSUPPORTED.into());
    }
    match app.history {
        History::Branches => {
            let mut lines = detached_head(&app)?;
            lines.extend(branches::summary(&app));
            Ok(lines)
        }
        History::Log | History::Reflog | History::Stash => {
            app.settle()?;
            if let Some(error) = &app.status {
                eprintln!("glog: {error}");
            }
            Ok(ui::printed_log(&mut app))
        }
        _ => Err(UNSUPPORTED.into()),
    }
}

/// Git's line for a detached HEAD, such as `* (HEAD detached at 1a2b3c4)`,
/// which no branch in the list stands for.
fn detached_head(app: &App) -> Result<Vec<Line<'static>>, String> {
    let on_branch = (app.commits.iter())
        .filter_map(|commit| commit.branch())
        .any(|node| node.branches.iter().any(|branch| branch.current));
    if on_branch {
        return Ok(Vec::new());
    }
    Ok(branches::git_list(ColorWhen::Always)?
        .lines()
        .filter(|line| ansi::plain(line).starts_with("* "))
        .map(ansi::parse_line)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_single_branch_prints_with_glog_colors() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "first"]);
        git(&["config", "color.ui", "always"]);
        let lines = lines(Command::Branch, vec!["branch".into()], false).unwrap();
        let [line] = &lines[..] else {
            panic!("expected one branch, got {lines:?}");
        };
        assert!(line.to_string().contains("main"), "{line:?}");
        assert!(!line.to_string().contains('\u{1b}'), "{line:?}");
        assert!(line.spans.iter().any(|span| span.style.fg.is_some()));
    }

    #[test]
    fn printing_follows_configured_color() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "color.ui", "false"]);
        git(&["config", "color.branch", "always"]);
        assert!(!ColorWhen::Unspecified.colors_terminal(Command::Log));
        assert!(ColorWhen::Unspecified.colors_terminal(Command::Branch));
        assert!(ColorWhen::Always.colors_terminal(Command::Log));
    }

    #[test]
    fn options_before_a_command_keep_it_in_any_order() {
        let args = |args: &[&str]| -> Vec<_> { args.iter().map(|&arg| arg.to_owned()).collect() };
        for (options, no_pager, color) in [
            (&["--no-pager"][..], true, ColorWhen::Unspecified),
            (&["--color=auto"], false, ColorWhen::Auto),
            (&["--color=never"], false, ColorWhen::Never),
            (&["--no-pager", "--color=never"], true, ColorWhen::Never),
            (&["--color=never", "--no-pager"], true, ColorWhen::Never),
            (
                &["--no-color", "--no-pager", "--color"],
                true,
                ColorWhen::Always,
            ),
        ] {
            for command in [&["branch", "--color=x"][..], &["--help"], &["-n", "1"], &[]] {
                assert_eq!(
                    leading_options(&args(&[options, command].concat())),
                    Ok(LeadingOptions {
                        no_pager,
                        color,
                        args: &args(command),
                    })
                );
            }
        }
        assert!(leading_options(&args(&["--no-pager", "--color=sometimes", "branch"])).is_err());
    }

    #[test]
    fn a_detached_head_prints_as_in_git() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "first"]);
        git(&["checkout", "-q", "--detach"]);
        git(&["commit", "-q", "--allow-empty", "-m", "second"]);
        git(&["config", "color.ui", "always"]);
        git(&["config", "column.ui", "always"]);
        let printed = || -> Vec<_> {
            let lines = lines(Command::Branch, vec!["branch".into()], false).unwrap();
            lines.iter().map(Line::to_string).collect()
        };
        let with_branch = printed();
        assert_eq!(with_branch.len(), 2, "{with_branch:?}");
        assert!(with_branch[1].contains("main"), "{with_branch:?}");
        git(&["branch", "-qD", "main"]);
        let expected = git(&["branch", "--list", "--no-color", "--no-column"]);
        assert_eq!(printed(), [expected.trim_end()]);
        assert_eq!(with_branch[0], expected.trim_end());

        git(&["config", "color.ui", "never"]);
        git(&["config", "color.branch.current", "green"]);
        let lines = lines(Command::Branch, vec!["branch".into()], false).unwrap();
        assert!(lines[0]
            .spans
            .iter()
            .any(|span| span.style.fg == Some(ratatui::style::Color::Green)));
        let mut plain = Vec::new();
        ansi::write_plain_lines(&mut plain, lines).unwrap();
        assert_eq!(
            String::from_utf8(plain).unwrap(),
            format!("{}\n", expected.trim_end())
        );
    }

    #[test]
    fn log_format_operands_are_not_print_options() {
        for option in ["--format", "--pretty"] {
            for format in ["--stat %s", "--color=never %s"] {
                let args = [option, format, "--color=always"].map(str::to_owned);
                assert_eq!(changes_option(Command::Log, &args), None, "{args:?}");
                assert_eq!(
                    color_option(Command::Log, &args, ColorWhen::Unspecified),
                    Ok((ColorWhen::Always, args[..2].to_vec())),
                    "{args:?}"
                );
            }
        }
    }

    #[test]
    fn printing_log_rejects_output_redirection_without_touching_the_file() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "first"]);
        std::fs::write("report.txt", "existing report\n").unwrap();

        for args in [
            &["log", "--output=report.txt"][..],
            &["log", "--output", "report.txt"],
        ] {
            let args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
            let result = print(&args, ColorWhen::Never);

            assert_eq!(
                std::fs::read_to_string("report.txt").unwrap(),
                "existing report\n",
                "{args:?}"
            );
            let error = result.unwrap_err();
            assert!(error.contains("--output"), "{error}");
        }
    }

    #[test]
    fn printing_log_validates_changes_after_consuming_context_options() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "first"]);

        for context in ["-U", "--unified"] {
            let args = ["log", "-1", "--no-patch", context].map(str::to_owned);
            let printed = lines(Command::Log, args.to_vec(), false).unwrap();
            assert!(printed
                .iter()
                .any(|line| line.to_string().contains("first")));

            let mut args = args.to_vec();
            args.push("-p".to_owned());
            let error = lines(Command::Log, args, false).unwrap_err();
            assert!(error.contains("cannot print changes for -p"), "{error}");
        }
    }

    #[test]
    fn printing_keeps_a_merge_folded_when_its_branch_is_listed_first() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "base"]);
        git(&["checkout", "-qb", "side"]);
        git(&["commit", "-q", "--allow-empty", "-m", "side"]);
        git(&["checkout", "-q", "main"]);
        git(&["merge", "-q", "--no-ff", "-m", "merge", "side"]);

        // Leaves out base, so that side is the first row.
        let args = ["log", "--fold-merges", "--reverse", "-n2"].map(str::to_owned);
        let printed = lines(Command::Log, args.to_vec(), false).unwrap();
        let [merge] = &printed[..] else {
            panic!("expected only the folded merge, got {printed:?}");
        };
        assert!(merge.to_string().contains("1 merged commit"), "{merge:?}");
    }

    #[test]
    fn printing_line_history_accepts_bundled_quiet() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        std::fs::write("file.txt", "first line\n").unwrap();
        git(&["add", "file.txt"]);
        git(&["commit", "-qm", "add file"]);

        let args = ["log", "-qw", "-L1,1:file.txt"].map(str::to_owned);
        let printed = lines(Command::Log, args.to_vec(), false).unwrap();
        let [commit] = &printed[..] else {
            panic!("expected one commit row, got {printed:?}");
        };
        assert!(commit.to_string().contains("add file"), "{commit:?}");
    }

    #[test]
    fn quiet_suppresses_implicit_patches() {
        for implied in ["-L1,2:f", "--diff-merges=first-parent"] {
            for quiet in ["--quiet", "-q", "-qw"] {
                for args in [[implied, quiet], [quiet, implied]] {
                    let args = args.map(str::to_owned);
                    assert_eq!(changes_option(Command::Log, &args), None, "{args:?}");
                }
                for override_option in ["-p", "--no-quiet"] {
                    let args = [implied, quiet, override_option].map(str::to_owned);
                    let expected = if override_option == "-p" {
                        "-p"
                    } else {
                        implied
                    };
                    assert_eq!(
                        changes_option(Command::Log, &args),
                        Some(expected),
                        "{args:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn options_showing_changes_are_found() {
        let option = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(|&arg| arg.to_owned()).collect();
            changes_option(Command::Log, &args).map(str::to_owned)
        };
        for arg in [
            "-p",
            "-wp",
            "-U5",
            "-L1,2:f",
            "-c",
            "--cc",
            "--dd",
            "--remerge-diff",
            "--stat=80",
            "--name-only",
            "--diff-merges=on",
        ] {
            assert_eq!(option(&["-n", "2", arg]).as_deref(), Some(arg));
        }
        assert_eq!(option(&["-L", "1,2:f"]).as_deref(), Some("-L"));
        assert_eq!(
            option(&["--diff-merges", "on"]).as_deref(),
            Some("--diff-merges")
        );
        assert_eq!(option(&["-p", "--diff-merges=off"]).as_deref(), Some("-p"));
        assert_eq!(
            option(&["-p", "--diff-merges=on", "-m"]).as_deref(),
            Some("-p")
        );
        assert_eq!(
            option(&["-m", "--diff-merges=on"]).as_deref(),
            Some("--diff-merges=on")
        );
        assert_eq!(option(&["--no-patch", "--cc", "-p"]).as_deref(), Some("-p"));
        for args in [
            &["-n", "2", "main"][..],
            &["--grep", "-p"],
            &["-S", "-p"],
            &["-Sup"],
            &["-L1,2:f", "-s"],
            &["--no-patch", "-L1,2:f"],
            &["-s", "-L", "1,2:f"],
            &["-p", "--no-patch"],
            &["--diff-merges=off"],
            &["--diff-merges", "none"],
            &["--diff-merges=on", "--no-diff-merges"],
            &["--diff-merges=on", "-m"],
            &["--cc", "-m"],
            &["-s", "--diff-merges=on"],
            &["--no-patch", "-c"],
            &["--no-patch", "--cc"],
            &["--no-patch", "--dd"],
            &["--no-patch", "--remerge-diff"],
            &["--", "-p"],
        ] {
            assert_eq!(option(args), None, "{args:?}");
        }
    }
}
