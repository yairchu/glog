//! Copying text to the clipboard of the machine the terminal runs on.
use base64::{engine::general_purpose::STANDARD, Engine};
use std::{
    io::{self, Write},
    process::{Command, Stdio},
};

/// Copy the text, returning a notice of what was done.
pub(crate) fn copy(text: &str, terminal: &mut impl Write) -> io::Result<String> {
    // Over SSH, the system's tools set the clipboard of the wrong machine.
    let remote = ["SSH_CONNECTION", "SSH_TTY"]
        .iter()
        .any(|name| std::env::var_os(name).is_some());
    if !remote && commands().into_iter().any(|command| pipe(command, text)) {
        return Ok(format!("Copied {text}"));
    }
    // The terminal sets its own clipboard, but doesn't say whether it did.
    terminal.write_all(escape_sequence(text).as_bytes())?;
    terminal.flush()?;
    Ok(format!("Asked the terminal to copy {text}"))
}

/// OSC 52.
fn escape_sequence(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", STANDARD.encode(text))
}

fn commands() -> Vec<Command> {
    let command = |name: &str, args: &[&str]| {
        let mut command = Command::new(name);
        command.args(args);
        command
    };
    if cfg!(target_os = "macos") {
        // pbcopy reads its input in the locale's encoding.
        let mut pbcopy = command("pbcopy", &[]);
        pbcopy.env("LC_ALL", "en_US.UTF-8");
        return vec![pbcopy];
    }
    if cfg!(windows) {
        return vec![command("clip.exe", &[])];
    }
    let mut commands = Vec::new();
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        commands.push(command("wl-copy", &[]));
    }
    if std::env::var_os("DISPLAY").is_some() {
        commands.push(command("xclip", &["-selection", "clipboard"]));
        commands.push(command("xsel", &["--clipboard", "--input"]));
    }
    commands
}

/// Whether the command ran and took the text.
fn pipe(mut command: Command, text: &str) -> bool {
    // Tools that stay to serve the clipboard must not hold the terminal.
    let child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return false;
    };
    let input: Vec<u8> = if cfg!(windows) {
        // clip.exe recognizes UTF-16 by its byte order mark.
        std::iter::once(0xfeff)
            .chain(text.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect()
    } else {
        text.into()
    };
    let written = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(&input).is_ok());
    child.wait().is_ok_and(|status| status.success()) && written
}
