//! Patch display preferences shared by every view in a session.

use crate::log_format::GitOptions;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
    sync::{Mutex, OnceLock},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorMoved {
    No,
    Default,
    Plain,
    Blocks,
    Zebra,
    DimmedZebra,
}

impl ColorMoved {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::No => "no",
            Self::Default => "default",
            Self::Plain => "plain",
            Self::Blocks => "blocks",
            Self::Zebra => "zebra",
            Self::DimmedZebra => "dimmed-zebra",
        }
    }

    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "no" => Ok(Self::No),
            "default" => Ok(Self::Default),
            "plain" => Ok(Self::Plain),
            "blocks" => Ok(Self::Blocks),
            "zebra" => Ok(Self::Zebra),
            "dimmed-zebra" | "dimmed_zebra" => Ok(Self::DimmedZebra),
            _ => Err(format!(
                "invalid --color-moved mode {value:?}; expected no, default, plain, blocks, zebra, or dimmed-zebra"
            )),
        }
    }
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Options {
    color_moved: Option<ColorMoved>,
    color_moved_ws: Option<String>,
    context: Option<u32>,
}

fn parse_whitespace(value: &str) -> Result<String, String> {
    let mut indentation = false;
    let mut ignore = false;
    for mode in value.split(',') {
        match mode {
            "no" => {}
            "ignore-space-at-eol" | "ignore-space-change" | "ignore-all-space" => ignore = true,
            "allow-indentation-change" => indentation = true,
            _ => return Err(format!("invalid --color-moved-ws mode {mode:?}; expected no, ignore-space-at-eol, ignore-space-change, ignore-all-space, or allow-indentation-change")),
        }
    }
    if indentation && ignore {
        return Err("--color-moved-ws: allow-indentation-change cannot be combined with other whitespace modes".into());
    }
    Ok(value.to_owned())
}

/// Consume session flags without consuming Git's patterns or literal pathspecs.
pub fn parse_args(args: &[String]) -> Result<(Options, Vec<String>), String> {
    parse_command_args(args, GitOptions::Log)
}

/// [`parse_args`] for a command whose arguments follow `options`.
pub fn parse_command_args(
    args: &[String],
    options: GitOptions,
) -> Result<(Options, Vec<String>), String> {
    parse(args, false, options)
}

/// [`parse_args`] for commands that show commits' own patches, where Git's
/// `-U` also sets the session's context lines. Forwarded to `git log`, it
/// would make Git generate every listed commit's patch.
pub fn parse_commit_args(args: &[String]) -> Result<(Options, Vec<String>), String> {
    parse(args, true, GitOptions::Log)
}

fn parse(
    args: &[String],
    unified: bool,
    git_options: GitOptions,
) -> Result<(Options, Vec<String>), String> {
    let mut options = Options::default();
    let mut rest = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if crate::git::is_options_end(arg) {
            rest.push(arg.clone());
            rest.extend(args.cloned());
            break;
        }
        if git_options.takes_value(arg) {
            rest.push(arg.clone());
            if let Some(value) = args.next() {
                rest.push(value.clone());
            }
        } else if arg == "--color-moved" {
            options.color_moved = Some(ColorMoved::Zebra);
        } else if arg == "--no-color-moved" {
            options.color_moved = Some(ColorMoved::No);
        } else if let Some(value) = arg.strip_prefix("--color-moved=") {
            options.color_moved = Some(ColorMoved::parse(value)?);
        } else if arg == "--no-color-moved-ws" {
            options.color_moved_ws = Some("no".into());
        } else if let Some(value) = arg.strip_prefix("--color-moved-ws=") {
            options.color_moved_ws = Some(parse_whitespace(value)?);
        } else if let Some(value) = arg.strip_prefix("--context=") {
            let lines = value
                .parse()
                .map_err(|_| format!("invalid --context {value:?}; expected a line count"))?;
            options.context = Some(lines);
        } else if let Some((flags, lines)) = unified.then(|| commit_context(arg)).flatten() {
            if !flags.is_empty() {
                rest.push(format!("-{flags}"));
            }
            // Bare -U and --unified keep the existing context.
            options.context = lines.or(options.context);
        } else {
            rest.push(arg.clone());
        }
    }
    Ok((options, rest))
}

