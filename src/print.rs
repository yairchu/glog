//! Printing a view as ordinary output instead of opening it, as Git does
//! when it skips its pager.

use crate::{
    ansi,
    app::{App, History, Mode},
    branches, git, launch_in, parse_command, ui, Command, Launch, OPEN_WHEN_EMPTY,
};
use ratatui::text::Line;
use std::io::{self, IsTerminal, Write};

/// When to color printed output, as Git's `--color` sets it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorWhen {
    #[default]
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
                "auto" => Ok(Self::Auto),
                "always" => Ok(Self::Always),
                "never" => Ok(Self::Never),
                when => Err(format!(
                    "invalid --color value {when:?}; expected always, auto, or never"
                )),
            },
        })
    }
}

/// Split off a leading `--no-pager`, which like Git's goes before the command.
pub fn no_pager_option(args: &[String]) -> (bool, &[String]) {
    match args.split_first() {
        Some((first, rest)) if first == "--no-pager" => (true, rest),
        _ => (false, args),
    }
}

/// Split off the color options, which Git would otherwise apply to the output
/// that glog reads.
pub fn color_option(command: Command, args: &[String]) -> Result<(ColorWhen, Vec<String>), String> {
    let mut color = ColorWhen::default();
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

/// `args` from the command on, after any color options before it.
pub fn skip_color_options(mut args: &[String]) -> Result<&[String], String> {
    while let Some(when) = args.first().and_then(|arg| ColorWhen::from_arg(arg)) {
        when?;
        args = &args[1..];
    }
    Ok(args)
}

/// The option asking Git to show changes with each commit, if any. As in Git,
/// a later `--no-patch` cancels it, and one anywhere cancels `--diff-merges`.
fn changes_option(command: Command, args: &[String]) -> Option<&str> {
    let mut found = None;
    let mut merges = None;
    let mut no_patch = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if git::is_options_end(arg) {
            break;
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
        let format = match arg.as_str() {
            "--diff-merges" => value,
            "--no-diff-merges" => Some("off"),
            _ => arg.strip_prefix("--diff-merges="),
        };
        if let Some(format) = format {
            merges = (!matches!(format, "off" | "none")).then_some(arg.as_str());
        }
    }
    found.or(merges.filter(|_| !no_patch))
}

/// Whether `arg` turns showing changes on or off, if it does either.
fn shows_changes(arg: &str) -> Option<bool> {
    if let Some(long) = arg.strip_prefix("--") {
        let name = long.split_once('=').map_or(long, |(name, _)| name);
        return match name {
            "no-patch" => Some(false),
            "binary" | "cc" | "check" | "compact-summary" | "cumulative" | "dd" | "name-only"
            | "name-status" | "numstat" | "raw" | "remerge-diff" | "shortstat" | "summary"
            | "unified" => Some(true),
            _ => ["patch", "stat", "dirstat"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
                .then_some(true),
        };
    }
    let (flags, option) = crate::log_format::diff_bundle(arg)?;
    if option == "c" || option.starts_with(['L', 'U', 'X']) {
        return Some(true);
    }
    let last = flags.chars().rfind(|flag| "pus".contains(*flag))?;
    Some(last != 's')
}

const UNSUPPORTED: &str =
    "only log, branch, reflog, and stash lists can be printed; other views need a terminal";

/// Print the view that the arguments name.
pub fn print(args: &[String]) -> Result<(), String> {
    let (command, command_args) = parse_command(skip_color_options(args)?);
    // Checked before loading, which can be slow.
    if !matches!(
        command,
        Command::Log | Command::Branch | Command::Reflog | Command::Stash
    ) {
        return Err(UNSUPPORTED.into());
    }
    if command == Command::Log {
        if let Some(option) = changes_option(command, command_args) {
            return Err(format!(
                "cannot print changes for {option}; add --no-patch to print only the commits"
            ));
        }
    }
    let (color, args) = color_option(command, args)?;
    let lines = lines(command, args, true)?;
    let stdout = io::stdout();
    let styled = match color {
        ColorWhen::Auto => stdout.is_terminal(),
        ColorWhen::Always => {
            // An explicit request takes precedence over NO_COLOR.
            crossterm::style::force_color_output(true);
            true
        }
        ColorWhen::Never => false,
    };
    let mut output = io::BufWriter::new(stdout.lock());
    let written = if styled {
        ansi::write_lines(&mut output, lines)
    } else {
        ansi::write_plain_lines(&mut output, lines)
    };
    match written.and_then(|()| output.flush()) {
        // The reader, such as head, has what it needs.
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        written => written.map_err(|error| format!("could not write output: {error}")),
    }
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
    let mut app = match launch_in(&args, startup, false, None, &git::Cancel::default())? {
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
    Ok(branches::git_list()?
        .lines()
        .map(ansi::plain)
        .filter(|line| line.starts_with("* "))
        .map(Line::raw)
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
    fn color_options_before_a_command_keep_it() {
        for color in ["--color=never", "--color", "--no-color"] {
            let args = [color, "--color=auto", "branch"].map(str::to_owned);
            let (command, _) = parse_command(skip_color_options(&args).unwrap());
            assert_eq!(command, Command::Branch);
            let (_, launched) = color_option(command, &args).unwrap();
            assert_eq!(parse_command(&launched).0, command);
        }
        let invalid = ["--color=sometimes", "branch"].map(str::to_owned);
        assert!(skip_color_options(&invalid).is_err());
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
        for args in [
            &["-n", "2", "main"][..],
            &["--grep", "-p"],
            &["-S", "-p"],
            &["-Sup"],
            &["-L1,2:f", "-s"],
            &["-p", "--no-patch"],
            &["--diff-merges=off"],
            &["--diff-merges", "none"],
            &["--diff-merges=on", "--no-diff-merges"],
            &["-s", "--diff-merges=on"],
            &["--", "-p"],
        ] {
            assert_eq!(option(args), None, "{args:?}");
        }
    }
}
