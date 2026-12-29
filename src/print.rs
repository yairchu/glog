//! Printing a view as ordinary output instead of opening it, as Git does
//! when it skips its pager.

use crate::{ansi, branches, exit_on_esc_option, parse_command, Command};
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

/// Print the view that the arguments name.
pub fn print(args: &[String]) -> Result<(), String> {
    let (command, args) = parse_command(args);
    // Checked before loading, which can be slow.
    if command != Command::Branch {
        return Err("only glog branch can be printed; other views need a terminal".into());
    }
    let (_, args) = exit_on_esc_option(command, args);
    let (_, args) = command.parse_patch_options(&args)?;
    let (lines, color) = branches::printed(&args)?;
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