/// Flags to forward to Git and the optional line count requested by -U.
fn commit_context(arg: &str) -> Option<(&str, Option<u32>)> {
    if arg == "--unified" {
        return Some(("", None));
    }
    if arg.starts_with("--") {
        return unified_context(arg).map(|lines| ("", Some(lines)));
    }
    let (flags, option) = crate::log_format::diff_bundle(arg)?;
    let value = option.strip_prefix('U')?;
    let lines = if value.is_empty() {
        None
    } else {
        Some(parse_unified_count(value)?)
    };
    Some((flags, lines))
}

// Fixed before starting background readers; all views share the CLI override.
static SESSION_OPTIONS: OnceLock<Options> = OnceLock::new();

pub fn initialize(options: Options) {
    *CONTEXT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = options.context;
    SESSION_OPTIONS
        .set(options)
        .expect("patch options initialized once");
}

/// Whether this session's options are already set.
pub fn initialized() -> bool {
    SESSION_OPTIONS.get().is_some()
}

/// The session flags that reproduce this session's options, including
/// context lines adjusted since it started.
pub fn session_args() -> Vec<String> {
    let options = SESSION_OPTIONS.get();
    let color_moved = options
        .and_then(|options| options.color_moved)
        .map(|mode| format!("--color-moved={}", mode.as_str()));
    let color_moved_ws = options
        .and_then(|options| options.color_moved_ws.as_deref())
        .map(|whitespace| format!("--color-moved-ws={whitespace}"));
    let context = session_context().map(|lines| format!("--context={lines}"));
    [color_moved, color_moved_ws, context]
        .into_iter()
        .flatten()
        .collect()
}

/// Retain Git's configured mode and whitespace policy unless overridden.
/// Only supply our mode default when colorMoved is absent.
pub fn apply(command: &mut Command, directory: Option<&Path>) {
    // Status and watch mode build a patch command per file on every refresh,
    // so read each repository's setting once per session.
    static DEFAULTS: Mutex<BTreeMap<Option<PathBuf>, Option<ColorMoved>>> =
        Mutex::new(BTreeMap::new());
    let defaults = || {
        DEFAULTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    };
    let mode = SESSION_OPTIONS
        .get()
        .and_then(|options| options.color_moved)
        .or_else(|| {
            let key = directory.map(Path::to_path_buf);
            if let Some(&mode) = defaults().get(&key) {
                return mode;
            }
            // Run Git without the lock so readers of other repositories don't
            // wait on it. Concurrent first reads may both run it, harmlessly.
            let mode = default_mode(directory);
            *defaults().entry(key).or_insert(mode)
        });
    apply_mode(command, mode);
    // Options such as -U0 still take precedence over this configuration.
    if let Some(lines) = session_context() {
        command.args(["-c", &format!("diff.context={lines}")]);
    }
    if let Some(whitespace) = SESSION_OPTIONS
        .get()
        .and_then(|options| options.color_moved_ws.as_deref())
    {
        command.args(["-c", &format!("diff.colorMovedWS={whitespace}")]);
    }
}

/// Context lines chosen during this session; None keeps Git's setting.
static CONTEXT: Mutex<Option<u32>> = Mutex::new(None);

