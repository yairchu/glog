//! Printing a view as ordinary output instead of opening it, as Git does
//! when it skips its pager.

use crate::{
    ansi,
    app::{History, Mode},
    branches, git, launch_in, parse_command, ui, Command, Launch,
};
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
fn color_option(command: Command, args: &[String]) -> Result<(ColorWhen, Vec<String>), String> {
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

/// Print the view that the arguments name.
pub fn print(args: &[String]) -> Result<(), String> {
    const UNSUPPORTED: &str =
        "only log, branch, reflog, and stash lists can be printed; other views need a terminal";
    let (command, _) = parse_command(args);
    // Checked before loading, which can be slow.
    if !matches!(
        command,
        Command::Log | Command::Branch | Command::Reflog | Command::Stash
    ) {
        return Err(UNSUPPORTED.into());
    }
    let (color, args) = color_option(command, args)?;
    let lines = match launch_in(&args, true, false, None, &git::Cancel::default())? {
        Launch::Print(text) => text.lines().map(|line| line.to_owned().into()).collect(),
        Launch::Empty(message) => {
            eprintln!("glog: {message}");
            return Ok(());
        }
        Launch::Interactive(mut app) => {
            // Such as a stash's patch or a linked file.
            if app.mode != Mode::Log {
                return Err(UNSUPPORTED.into());
            }
            match app.history {
                History::Branches => branches::summary(&app),
                History::Log | History::Reflog | History::Stash => {
                    app.settle()?;
                    if let Some(error) = &app.status {
                        eprintln!("glog: {error}");
                    }
                    ui::printed_log(&mut app)
                }
                _ => return Err(UNSUPPORTED.into()),
            }
        }
    };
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