/// The context lines chosen during this session, if any.
pub fn session_context() -> Option<u32> {
    *CONTEXT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The context lines patches show without their own `-U`: the session's or
/// else the repository's `diff.context`.
pub fn effective_context(directory: Option<&Path>) -> u32 {
    session_context().unwrap_or_else(|| configured_context(directory))
}

/// Grow or shrink patch context from the patch's own `-U` option, given as
/// `explicit`, or else the session's count or the repository's
/// `diff.context`, and return the new count, which becomes the session's.
pub fn adjust_context(delta: i32, explicit: Option<u32>, directory: Option<&Path>) -> u32 {
    let mut context = CONTEXT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let current = explicit
        .or(*context)
        .unwrap_or_else(|| configured_context(directory));
    let lines = current.saturating_add_signed(delta);
    *context = Some(lines);
    lines
}

/// The context lines that Git diff options such as `-U5` set, the last
/// taking effect as in Git. They take precedence over the session's.
pub fn explicit_context(args: &[String]) -> Option<u32> {
    args.iter()
        .take_while(|arg| !crate::git::is_options_end(arg))
        .filter_map(|arg| unified_context(arg))
        .last()
}

pub(crate) fn unified_context(arg: &str) -> Option<u32> {
    // Git treats an empty value on the long option as zero context.
    if arg == "--unified=" {
        return Some(0);
    }
    arg.strip_prefix("--unified=")
        .or_else(|| arg.strip_prefix("-U"))
        .and_then(parse_unified_count)
}

fn parse_unified_count(value: &str) -> Option<u32> {
    // Git accepts leading ASCII whitespace and signed zero.
    let lines: i64 = value.trim_ascii_start().parse().ok()?;
    u32::try_from(lines).ok()
}

/// Diff options with their context lines set to `lines`.
pub fn with_context(args: &[String], lines: u32) -> Vec<String> {
    let options = args
        .iter()
        .position(|arg| crate::git::is_options_end(arg))
        .unwrap_or(args.len());
    let mut args = args.to_vec();
    for arg in &mut args[..options] {
        if unified_context(arg).is_some() {
            *arg = format!("--unified={lines}");
        }
    }
    args
}

/// Forget the session's context lines, as tests that adjust them must.
#[cfg(test)]
pub fn reset_context() {
    *CONTEXT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

fn configured_context(directory: Option<&Path>) -> u32 {
    directory
        .map_or_else(crate::git::read_command, crate::git::read_command_in)
        .args(["config", "--get", "--type=int", "diff.context"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8_lossy(&output.stdout).trim().parse().ok())
        .unwrap_or(3)
}

fn default_mode(directory: Option<&Path>) -> Option<ColorMoved> {
    directory
        .map_or_else(crate::git::read_command, crate::git::read_command_in)
        .args(["config", "--get", "diff.colorMoved"])
        .output()
        .ok()
        .filter(|output| output.status.code() == Some(1))
        .map(|_| ColorMoved::Zebra)
}

fn apply_mode(command: &mut Command, mode: Option<ColorMoved>) {
    if let Some(mode) = mode {
        command.args(["-c", &format!("diff.colorMoved={}", mode.as_str())]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::{git, CurrentDirGuard, TestDirectory};

    #[test]
    fn adjusting_context_rewrites_explicit_unified_options() {
        let args = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        let explicit = args(&["-U10", "A", "--unified=7", "B", "--", "-U1"]);
        assert_eq!(explicit_context(&explicit), Some(7));
        assert_eq!(
            with_context(&explicit, 4),
            args(&["--unified=4", "A", "--unified=4", "B", "--", "-U1"])
        );
    }

    #[test]
    fn bare_unified_keeps_existing_context_for_commit_patches() {
        for flag in ["-U", "--unified"] {
            let args = [flag.to_owned(), "HEAD".to_owned()];
            assert_eq!(
                parse_commit_args(&args).unwrap(),
                (Options::default(), vec!["HEAD".to_owned()]),
                "{flag}"
            );
            let with_context = ["-U0".to_owned(), flag.to_owned(), "HEAD".to_owned()];
            let (options, rest) = parse_commit_args(&with_context).unwrap();
            assert_eq!(options.context, Some(0), "{flag}");
            assert_eq!(rest, ["HEAD"], "{flag}");
            assert_eq!(
                parse_args(&args).unwrap(),
                (Options::default(), args.to_vec())
            );
        }
    }

    #[test]
    fn unified_sets_the_session_context_of_commit_patches() {
        let args = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        for (given, context) in [
            (&["-U0"][..], 0),
            (&["--unified=7"], 7),
            (&["--unified="], 0),
            (&["-U-0"], 0),
            (&["--unified= 0"], 0),
            (&["-wU-0"], 0),
            (&["--context=2", "-U5"], 5),
            (&["-U5", "--context=2"], 2),
        ] {
            let (options, rest) = parse_commit_args(&args(given)).unwrap();
            assert_eq!(options.context, Some(context), "{given:?}");
            let expected = if given == ["-wU-0"] { &["-w"][..] } else { &[] };
            assert_eq!(rest, expected, "{given:?}");
        }
        let literal = args(&["--grep", "-U1", "HEAD", "--", "-U2"]);
        assert_eq!(
            parse_commit_args(&literal).unwrap(),
            (Options::default(), literal)
        );
        // Diff keeps its own -U apart from the session's context.
        let diff = args(&["-U3"]);
        assert_eq!(parse_args(&diff).unwrap(), (Options::default(), diff));
    }

    #[test]
    fn bundled_unified_sets_context_without_consuming_option_values() {
        let args = ["-wU0", "-bwU", "-SU5", "-wI", "-wU7", "HEAD"].map(str::to_owned);
        let (options, rest) = parse_commit_args(&args).unwrap();
        assert_eq!(options.context, Some(0));
        assert_eq!(rest, ["-w", "-bw", "-SU5", "-wI", "-wU7", "HEAD"]);
    }

    #[test]
    fn log_preserves_unified_shaped_values_of_git_options() {
        for flag in [
            "--exclude",
            "--glob",
            "--decorate-refs",
            "--decorate-refs-exclude",
        ] {
            let args = [flag, "-U3", "--all", "-U7"].map(str::to_owned);
            let (options, rest) = parse_commit_args(&args).unwrap();
            assert_eq!(options.context, Some(7));
            assert_eq!(rest, [flag, "-U3", "--all"]);
            let (_, _, git_args) = crate::log_format::parse_args(&rest).unwrap();
            assert_eq!(git_args, rest);
        }
    }

    #[test]
    fn log_preserves_unified_shaped_diff_option_values() {
        for (flag, value) in [
            ("-I", "-U3"),
            ("-pI", "-U"),
            ("--ignore-matching-lines", "--unified"),
            ("--anchored", "--unified=3"),
            ("--word-diff-regex", "-U3"),
            ("--rotate-to", "-U3"),
            ("--skip-to", "-U3"),
        ] {
            let args = ["HEAD", flag, value, "-U7"].map(str::to_owned);
            let (options, rest) = parse_commit_args(&args).unwrap();
            assert_eq!(options.context, Some(7), "{flag}");
            assert_eq!(rest, ["HEAD", flag, value], "{flag}");
            let (_, _, forwarded) = crate::log_format::parse_args(&rest).unwrap();
            assert_eq!(forwarded, rest, "{flag}");
        }
    }

    #[test]
    fn session_flags_preserve_patterns_paths_and_other_options() {
        let parse =
            |args: &[&str]| parse_args(&args.iter().map(|arg| (*arg).into()).collect::<Vec<_>>());
        for mode in [
            "no",
            "default",
            "plain",
            "blocks",
            "zebra",
            "dimmed-zebra",
            "dimmed_zebra",
        ] {
            let (selected, rest) = parse(&[&format!("--color-moved={mode}"), "HEAD"]).unwrap();
            assert_eq!(selected.color_moved, Some(ColorMoved::parse(mode).unwrap()));
            assert_eq!(rest, ["HEAD"]);
        }
        assert_eq!(
            parse(&["--color-moved", "--no-color-moved"])
                .unwrap()
                .0
                .color_moved,
            Some(ColorMoved::No)
        );
        assert_eq!(
            parse(&["--no-color-moved", "--color-moved"])
                .unwrap()
                .0
                .color_moved,
            Some(ColorMoved::Zebra)
        );
        assert!(parse(&["--color-moved="]).is_err());
        assert!(parse(&["--color-moved=unknown"]).is_err());
        for args in [
            vec!["--grep", "--color-moved"],
            vec!["--author", "--no-color-moved"],
            vec!["-S", "--color-moved=zebra"],
            vec!["--", "--color-moved", "--no-color-moved"],
        ] {
            let (mode, rest) = parse(&args).unwrap();
            assert_eq!(mode, Options::default());
            assert_eq!(rest, args);
        }
        let (mode, rest) = parse(&["--watch", "--no-color-moved", "--hide-types=test"]).unwrap();
        assert_eq!(mode.color_moved, Some(ColorMoved::No));
        let (_, options, _) = crate::log_format::parse_args(&rest).unwrap();
        assert!(options.watch);
    }

    #[test]
    fn whitespace_flags_are_session_options() {
        for flag in [
            "--color-moved-ws=allow-indentation-change",
            "--color-moved-ws=ignore-space-change,ignore-space-at-eol",
            "--no-color-moved-ws",
        ] {
            let (options, rest) = parse_args(&[flag.into(), "HEAD".into()]).unwrap();
            assert_eq!(
                options.color_moved_ws.as_deref(),
                Some(flag.strip_prefix("--color-moved-ws=").unwrap_or("no"))
            );
            assert_eq!(
                rest,
                ["HEAD"],
                "{flag} must not reach the Show revision parser"
            );
        }
    }

    #[test]
    fn whitespace_overrides_preserve_patterns_paths_and_git_modes() {
        let parse =
            |args: &[&str]| parse_args(&args.iter().map(|arg| (*arg).into()).collect::<Vec<_>>());
        for args in [
            vec!["--grep", "--color-moved-ws=allow-indentation-change"],
            vec!["-S", "--no-color-moved-ws"],
            vec![
                "--",
                "--color-moved-ws=allow-indentation-change",
                "--no-color-moved-ws",
            ],
        ] {
            let (options, rest) = parse(&args).unwrap();
            assert_eq!(options, Options::default());
            assert_eq!(rest, args);
        }
        for mode in [
            "no",
            "ignore-space-at-eol",
            "ignore-space-change",
            "ignore-all-space",
            "allow-indentation-change",
            "ignore-space-at-eol,ignore-space-change",
        ] {
            let (options, _) = parse(&[&format!("--color-moved-ws={mode}")]).unwrap();
            assert_eq!(options.color_moved_ws.as_deref(), Some(mode));
        }
        let (options, _) = parse(&[
            "--color-moved-ws=allow-indentation-change",
            "--no-color-moved-ws",
        ])
        .unwrap();
        assert_eq!(options.color_moved_ws.as_deref(), Some("no"));
        let (options, _) = parse(&[
            "--no-color-moved-ws",
            "--color-moved-ws=allow-indentation-change",
        ])
        .unwrap();
        assert_eq!(
            options.color_moved_ws.as_deref(),
            Some("allow-indentation-change")
        );
        for mode in ["", "unknown", "ignore-all-space,allow-indentation-change"] {
            assert!(parse(&[&format!("--color-moved-ws={mode}")]).is_err());
        }
    }

    fn patch(mode: Option<ColorMoved>, directory: Option<&Path>) -> String {
        let mut command = crate::git::read_command();
        if let Some(directory) = directory {
            command.current_dir(directory);
        }
        apply_mode(&mut command, mode.or_else(|| default_mode(directory)));
        let output = command
            .args(["diff", "--color=always", "--no-ext-diff", "--no-textconv"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    fn moved_colors_preserve_git_and_session_overrides() {
        const CHILD: &str = "GLOG_TEST_MOVED_COLORS_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // Check the unset default without inheriting a developer's config.
            let directory = TestDirectory::new();
            let _cwd = CurrentDirGuard::enter(directory.path());
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "patch_options::tests::moved_colors_preserve_git_and_session_overrides",
                ])
                .env(CHILD, "1")
                .env("GIT_CONFIG_GLOBAL", directory.path().join("absent-config"))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env_remove("GIT_CONFIG_COUNT")
                .env_remove("GIT_CONFIG_PARAMETERS")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        }
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let first = "fn first_function() {\n    alpha_operation();\n    beta_operation();\n}\n";
        let second = "fn second_function() {\n    gamma_operation();\n    delta_operation();\n}\n";
        std::fs::write("file.rs", format!("{first}\n{second}")).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        std::fs::write("file.rs", format!("{second}\n{first}")).unwrap();
        let zebra = patch(Some(ColorMoved::Zebra), None);
        let plain = patch(Some(ColorMoved::No), None);
        assert_ne!(zebra, plain);
        assert_eq!(crate::ansi::plain(&zebra), crate::ansi::plain(&plain));
        assert_eq!(patch(None, None), zebra);
        for disabled in ["false", "no"] {
            git(&["config", "diff.colorMoved", disabled]);
            assert_eq!(patch(None, None), plain);
            assert_eq!(patch(Some(ColorMoved::Zebra), None), zebra);
        }
        git(&["config", "diff.colorMoved", "blocks"]);
        assert_eq!(patch(None, None), patch(Some(ColorMoved::Blocks), None));
        assert_eq!(patch(Some(ColorMoved::No), None), plain);

        // Git's whitespace policy still controls whether reindented blocks
        // count as moves; the session option changes only their display mode.
        let indent = |text: &str| {
            text.lines()
                .map(|line| format!("    {line}\n"))
                .collect::<String>()
        };
        std::fs::write("file.rs", format!("{}\n{}", indent(second), indent(first))).unwrap();
        git(&["config", "diff.colorMovedWS", "no"]);
        assert_eq!(
            patch(Some(ColorMoved::Zebra), None),
            patch(Some(ColorMoved::No), None)
        );
        git(&["config", "diff.colorMovedWS", "allow-indentation-change"]);
        assert_ne!(
            patch(Some(ColorMoved::Zebra), None),
            patch(Some(ColorMoved::No), None)
        );

        // Querying a child repository must use its own configuration.
        git(&["config", "--unset", "diff.colorMoved"]);
        git(&["init", "-q", "child"]);
        git(&["-C", "child", "config", "diff.colorMoved", "false"]);
        let child = directory.path().join("child");
        let mut command = crate::git::patch_command_in(&child);
        let output = command
            .args(["config", "--get", "diff.colorMoved"])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "false");

        // Delta must retain the distinction without changing patch positions.
        let colored = crate::git::format_output(zebra.into_bytes()).unwrap();
        let uncolored = crate::git::format_output(plain.into_bytes()).unwrap();
        assert_ne!(colored, uncolored);
        assert_eq!(crate::ansi::plain(&colored), crate::ansi::plain(&uncolored));

        // The CLI whitespace policy must reach Show and patches opened from
        // Log, not just Git's initial history traversal. Override repository
        // config and check the real colors of moved, reindented blocks.
        git(&["config", "diff.colorMovedWS", "no"]);
        git(&["add", "file.rs"]);
        git(&["commit", "-qm", "move and reindent"]);
        let before = crate::git::load_show_app(&["HEAD".into()]).unwrap();
        assert!(before.status.is_none(), "{:?}", before.status);
        let (options, args) = parse_args(&[
            "--color-moved-ws=allow-indentation-change".into(),
            "HEAD".into(),
        ])
        .unwrap();
        initialize(options);
        let mut show = crate::git::load_show_app(&args).unwrap();
        assert!(show.status.is_none(), "{:?}", show.status);
        assert_ne!(before.show_text, show.show_text);
        assert_eq!(
            crate::ansi::plain(&before.show_text),
            crate::ansi::plain(&show.show_text)
        );
        let expected = show.show_text.clone();
        show.switch_mode();
        show.switch_mode();
        assert_eq!(show.show_text, expected);
        let (_, _, args) = crate::log_format::parse_args(&args).unwrap();
        let mut log = crate::app::App::new(crate::git::load_log(&args).unwrap());
        log.switch_mode();
        assert_eq!(log.show_text, expected);

        // Session overrides also apply to patch readers in child repositories.
        let output = crate::git::patch_command_in(&child)
            .args(["config", "--get", "diff.colorMovedWS"])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            "allow-indentation-change"
        );
    }
}
