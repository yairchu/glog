mod activity;
mod ansi;
mod app;
mod bisect;
mod blame;
mod branches;
mod clipboard;
mod code_stats;
mod commit_links;
mod compact_graph;
mod diff;
mod diff_stats;
mod dirs;
mod editor;
mod file_filters;
mod fixups;
mod git;
mod github_link;
mod github_pull_request;
mod github_search;
mod grep;
mod help;
mod hunk;
mod hunk_scopes;
mod images;
mod input;
mod item_actions;
mod key_help;
mod keys;
mod log_folds;
mod log_format;
mod message_format;
mod operation;
mod pager;
mod patch_options;
mod path_groups;
mod pins;
mod print;
mod prompt_history;
mod prompt_operands;
mod range_diff;
mod recheck;
mod restart;
mod search;
mod stash;
mod status;
mod summary_paths;
mod terminal_title;
mod ui;
mod views;

use std::{
    env, io,
    io::IsTerminal,
    process::ExitCode,
    time::{Duration, Instant},
};

use app::App;
use crossterm::{
    event::{self, DisableFocusChange, DisableMouseCapture, EnableFocusChange, EnableMouseCapture},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::Terminal;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let print::LeadingOptions {
        no_pager,
        color,
        args,
    } = match print::leading_options(&args) {
        Ok(leading) => leading,
        Err(error) => {
            eprintln!("glog: {error}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(information) = help::information(args) {
        println!("{information}");
        return ExitCode::SUCCESS;
    }
    if no_pager || !io::stdout().is_terminal() {
        return match print::print(args, color) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("glog: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let mut app = match launch_or_fall_back(args, color, true, &git::Cancel::default()) {
        Ok(Launch::Interactive(app)) => app,
        Ok(Launch::Print(text)) => {
            print!("{text}");
            return ExitCode::SUCCESS;
        }
        Ok(Launch::Empty(message)) => {
            eprintln!("glog: {message}");
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("glog: {error}");
            return ExitCode::FAILURE;
        }
    };
    app.load_histories();
    app.load_keys();
    let mut installed = restart::Installed::current();
    let launched = restart_target(&app);
    let mut terminal = match start_terminal() {
        Ok(terminal) => terminal,
        Err(error) => {
            eprintln!("glog: could not initialize terminal: {error}");
            return ExitCode::FAILURE;
        }
    };
    let mut guard = TerminalGuard(true);
    app.enable_images();
    let mut title = terminal_title::Title::new();
    let result = run(&mut terminal, &mut app, &mut title, &mut installed);
    let title_result = title.restore();
    let _ = app.images.clear(&mut io::stdout());
    let restored = title_result.and(guard.restore());
    if app.restart && result.is_ok() && restored.is_ok() {
        let session = patch_options::session_args();
        let args = restart_args(&app, launched, args, &session);
        // Dropping the views cancels their background Git commands, which
        // would otherwise outlive this process or run beside the new glog.
        drop(app);
        return installed.restart(&args);
    }
    let result = result.and_then(|message| {
        restored?;
        if let Some(picker) = app.branch_picker() {
            print::write_lines(
                Command::Branch,
                picker.branch_color.or(print::session_color()),
                branches::summary(picker),
            )?;
        }
        Ok(message)
    });
    match result {
        Ok(message) => {
            if let Some(message) = message {
                eprintln!("glog: {message}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("glog: {error}");
            ExitCode::FAILURE
        }
    }
}

enum Launch {
    Interactive(Box<App>),
    Print(String),
    Empty(&'static str),
}

/// Command-line help for a prompt such as `--help`, `grep --help`, or
/// `help grep`, which outside the prompt would name a path or branch.
fn prompt_help(value: &str) -> Option<Result<String, String>> {
    let args = shell_words::split(value).ok()?;
    match args.split_first() {
        Some((first, [])) if first == "help" => Some(Ok(help::information(&["--help".into()])?)),
        Some((first, rest)) if first == "help" => {
            let mut args = rest.to_vec();
            args.push("--help".into());
            Some(help::information(&args).ok_or_else(|| {
                format!("No help for {}; type help to list commands", rest.join(" "))
            }))
        }
        _ => help::information(&args).map(Ok),
    }
}

/// Load a command typed at the prompt, stopping early once `cancel` fires.
/// Blames opened from it use the `blame_date` of the view it was typed in,
/// unless the command requests a date style of its own. A file's path opens
/// the file, unlike on the command line, where it opens the file's log.
fn prompt_command(
    value: &str,
    blame_date: Option<&str>,
    cancel: &git::Cancel,
) -> Result<Box<App>, String> {
    // Pasted links aren't quoted for a shell, and may contain quotes.
    let link = [value.trim().to_owned()];
    let args = if !link[0].contains(char::is_whitespace) && github_link::from_args(&link).is_some()
    {
        link.to_vec()
    } else {
        shell_words::split(value).map_err(|e| e.to_string())?
    };
    // Unlike on the command line, Log isn't implied, so a mistyped command
    // or `:q` from other pagers isn't taken as a revision.
    if named_command(&args).is_none() && github_link::from_args(&args).is_none() {
        if let [path] = args.as_slice() {
            if let Some(loaded) = blame::load_typed_file(path) {
                let mut app = loaded?;
                cancel.check()?;
                app.blame_date = blame_date.map(str::to_owned);
                app.prompt_launch_args = vec!["--open-file".into(), "--".into(), path.clone()];
                return Ok(Box::new(app));
            }
        }
        let typed = args.first().map_or(value, String::as_str);
        return Err(format!(
            "Unknown command {typed}; type help to list commands"
        ));
    }
    match launch(&args, false, blame_date, cancel)? {
        Launch::Interactive(mut app) => {
            app.prompt_launch_args = args;
            Ok(app)
        }
        Launch::Empty(message) => Err(message.into()),
        Launch::Print(_) => Err("This command only prints output. Run it in the shell.".into()),
    }
}

fn launch(
    args: &[String],
    startup: bool,
    inherited_blame_date: Option<&str>,
    cancel: &git::Cancel,
) -> Result<Launch, String> {
    let output = LaunchOutput::interactive(startup);
    launch_in(
        args,
        print::ColorWhen::Unspecified,
        startup,
        output,
        inherited_blame_date,
        cancel,
    )
}

/// [`launch`] at startup. A restart whose command line no longer loads, as
/// when the branch it reopens was deleted, opens the default view with the
/// error instead, as restarts must not quit.
fn launch_or_fall_back(
    args: &[String],
    color: print::ColorWhen,
    startup: bool,
    cancel: &git::Cancel,
) -> Result<Launch, String> {
    let output = LaunchOutput::interactive(startup);
    let error = match launch_in(args, color, startup, output, None, cancel) {
        Err(error) if args.first().is_some_and(|first| first == OPEN_WHEN_EMPTY) => error,
        launched => return launched,
    };
    // The failed launch may have already set this session's options.
    let startup = startup && !patch_options::initialized();
    let default_view = [OPEN_WHEN_EMPTY.to_owned()];
    let mut launched = launch_in(&default_view, color, startup, output, None, cancel);
    if let Ok(Launch::Interactive(app)) = &mut launched {
        app.status = Some(error);
    }
    launched
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LaunchOutput {
    Interactive,
    InteractiveWithBackgroundReflog,
    Print,
}

impl LaunchOutput {
    fn interactive(startup: bool) -> Self {
        if startup && io::stdout().is_terminal() {
            Self::InteractiveWithBackgroundReflog
        } else {
            Self::Interactive
        }
    }
}

/// Load a view for interactive use or printing.
fn launch_in(
    args: &[String],
    color: print::ColorWhen,
    startup: bool,
    output: LaunchOutput,
    inherited_blame_date: Option<&str>,
    cancel: &git::Cancel,
) -> Result<Launch, String> {
    let (args, open_when_empty, resume) = split_restart_args(args);
    if let Some((settings, link)) = github_link_args(args) {
        let link = link?;
        initialize_session(settings, color, startup)?;
        let (command, mut app) = link.open(inherited_blame_date, cancel)?;
        cancel.check()?;
        app.blame_date = inherited_blame_date.map(str::to_owned);
        initialize_views(&mut app, command, &[]);
        return Ok(Launch::Interactive(Box::new(app)));
    }
    let (command, command_args) = parse_command(args);
    let (exit_on_esc, command_args) = exit_on_esc_option(command, command_args);
    let (settings, command_args) = if command.has_literal_operands() {
        (patch_options::Options::default(), command_args)
    } else {
        command.parse_patch_options(&command_args)?
    };
    let (own_color, command_args) = command.color_option(command_args)?;
    let color = own_color.or(color);
    let blame_date = if command.has_literal_operands() {
        None
    } else {
        blame::date_style(&command_args, command.git_options())
    };
    let blame_date = blame_date.or_else(|| inherited_blame_date.map(str::to_owned));
    let command_args = command_args.as_slice();
    let (log_format, mut log_options, git_args) = if command == Command::Log {
        log_format::parse_args(command_args)?
    } else {
        (
            log_format::LogFormat::default(),
            log_format::LogOptions::default(),
            command_args.to_vec(),
        )
    };
    if output == LaunchOutput::Print && command == Command::Log {
        print::validate_log_options(&git_args)?;
    }
    initialize_session(settings, color, startup)?;
    let watch = log_options.watch || command == Command::Status;
    let watch_source = match command {
        Command::Status => Some(app::WatchSource::log(Vec::new())),
        Command::Log => Some(app::WatchSource::log(git_args.clone())),
        _ => None,
    };
    let watch_snapshot = watch_source
        .as_ref()
        .filter(|_| watch)
        .map(|source| source.snapshot(None));
    let loaded = match command {
        Command::Status => status::load_app(command_args),
        Command::Show => git::load_show_app(command_args),
        Command::Diff => git::load_diff_app(command_args),
        Command::RangeDiff => range_diff::load_app(command_args),
        Command::Grep => grep::load_app(command_args, cancel),
        Command::LsFiles => grep::load_files(command_args, cancel),
        Command::GithubSearch => github_search::load_app(command_args, cancel),
        Command::GithubReadFile => github_search::load_file_app(command_args, cancel),
        Command::Reflog if output == LaunchOutput::InteractiveWithBackgroundReflog => {
            Ok(git::start_reflog_app(command_args))
        }
        Command::Reflog => git::load_reflog_app(command_args),
        Command::Stash => stash::load_app(command_args),
        Command::Bisect => bisect::load_app(command_args),
        Command::Branch => match branches::load(command_args, open_when_empty, color) {
            Ok(branches::Launch::Print(text)) => return Ok(Launch::Print(text)),
            Ok(branches::Launch::Interactive(app)) => Ok(*app),
            Err(error) => Err(error),
        },
        Command::Blame => blame::load_app(command_args, blame_date.as_deref()),
        Command::OpenFile => blame::reopen_file(command_args),
        Command::Log => match &watch_source {
            Some(source) if watch => source.load_cancellable(None, cancel),
            _ => git::load_log_cancellable(&git_args, None, cancel),
        }
        .map(App::new),
    };
    let mut app = loaded?;
    cancel.check()?;
    app.blame_date = blame_date;
    let watch = watch || app.watch;
    initialize_views(&mut app, command, &git_args);
    // Watching waits for content, as Status always does.
    app.exit_when_empty = !watch && !open_when_empty;
    if app.exit_when_empty && app.pending_reflog.is_none() && app.is_empty() {
        return Ok(Launch::Empty(command.empty_message(app.history)));
    }

    if command == Command::Log {
        app.title_revision = git::log_title_revision(&git_args);
    }

    app.exit_on_esc = exit_on_esc || log_options.exit_on_esc;
    if let Some(query) = log_options.search.take().and_then(search::Seed::query) {
        app.search = Some(query.for_patch());
    }
    if output == LaunchOutput::Print {
        // Without a cursor to keep in view, every fold stays folded.
        apply_log_filters(&mut app, log_options);
    } else {
        initialize_log_filters(&mut app, log_options);
    }

    if command == Command::Log {
        app.log_format = log_format;
    }
    if let Some(resume) = resume {
        restore_restart_mode(&mut app, resume);
    }
    app.watch = watch;
    if let Some(source) = watch_source {
        app.set_watch_source(source, watch_snapshot);
    }
    if !matches!(command, Command::GithubReadFile | Command::OpenFile) {
        app.context = args.join(" ").into();
    }
    Ok(Launch::Interactive(Box::new(app)))
}

/// The session options and link that the arguments consist of, if any,
/// such as when restarting into a link with adjusted context lines.
fn github_link_args(
    args: &[String],
) -> Option<(patch_options::Options, Result<github_link::Link, String>)> {
    let (settings, rest) = patch_options::parse_args(args).ok()?;
    Some((settings, github_link::from_args(&rest)?))
}

/// `color` is the setting of the command that starts the session, which later
/// commands use unless they have their own.
fn initialize_session(
    settings: patch_options::Options,
    color: print::ColorWhen,
    startup: bool,
) -> Result<(), String> {
    if startup {
        print::initialize_session_color(color);
        patch_options::initialize(settings);
    } else if settings != patch_options::Options::default() {
        return Err("Set --color-moved, --context, and -U options when starting glog".into());
    }
    Ok(())
}

/// What a restart reopens: the active view and, as Status and an
/// unrestricted Log share a view, whether it shows Status.
fn restart_target(app: &App) -> (views::View, bool) {
    view_target(app.views.active(), app)
}

fn view_target(view: views::View, app: &App) -> (views::View, bool) {
    (
        view,
        view == views::View::StatusLog && app.mode == app::Mode::Status,
    )
}

/// The view a restart reopens and, unless it is where the active view's
/// references began, its command line: the nearest view along them that a
/// command line reopens, such as a file or a branch's Log.
fn restart_view(app: &App) -> (&App, Option<Vec<String>>) {
    let mut view = app;
    loop {
        let file = view
            .commits
            .get(view.selected)
            .filter(|_| view.mode == app::Mode::Log && view.file_view())
            .and_then(git::Commit::blame)
            .and_then(blame::BlameLine::file_restart_args);
        if let Some(args) = file.or_else(|| view.followed_args().map(<[String]>::to_vec)) {
            return (view, Some(args));
        }
        match view.followed_from() {
            Some(origin) => view = origin,
            None => return (view, None),
        }
    }
}

/// Open the view even with nothing to show, rather than saying so or
/// printing it and exiting, as restarts must not quit.
const OPEN_WHEN_EMPTY: &str = "--open-when-empty";
const RESTART_SHOW: &str = "--restart-show=";
const RESTART_LOG: &str = "--restart-log";

enum RestartMode<'a> {
    Log,
    Show(&'a str),
}

/// Split the internal restart arguments from the original command line:
/// whether to open the view even when empty, and the mode to restore.
fn split_restart_args(args: &[String]) -> (&[String], bool, Option<RestartMode<'_>>) {
    let (args, open_when_empty) = match args.split_first() {
        Some((first, rest)) if first == OPEN_WHEN_EMPTY => (rest, true),
        _ => (args, false),
    };
    let (args, mode) = split_restart_mode(args);
    (args, open_when_empty, mode)
}

fn split_restart_mode(args: &[String]) -> (&[String], Option<RestartMode<'_>>) {
    let Some((first, rest)) = args.split_first() else {
        return (args, None);
    };
    if first == RESTART_LOG {
        (rest, Some(RestartMode::Log))
    } else if let Some(hash) = first.strip_prefix(RESTART_SHOW) {
        (rest, Some(RestartMode::Show(hash)))
    } else {
        (args, None)
    }
}

fn restore_restart_mode(app: &mut App, mode: RestartMode<'_>) {
    let was_show = app.mode == app::Mode::Show;
    let RestartMode::Show(hash) = mode else {
        if was_show {
            app.switch_mode();
        }
        return;
    };
    if was_show {
        if app
            .commits
            .get(app.selected)
            .is_some_and(|commit| commit.hash == hash)
        {
            return;
        }
        app.switch_mode();
    }
    if let Some(index) = app
        .commits
        .iter()
        .position(|commit| commit.kind == git::CommitKind::Revision && commit.hash == hash)
    {
        app.log_folds.reveal(index, &app.commits);
        app.selected = index;
        app.switch_mode();
    } else if was_show {
        app.switch_mode();
    }
}

/// The command line that reopens the active view with this session's
/// options, even if it is left with nothing to show: the launch command for
/// the view it opened, including typed commands, which work differently on
/// the command line.
fn restart_args(
    app: &App,
    launched: (views::View, bool),
    launch_args: &[String],
    session: &[String],
) -> Vec<String> {
    let mut args = reopen_args(app, launched, launch_args, session);
    args.insert(0, OPEN_WHEN_EMPTY.to_owned());
    // Before the command, where it applies whichever view reopens.
    if let Some(color) = print::session_color().arg() {
        args.insert(0, color.to_owned());
    }
    args
}

/// The command line that reopens the active view, as for [`restart_args`].
fn reopen_args(
    app: &App,
    launched: (views::View, bool),
    launch_args: &[String],
    session: &[String],
) -> Vec<String> {
    use views::View;
    let views = &app.views;
    let exit_on_esc = app.exit_on_esc;
    let (app, mut followed) = restart_view(app);
    let target = view_target(views.active(), app);
    let reopened: Vec<String>;
    if let Some(args) = followed.as_mut().filter(|_| exit_on_esc) {
        args.insert(1, "--exit-on-esc".into());
    }
    let args = if let Some(args) = followed.as_deref() {
        args
    } else if let Some(args) = views.active_command_args() {
        args
    } else if target == launched || target.0 == View::Original {
        launch_args
    } else {
        let defaults: &[&str] = match target {
            (View::StatusLog, true) => &["status"],
            (View::StatusLog, false) => &[],
            (View::Branches, _) => &["branch", "--watch"],
            (View::Stashes, _) => &["stash", "--watch"],
            (View::Reflog, _) => &["reflog", "--watch"],
            (View::Files, _) => &["ls-files", "--watch", "--", grep::EVERY_FILE],
            (View::Bisect, _) => &["bisect", "--watch"],
            (View::Original | View::Command(_), _) => unreachable!(),
        };
        reopened = defaults.iter().map(|&arg| arg.to_owned()).collect();
        &reopened
    };
    let (args, _, _) = split_restart_args(args);
    let command = parse_command(args).0;
    if command.has_literal_operands() {
        return args.to_vec();
    }
    // + and - rewrite the shown commit's own -U when it has one.
    let selected = app.commits.get(app.selected);
    let shown = selected.and_then(|commit| patch_options::explicit_context(&commit.diff_args));
    let mut restarted = match shown {
        Some(lines) => with_session_args(&patch_options::with_context(args, lines), session),
        None => with_session_args(args, session),
    };
    // Keep the Log command so leaving Show returns to the same history.
    if app.mode == app::Mode::Log && command == Command::Show {
        restarted.insert(0, RESTART_LOG.to_owned());
    } else if let Some(commit) = selected.filter(|commit| {
        app.mode == app::Mode::Show
            && matches!(command, Command::Log | Command::Show)
            && commit.kind == git::CommitKind::Revision
            && github_link_args(args).is_none()
    }) {
        restarted.insert(0, format!("{RESTART_SHOW}{}", commit.hash));
    }
    restarted
}

/// A command line with its session flags replaced by `session`, which
/// follow the command's name and any `--exit-on-esc`.
fn with_session_args(args: &[String], session: &[String]) -> Vec<String> {
    let (command, command_args) = parse_command(args);
    if command.has_literal_operands() {
        return args.to_vec();
    }
    let leading = exit_on_esc_index(command, command_args).map_or(0, |index| index + 1);
    let (leading, options) = command_args.split_at(leading);
    let Ok((_, rest)) = command.parse_patch_options(options) else {
        return args.to_vec();
    };
    let name = &args[..args.len() - command_args.len()];
    [name, leading, session, &rest].concat()
}

fn initialize_views(app: &mut App, command: Command, git_args: &[String]) {
    let view = match command {
        Command::Status => views::View::StatusLog,
        // A scoped Log cannot include the repository-wide working tree. Keep
        // it separately so Status and Log can open an unrestricted view.
        // An unrestricted Log shares this slot even when initially unwatched:
        // W adds the Working tree entry, which opens Status with Enter or Tab.
        Command::Log if git::log_shows_working_tree(git_args) => views::View::StatusLog,
        Command::Branch => views::View::Branches,
        Command::Stash => views::View::Stashes,
        Command::Reflog => views::View::Reflog,
        Command::Bisect => views::View::Bisect,
        // A list limited to some paths is kept apart from the whole one.
        Command::LsFiles if app.views.active() == views::View::Files => views::View::Files,
        _ => {
            app.views.original_label = Some(match command {
                Command::Log => "Log",
                Command::Show => "Show",
                Command::Diff => "Diff",
                Command::Blame => "Blame",
                Command::RangeDiff => "Range diff",
                Command::Grep => "Grep",
                Command::LsFiles => "ls-files",
                Command::OpenFile => "File",
                Command::GithubSearch => "GitHub search",
                Command::GithubReadFile => "GitHub file",
                _ => unreachable!(),
            });
            views::View::Original
        }
    };
    app.views.activate(view);
}

/// Fold and filter the Log, keeping its cursor on a visible row.
fn initialize_log_filters(app: &mut App, options: log_format::LogOptions) {
    if app.history != app::History::Log {
        return;
    }
    apply_log_filters(app, options);
    app.log_folds.reveal(app.selected, &app.commits);
    if app.mode == app::Mode::Log {
        app.top();
    }
}

fn apply_log_filters(app: &mut App, options: log_format::LogOptions) {
    if app.history != app::History::Log {
        return;
    }
    app.log_folds.ascii_graph = options.ascii_graph;
    app.log_folds.start_collapsed = options.fold_merges;
    app.log_folds.hidden_types = options.hidden_types;
    app.log_folds.hide_merges = options.hide_merges;
    // As on watch refreshes, a failure leaves the Log unfolded and says why.
    app.refresh_log_folds();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Command {
    Log,
    Reflog,
    Blame,
    Stash,
    Branch,
    Bisect,
    Show,
    Diff,
    RangeDiff,
    Grep,
    LsFiles,
    OpenFile,
    GithubSearch,
    GithubReadFile,
    Status,
}

impl Command {
    /// Whether operands must bypass the shared display-option parser.
    fn has_literal_operands(self) -> bool {
        matches!(
            self,
            Command::Grep | Command::LsFiles | Command::GithubSearch | Command::GithubReadFile
        )
    }

    /// Split off the session's patch options from the command's arguments.
    fn parse_patch_options(
        self,
        args: &[String],
    ) -> Result<(patch_options::Options, Vec<String>), String> {
        match self {
            Command::Log | Command::Show => patch_options::parse_commit_args(args),
            _ => patch_options::parse_command_args(args, self.git_options()),
        }
    }

    /// The command's own color setting, and the arguments to load it with.
    /// Every command is listed, so that a new one has to choose.
    fn color_option(self, args: Vec<String>) -> Result<(print::ColorWhen, Vec<String>), String> {
        use Command::*;
        let unspecified = print::ColorWhen::Unspecified;
        match self {
            Stash if args.first().is_some_and(|arg| arg == "show") => Ok((unspecified, args)),
            // Git's output has to remain parseable.
            Branch | Reflog | Stash => print::color_option(self, &args, unspecified),
            Log | RangeDiff => {
                let (color, mut args) = print::color_option(self, &args, unspecified)?;
                if color != unspecified {
                    // Git would resolve automatic color for a pipe.
                    args.insert(0, color.view_arg().to_owned());
                }
                Ok((color, args))
            }
            Grep => Ok((grep::color_option(&args)?, args)),
            // These have no color option.
            Blame | Bisect | Show | Diff | LsFiles | OpenFile | GithubSearch | GithubReadFile
            | Status => Ok((unspecified, args)),
        }
    }

    /// The Git option grammar the command's arguments follow.
    fn git_options(self) -> log_format::GitOptions {
        use Command::*;
        match self {
            Log | Reflog | Stash | Show | Diff | RangeDiff => log_format::GitOptions::Log,
            Blame | Branch | Bisect | Status | OpenFile | Grep | LsFiles | GithubSearch
            | GithubReadFile => log_format::GitOptions::NonLog,
        }
    }

    /// Why the command has nothing to browse.
    fn empty_message(self, history: app::History) -> &'static str {
        use Command::*;
        match self {
            Diff | RangeDiff => "no changes",
            Reflog => "no reflog entries matched",
            Grep | GithubSearch => "no matches",
            LsFiles => "no tracked files matched",
            Blame | GithubReadFile | OpenFile => "the file is empty",
            Log | Show | Branch | Stash | Status if history == app::History::Blame => {
                "the file is empty"
            }
            Stash => "no stashes matched",
            Bisect => "no bisect session in progress",
            Log | Show | Branch | Status => "no commits matched",
        }
    }
}

/// Non-Log commands accept the session flag before their arguments, where
/// it cannot consume a pattern, path, or another option's value.
fn exit_on_esc_option(command: Command, args: &[String]) -> (bool, Vec<String>) {
    let mut args = args.to_vec();
    let index = exit_on_esc_index(command, &args);
    if let Some(index) = index {
        args.remove(index);
    }
    (index.is_some(), args)
}

/// Where the command's arguments give `--exit-on-esc`, if they do: first,
/// or after a stash or bisect subcommand. Log handles it as a log option.
fn exit_on_esc_index(command: Command, args: &[String]) -> Option<usize> {
    if command == Command::Log {
        return None;
    }
    let index = usize::from(matches!(
        (command, args.first().map(String::as_str)),
        (Command::Stash, Some("list" | "show")) | (Command::Bisect, Some("log"))
    ));
    (args.get(index).is_some_and(|arg| arg == "--exit-on-esc")).then_some(index)
}

/// The command arguments name, defaulting to Log as on the command line.
fn parse_command(args: &[String]) -> (Command, &[String]) {
    named_command(args).unwrap_or((Command::Log, args))
}

/// The command arguments begin by naming, if any.
fn named_command(args: &[String]) -> Option<(Command, &[String])> {
    if args
        .get(..3)
        .is_some_and(|prefix| prefix == ["gh", "search", "code"])
    {
        return Some((Command::GithubSearch, &args[3..]));
    }
    if args
        .get(..3)
        .is_some_and(|prefix| prefix == ["gh", "repo", "read-file"])
    {
        return Some((Command::GithubReadFile, &args[3..]));
    }
    let command = match args.first().map(String::as_str)? {
        "reflog" => Command::Reflog,
        "blame" => Command::Blame,
        "stash" => Command::Stash,
        "branch" => Command::Branch,
        "bisect" => Command::Bisect,
        "status" => Command::Status,
        "show" => Command::Show,
        "diff" => Command::Diff,
        "range-diff" => Command::RangeDiff,
        "grep" => Command::Grep,
        "ls-files" => Command::LsFiles,
        // Restart a file opened by name at the prompt.
        "--open-file" => Command::OpenFile,
        "log" => Command::Log,
        _ => return None,
    };
    Some((command, &args[1..]))
}

fn start_terminal() -> io::Result<Terminal<ratatui::backend::CrosstermBackend<io::Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    if let Err(error) = execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableFocusChange
    ) {
        let _ = disable_raw_mode();
        return Err(error);
    }
    let backend = ratatui::backend::CrosstermBackend::new(stdout);
    match Terminal::new(backend) {
        Ok(terminal) => Ok(terminal),
        Err(error) => {
            let _ = disable_raw_mode();
            let _ = execute!(
                io::stdout(),
                LeaveAlternateScreen,
                DisableMouseCapture,
                DisableFocusChange
            );
            Err(error)
        }
    }
}

/// Apply the Reflog's progress, whether it changed anything or, when a
/// standalone Reflog fails or finishes with nothing to show, how glog exits.
fn poll_reflog(app: &mut App) -> Result<bool, io::Result<Option<&'static str>>> {
    let standalone = app.opening_reflog() && app.views.saved.is_empty();
    match app.poll_reflog() {
        Ok(true) if standalone && app.commits.is_empty() && app.exit_when_empty && !app.watch => {
            Err(Ok(Some(Command::Reflog.empty_message(app.history))))
        }
        Ok(loaded) => Ok(loaded),
        Err(error) if standalone => Err(Err(io::Error::other(error))),
        Err(error) => {
            app.status = Some(error);
            Ok(true)
        }
    }
}

fn run<B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    title: &mut terminal_title::Title,
    installed: &mut restart::Installed,
) -> io::Result<Option<&'static str>> {
    let mut focused = app.focused;
    let mut watch_recheck = recheck::Recheck::new(Instant::now());
    let mut status_recheck = recheck::Recheck::new(Instant::now());
    let mut deferred = None;
    // App state changes only within this loop, so a frame is drawn only after
    // input, a completed background task, or a refresh.
    let mut changed = true;
    while !app.quit {
        if let Some(mut command) = app.pending_editor.take() {
            app.images.clear(&mut io::stdout())?;
            disable_raw_mode()?;
            execute!(
                io::stdout(),
                DisableMouseCapture,
                DisableFocusChange,
                LeaveAlternateScreen,
                crossterm::cursor::Show
            )?;
            title.restore()?;
            let result = command.status();
            // Restore the UI even when the editor is missing or exits with an error.
            enable_raw_mode()?;
            execute!(
                io::stdout(),
                EnterAlternateScreen,
                EnableMouseCapture,
                EnableFocusChange
            )?;
            terminal.hide_cursor()?;
            terminal.clear()?;
            match result {
                Ok(status) if status.success() => app.set_external_error(None),
                Ok(status) => app.set_external_error(Some(format!("Editor exited with {status}"))),
                Err(error) => {
                    app.set_external_error(Some(format!("Could not open editor: {error}")))
                }
            }
            if let Some(view) = &mut app.status_view {
                let _ = view.refresh();
            }
            changed = true;
        }
        if let Some(text) = app.pending_copy.take() {
            app.notice = Some(
                clipboard::copy(&text, &mut io::stdout())
                    .unwrap_or_else(|error| format!("Could not copy: {error}")),
            );
            changed = true;
        }
        changed |= app.poll_command();
        changed |= app.poll_prompt_candidates();
        if app.redraw {
            app.images.clear(&mut io::stdout())?;
            terminal.clear()?;
            app.redraw = false;
            changed = true;
        }
        changed |= app.images.poll();
        changed |= app.poll_github_file();
        changed |= app.poll_message_link();
        changed |= app.poll_show_link_menu();
        changed |= app.poll_hunk_search();
        changed |= app.poll_editor_diagnosis();
        if let Some(view) = &mut app.grep_view {
            match view.poll_search() {
                Ok(added) => changed |= added,
                Err(error) => {
                    app.status = Some(error);
                    changed = true;
                }
            }
            changed |= view.poll_highlighting();
        }
        changed |= app.poll_branch_diff();
        if app.history == app::History::Branches {
            changed |= app.branch_pull_requests.poll(&mut app.commits, app.watch);
            changed |= app.branch_similarity.poll(&mut app.commits);
        }
        changed |= app.poll_browser();
        match poll_reflog(app) {
            Ok(loaded) => changed |= loaded,
            Err(exit) => return exit,
        }
        changed |= app.poll_log();
        changed |= app.poll_code_counts();
        changed |= app.poll_pins();
        changed |= app.poll_keyboard_layout_hint(Instant::now());
        changed |= app.poll_activity(Instant::now());
        if changed {
            title.update(app)?;
            terminal.draw(|frame| ui::draw(frame, app))?;
            app.images.flush(&mut io::stdout())?;
            changed = false;
        }
        app.start_interchanges();
        let timeout = if app.searching_hunks() {
            Duration::ZERO
        } else if app.opening_reflog()
            || app.loading_command()
            || app.loading_prompt_candidates()
            || app.loading_message_link()
            || app.checking_show_link()
            || app.resolving_pins()
            || app.diagnosing_editor_path()
            || app.keyboard_layout_hint.is_some_and(|hint| hint.flashing)
        {
            Duration::from_millis(25)
        } else {
            Duration::from_millis(250)
        };
        let first = match deferred.take() {
            Some(click) => Some(click),
            None if event::poll(timeout)? => Some(event::read()?),
            None => None,
        };
        if let Some(first) = first {
            (changed, deferred) = handle_burst(app, first, || {
                event::poll(Duration::ZERO)?.then(event::read).transpose()
            })?;
        }
        if app.focused && !focused {
            installed.check();
        }
        if let Some(version) = installed.poll() {
            app.status = Some(format!(
                "glog {version} is installed; type :restart to switch to it"
            ));
            app.views.installed = Some(version);
            changed = true;
        }
        focused = app.focused;
        if app.mode == app::Mode::Status && status_recheck.due(app.focused, Instant::now()) {
            let refreshed = app.status_view.as_mut().map(|view| view.refresh());
            // The view records a failed refresh in its footer. Unfocused,
            // repeated failures back off like refreshes that find nothing new.
            changed |= refreshed.as_ref().is_some_and(|r| !matches!(r, Ok(false)));
            status_recheck.checked(matches!(refreshed, Some(Ok(true))), Instant::now());
        }
        if app.watch && watch_recheck.due(app.focused, Instant::now()) {
            let refreshed = app.poll_watch();
            changed |= refreshed;
            watch_recheck.checked(refreshed, Instant::now());
        }
    }
    Ok(None)
}

/// Terminals report a fast trackpad/wheel gesture as a burst of discrete
/// events. Apply `first` and the events queued behind it before drawing
/// another frame. A click ends the burst, since it targets the screen as last
/// drawn; it's returned to be handled once a frame shows the burst's effect.
/// A requested copy also ends it, so that a queued quit can't discard the copy.
/// Also returns whether the handled events may have changed what's drawn.
fn handle_burst(
    app: &mut App,
    first: event::Event,
    mut next: impl FnMut() -> io::Result<Option<event::Event>>,
) -> io::Result<(bool, Option<event::Event>)> {
    let mut changed = input::handle(first, app);
    for _ in 0..1024 {
        if app.quit || app.pending_copy.is_some() {
            break;
        }
        let Some(event) = next()? else {
            break;
        };
        if input::is_click(&event) {
            return Ok((changed, Some(event)));
        }
        changed |= input::handle(event, app);
    }
    Ok((changed, None))
}

struct TerminalGuard(bool);

impl TerminalGuard {
    fn restore(&mut self) -> io::Result<()> {
        if !self.0 {
            return Ok(());
        }
        self.0 = false;
        disable_raw_mode()?;
        execute!(
            io::stdout(),
            LeaveAlternateScreen,
            DisableMouseCapture,
            DisableFocusChange
        )
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use app::LogAction;

    #[test]
    fn a_copy_is_made_before_handling_a_queued_quit() {
        let key = |c| event::Event::Key(event::KeyCode::Char(c).into());
        let mut app = App::new(vec![git::working_tree_commit(&Default::default())]);
        app.commits[0].kind = git::CommitKind::Revision;
        app.commits[0].hash = "0123456789abcdef0123456789abcdef01234567".into();
        let mut queue = [key('q')].into_iter();
        handle_burst(&mut app, key('y'), || Ok(queue.next())).unwrap();
        assert!(app.pending_copy.is_some());
        assert!(!app.quit);
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn restart_reopens_status_or_log_whichever_shows() {
        let launch = |mode| {
            let mut app = App::new(Vec::new());
            app.views.activate(views::View::StatusLog);
            app.mode = mode;
            app
        };
        for (launched, args, other, expected) in [
            (app::Mode::Log, vec![], app::Mode::Status, vec!["status"]),
            (app::Mode::Status, vec!["status"], app::Mode::Log, vec![]),
        ] {
            let args: Vec<String> = args.into_iter().map(String::from).collect();
            let mut app = launch(launched);
            let target = restart_target(&app);
            assert_eq!(reopen_args(&app, target, &args, &[]), args);
            app.mode = other;
            assert_eq!(reopen_args(&app, target, &args, &[]), expected);
        }
    }

    #[test]
    fn lists_that_print_take_color_options_when_opened() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file.txt", "first\n").unwrap();
        git(&["add", "file.txt"]);
        git(&["commit", "-qm", "first"]);
        std::fs::write("file.txt", "second\n").unwrap();
        git(&["stash", "-q"]);
        let open = |command: &[&str], option: &str| {
            let args: Vec<_> = (command.iter().copied().chain([option]))
                .map(str::to_owned)
                .collect();
            match launch(&args, false, None, &git::Cancel::default())? {
                Launch::Interactive(mut app) => app.settle(),
                _ => Ok(()),
            }
        };
        for command in [&["log"][..], &["branch"], &["reflog"], &["stash", "list"]] {
            assert_eq!(open(command, "--color=never"), Ok(()), "{command:?}");
        }
        for command in ["branch", "reflog", "stash"] {
            let error = open(&[command], "--color=sometimes").unwrap_err();
            assert!(error.contains("invalid --color value"), "{error}");
        }
    }

    #[test]
    fn restart_round_trips_log_and_show_modes() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        for content in ["first", "second", "third"] {
            std::fs::write("file.txt", format!("{content}\n")).unwrap();
            git(&["add", "file.txt"]);
            git(&["commit", "-qm", content]);
        }

        let open = |args: &[String]| {
            let Ok(Launch::Interactive(app)) = launch(args, false, None, &git::Cancel::default())
            else {
                panic!("{args:?} did not open");
            };
            app
        };
        for args in [
            &["log"][..],
            &["log", "-2", "--", "file.txt"],
            &["show", "HEAD~1"],
            &["show", "HEAD~1", "--", "file.txt"],
        ] {
            let args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
            let mut app = open(&args);
            let launched = restart_target(&app);
            if app.mode == app::Mode::Log {
                app.move_selection(1);
            }
            let mut log = open(&args);
            if log.mode == app::Mode::Show {
                log.switch_mode();
            }
            let history: Vec<_> = log.commits.iter().map(|commit| &commit.hash).collect();
            for _ in 0..3 {
                let restart = restart_args(&app, launched, &args, &[]);
                let mut reopened = open(&restart);
                assert_eq!(reopened.mode, app.mode, "{args:?} via {restart:?}");
                assert_eq!(reopened.history, app.history, "{args:?}");
                if app.mode == app::Mode::Show {
                    assert_eq!(
                        reopened.commits[reopened.selected].hash, app.commits[app.selected].hash,
                        "{args:?}"
                    );
                    reopened.switch_mode();
                }
                let reopened_history: Vec<_> =
                    reopened.commits.iter().map(|commit| &commit.hash).collect();
                assert_eq!(reopened_history, history, "{args:?}");
                app.switch_mode();
                if app.mode == app::Mode::Log {
                    app.move_selection(1);
                }
            }
        }
    }

    #[test]
    fn restart_reopens_a_file_followed_from_show() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("source file.txt", "one\ntwo\n").unwrap();
        git(&["add", "source file.txt"]);
        git(&["commit", "-qm", "initial"]);

        let open = |args: &[String]| {
            let Ok(Launch::Interactive(app)) = launch(args, false, None, &git::Cancel::default())
            else {
                panic!("{args:?} did not open");
            };
            app
        };
        let args = ["show", "--exit-on-esc", "HEAD"].map(str::to_owned);
        let mut app = open(&args);
        let launched = restart_target(&app);
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.file.is_some())
            .unwrap();
        app.open_show_file();
        assert!(app.file_view());
        app.selected = 1;
        let line = app.commits[app.selected].blame().unwrap();
        assert_eq!(line.number, 2);

        let reopened = open(&restart_args(&app, launched, &args, &[]));
        assert_eq!(reopened.history, app.history);
        assert!(reopened.exit_on_esc);
        assert_eq!(reopened.commits[reopened.selected].blame(), Some(line));
    }

    #[test]
    fn restart_reopens_a_followed_log() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q", "-b", "main"]);
        let commit = |subject: &str| {
            std::fs::write("file.txt", format!("{subject}\n")).unwrap();
            git(&["add", "file.txt"]);
            git(&["commit", "-qm", subject]);
        };
        commit("base");
        let anchor = git(&["rev-parse", "HEAD"]);
        git(&["switch", "-qc", "feat-x"]);
        commit("feat one");
        commit("feat two");
        git(&["switch", "-q", "main"]);
        commit("main work");

        let open = |args: &[String]| {
            let Ok(Launch::Interactive(app)) = launch(args, false, None, &git::Cancel::default())
            else {
                panic!("{args:?} did not open");
            };
            app
        };
        let args = vec!["log".to_owned()];
        let mut app = open(&args);
        let launched = restart_target(&app);
        app.open_fork(&git::Fork {
            name: "feat-x".into(),
            refname: "refs/heads/feat-x".into(),
            anchor: anchor.trim().to_owned(),
        });
        let subjects = |app: &App| -> Vec<String> {
            app.commits
                .iter()
                .map(|commit| commit.subject.clone())
                .collect()
        };
        assert_eq!(subjects(&app), ["feat two", "feat one"]);
        app.move_selection(1);
        for mode in [app::Mode::Log, app::Mode::Show] {
            if app.mode != mode {
                app.switch_mode();
            }
            let restart = restart_args(&app, launched, &args, &[]);
            let reopened = open(&restart);
            assert_eq!(reopened.mode, app.mode, "{restart:?}");
            assert_eq!(subjects(&reopened), subjects(&app), "{restart:?}");
            if mode == app::Mode::Show {
                assert_eq!(reopened.commits[reopened.selected].subject, "feat one");
            }
        }
    }

    #[test]
    fn restart_keeps_watching_a_branch_log_from_a_watched_picker() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q", "-b", "main"]);
        let commit = |subject: &str| {
            std::fs::write("file.txt", format!("{subject}\n")).unwrap();
            git(&["add", "file.txt"]);
            git(&["commit", "-qm", subject]);
        };
        commit("base");
        git(&["switch", "-qc", "feat-x"]);
        commit("feat one");
        git(&["switch", "-q", "main"]);
        commit("main work");

        let open = |args: &[String]| {
            let Ok(Launch::Interactive(app)) = launch(args, false, None, &git::Cancel::default())
            else {
                panic!("{args:?} did not open");
            };
            app
        };
        let args = ["branch", "--watch"].map(str::to_owned);
        let mut app = open(&args);
        let launched = restart_target(&app);
        app.selected = app
            .commits
            .iter()
            .position(|row| {
                row.branch()
                    .is_some_and(|node| node.branches.iter().any(|b| b.name == "feat-x"))
            })
            .unwrap();
        app.open_branch();
        let restart = restart_args(&app, launched, &args, &[]);
        let reopened = open(&restart);

        git(&["switch", "-q", "feat-x"]);
        commit("feat two");
        assert!(reopened.watch, "{restart:?} does not watch");
        let source = reopened.watch_source.as_ref().unwrap();
        let subjects: Vec<_> = source
            .load(None)
            .unwrap()
            .commits
            .into_iter()
            .map(|commit| commit.subject)
            .collect();
        assert_eq!(subjects, ["feat two", "feat one"], "{restart:?}");
    }

    #[test]
    fn restart_reopens_views_left_with_nothing_to_show() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q", "-b", "main"]);
        std::fs::write("file.txt", "one\n").unwrap();
        git(&["add", "file.txt"]);
        git(&["commit", "-qm", "initial"]);
        git(&["branch", "other"]);

        let args = |args: &[&str]| args.iter().map(|&arg| arg.to_owned()).collect::<Vec<_>>();
        let changes: [(Vec<String>, fn()); 3] = [
            (args(&["stash"]), || {
                git(&["stash", "pop", "-q"]);
            }),
            (args(&["diff"]), || {
                git(&["commit", "-qam", "change"]);
            }),
            (args(&["branch"]), || {
                git(&["branch", "-qD", "other"]);
            }),
        ];
        for (launch_args, empty) in changes {
            std::fs::write("file.txt", "two\n").unwrap();
            if launch_args == ["stash"] {
                git(&["stash", "-q"]);
            }
            let Ok(Launch::Interactive(app)) =
                launch(&launch_args, false, None, &git::Cancel::default())
            else {
                panic!("{launch_args:?} did not open");
            };
            let launched = restart_target(&app);
            empty();
            let restart = restart_args(&app, launched, &launch_args, &[]);
            let reopened = launch(&restart, false, None, &git::Cancel::default());
            assert!(
                matches!(reopened, Ok(Launch::Interactive(_))),
                "{restart:?} did not reopen"
            );
        }
    }

    #[test]
    fn a_color_option_holds_for_the_session_wherever_it_is_given() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        // A process has one session, so each start runs this test in a child.
        const CHILD: &str = "GLOG_TEST_SESSION_COLOR_CHILD";
        const STARTS: &[&[&str]] = &[
            &["--color=never"],
            &["--no-color", "log"],
            &["log", "--color=never"],
            &["--color=always", "log", "--color=never"],
            &["--color=never", "show"],
            &["--color=never", "range-diff", "main...side"],
            &["range-diff", "--color=never", "main...side"],
            &["--color=never", "grep", "file"],
            &["grep", "--color=never", "file"],
            &["--color=NEVER", "branch"],
            &["branch", "--no-color"],
            &["reflog", "--color=never"],
            &["--color=never", "--open-when-empty", "status"],
        ];
        if let Some(start) = env::var_os(CHILD) {
            let start: usize = start.to_str().unwrap().parse().unwrap();
            let open = |args: &[&str], startup| {
                let args: Vec<_> = args.iter().map(|&arg| arg.to_owned()).collect();
                let leading = print::leading_options(&args).unwrap();
                let launched = launch_in(
                    leading.args,
                    leading.color,
                    startup,
                    LaunchOutput::Interactive,
                    None,
                    &git::Cancel::default(),
                );
                match launched {
                    Ok(Launch::Interactive(app)) => app,
                    Ok(_) => panic!("{args:?} did not open"),
                    Err(error) => panic!("{args:?}: {error}"),
                }
            };
            let colored = |app: &App| {
                if let Some(view) = &app.grep_view {
                    return view.color;
                }
                match &app.range_diff_view {
                    Some(view) => view.lines.concat().contains('\x1b'),
                    None => app
                        .commits
                        .iter()
                        .any(|c| c.graph.concat().contains('\x1b')),
                }
            };
            let first = open(STARTS[start], true);
            assert_eq!(print::session_color(), print::ColorWhen::Never);
            let restart = restart_args(&first, restart_target(&first), &["log".into()], &[]);
            let restart = print::leading_options(&restart).unwrap();
            assert_eq!(restart.color, print::ColorWhen::Never);
            assert_eq!(restart.args[0], OPEN_WHEN_EMPTY);
            for (command, rest) in [
                ("log", &["--all"][..]),
                ("range-diff", &["main...side"]),
                ("grep", &["file"]),
            ] {
                let plain = open(&[&[command], rest].concat(), false);
                assert!(!colored(&plain), "{command}");
                for own in ["--color=always", "--color=auto"] {
                    let own = open(&[&[command, own], rest].concat(), false);
                    assert!(colored(&own), "{command}");
                }
            }
            return;
        }
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "base"]);
        git(&["checkout", "-qb", "side"]);
        std::fs::write("side.txt", "file\n").unwrap();
        git(&["add", "side.txt"]);
        git(&["commit", "-qm", "side"]);
        git(&["checkout", "-q", "main"]);
        std::fs::write("main.txt", "file\n").unwrap();
        git(&["add", "main.txt"]);
        git(&["commit", "-qm", "main"]);
        for (index, start) in STARTS.iter().enumerate() {
            let output = std::process::Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::a_color_option_holds_for_the_session_wherever_it_is_given",
                ])
                .current_dir(directory.path())
                .env(CHILD, index.to_string())
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{start:?}: {stdout}");
            assert!(stdout.contains("1 passed"), "{start:?}: {stdout}");
        }
    }

    #[test]
    fn terminal_branch_fallback_honors_explicit_color() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "first"]);
        git(&["config", "color.ui", "always"]);
        git(&["config", "color.branch.current", "green"]);

        for args in [
            &["--color=never", "branch"][..],
            &["branch", "--color=never"],
            &["--color=always", "branch", "--color=never"],
        ] {
            let args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
            let leading = print::leading_options(&args).unwrap();
            let Launch::Print(text) =
                launch_or_fall_back(leading.args, leading.color, false, &git::Cancel::default())
                    .unwrap()
            else {
                panic!("expected the branch list for {args:?}");
            };
            assert_eq!(text, "* main\n", "{args:?}");
        }
    }

    #[test]
    fn opened_branches_keep_their_color_option() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "first"]);
        git(&["branch", "other"]);

        let args = ["branch", "--color=never"].map(str::to_owned);
        let Ok(Launch::Interactive(app)) = launch(&args, false, None, &git::Cancel::default())
        else {
            panic!("{args:?} did not open");
        };
        let picker = app.branch_picker().unwrap();
        assert_eq!(picker.branch_color, print::ColorWhen::Never);
    }

    #[test]
    fn terminal_branch_fallback_resolves_explicit_auto() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "first"]);
        git(&["config", "color.branch", "never"]);
        git(&["config", "color.branch.current", "green"]);

        let branch_text = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
            let leading = print::leading_options(&args).unwrap();
            let Launch::Print(text) =
                launch_or_fall_back(leading.args, leading.color, false, &git::Cancel::default())
                    .unwrap()
            else {
                panic!("expected the branch list for {args:?}");
            };
            text
        };
        assert_eq!(branch_text(&["branch"]), "* main\n");
        let text = branch_text(&["--color=never", "branch", "--color=auto"]);
        assert_eq!(ansi::plain(&text), "* main\n");
        let colored = print::ColorWhen::Auto.colors_terminal(Command::Branch);
        assert_eq!(text.contains("\x1b[32m"), colored, "{text:?}");
    }

    #[test]
    fn restart_opens_the_default_view_when_its_branch_is_gone() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q", "-b", "main"]);
        std::fs::write("file.txt", "one\n").unwrap();
        git(&["add", "file.txt"]);
        git(&["commit", "-qm", "initial"]);

        let args = ["--open-when-empty", "log", "refs/heads/deleted", "--"].map(str::to_owned);
        let Ok(Launch::Interactive(app)) = launch_or_fall_back(
            &args,
            print::ColorWhen::Unspecified,
            false,
            &git::Cancel::default(),
        ) else {
            panic!("{args:?} did not open");
        };
        assert!(app.status.is_some(), "{args:?} did not report its error");
    }

    #[test]
    fn restart_reopens_a_reflog_loading_with_nothing_to_show() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q", "-b", "main"]);
        std::fs::write("file.txt", "one\n").unwrap();
        git(&["add", "file.txt"]);
        git(&["commit", "-qm", "initial"]);
        git(&["tag", "unlogged"]);

        let args = ["--open-when-empty", "reflog", "unlogged"].map(str::to_owned);
        let Ok(Launch::Interactive(mut app)) = launch_in(
            &args,
            print::ColorWhen::Unspecified,
            false,
            LaunchOutput::InteractiveWithBackgroundReflog,
            None,
            &git::Cancel::default(),
        ) else {
            panic!("{args:?} did not open");
        };
        while app.pending_reflog.is_some() {
            if let Err(exit) = poll_reflog(&mut app) {
                panic!("{args:?} exited: {exit:?}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn restart_reopens_a_command_from_the_prompt() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("two words.txt", "content\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);

        let mut app = App::new(Vec::new());
        let launched = restart_target(&app);
        let press = |app: &mut App, key| {
            input::handle(Event::Key(KeyEvent::new(key, KeyModifiers::NONE)), app);
        };
        for (typed, expected) in [
            (
                ":show HEAD -- 'two words.txt'",
                ["show", "--context=4", "HEAD", "--", "two words.txt"].as_slice(),
            ),
            (
                ":'two words.txt'",
                ["--open-file", "--context=4", "--", "two words.txt"].as_slice(),
            ),
        ] {
            for c in typed.chars() {
                press(&mut app, KeyCode::Char(c));
            }
            press(&mut app, KeyCode::Enter);
            while app.loading_command() {
                app.poll_command();
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(app.views.in_command());
            let restart = restart_args(&app, launched, &[], &["--context=4".into()]);
            assert_eq!(split_restart_args(&restart).0, expected);
            let args = restart_args(&app, launched, &[], &[]);
            let Ok(Launch::Interactive(reopened)) =
                launch(&args, false, None, &git::Cancel::default())
            else {
                panic!("{args:?} did not reopen");
            };
            assert_eq!(reopened.mode, app.mode);
            assert_eq!(reopened.history, app.history);
        }
    }

    #[test]
    fn restart_keeps_session_options_in_any_view() {
        let args = |args: &[&str]| args.iter().map(|&arg| arg.to_owned()).collect::<Vec<_>>();
        let mut app = App::new(Vec::new());
        app.views.activate(views::View::StatusLog);
        app.mode = app::Mode::Status;
        let launched = restart_target(&app);
        let launch = args(&["status", "--color-moved=plain", "--context=1", "--", "-U2"]);
        let session = args(&["--color-moved=plain", "--context=5"]);
        let restart = |app: &App| reopen_args(app, launched, &launch, &session);
        let status = args(&["status", "--color-moved=plain", "--context=5", "--", "-U2"]);
        assert_eq!(restart(&app), status);
        app.mode = app::Mode::Log;
        assert_eq!(restart(&app), session);
        app.views.activate(views::View::Branches);
        assert_eq!(
            restart(&app),
            args(&["branch", "--color-moved=plain", "--context=5", "--watch"])
        );
        // Typed commands keep their own arguments, such as grep's --context.
        let grep = args(&["grep", "--context=1", "x"]);
        assert_eq!(with_session_args(&grep, &session), grep);
    }

    #[test]
    fn restart_keeps_context_adjusted_from_an_explicit_unified() {
        let args = |args: &[&str]| args.iter().map(|&arg| arg.to_owned()).collect::<Vec<_>>();
        let mut commit = log_format::tests::commit();
        commit.diff_args = args(&["--unified=7"]);
        let mut app = App::new(vec![commit]);
        app.mode = app::Mode::Show;
        let launched = restart_target(&app);
        let launch = args(&["diff", "-U5", "HEAD"]);
        assert_eq!(
            reopen_args(&app, launched, &launch, &args(&["--context=7"])),
            args(&["diff", "--context=7", "--unified=7", "HEAD"])
        );
    }

    #[test]
    fn restart_replaces_unified_context_adjusted_in_commit_patches() {
        let args = |args: &[&str]| args.iter().map(|&arg| arg.to_owned()).collect::<Vec<_>>();
        let session = args(&["--context=7"]);
        assert_eq!(
            with_session_args(&args(&["-U5", "main"]), &session),
            args(&["--context=7", "main"])
        );
        assert_eq!(
            with_session_args(&args(&["show", "--unified=5", "main"]), &session),
            args(&["show", "--context=7", "main"])
        );
    }

    #[test]
    fn restart_reopens_github_links() {
        let link = vec!["https://github.com/o/r/pulls".to_owned()];
        let restarted = with_session_args(&link, &["--context=4".to_owned()]);
        let Err(error) = launch(&restarted, false, None, &git::Cancel::default()) else {
            panic!("{restarted:?} launched");
        };
        assert_eq!(error, "Only GitHub blame, file, and commit links open here");
    }

    #[test]
    fn restart_keeps_exit_on_esc() {
        let args = |args: &[&str]| args.iter().map(|&arg| arg.to_owned()).collect::<Vec<_>>();
        let session = args(&["--context=4"]);
        for (launch, forwarded) in [
            (args(&["show", "--exit-on-esc", "HEAD"]), args(&["HEAD"])),
            (
                args(&["stash", "show", "--exit-on-esc", "stash@{1}"]),
                args(&["show", "stash@{1}"]),
            ),
        ] {
            let restarted = with_session_args(&launch, &session);
            let (command, command_args) = parse_command(&restarted);
            let (enabled, rest) = exit_on_esc_option(command, command_args);
            assert!(enabled, "{restarted:?}");
            assert_eq!(patch_options::parse_args(&rest).unwrap().1, forwarded);
        }
    }

    #[test]
    fn prompt_help_names_commands_without_running_them() {
        let help = |value| prompt_help(value).map(|result| result.map(|text| text.len()));
        let overview = help::information(&["--help".into()]).unwrap().len();
        let grep = help::information(&["grep".into(), "--help".into()])
            .unwrap()
            .len();
        assert_eq!(help("help"), Some(Ok(overview)));
        assert_eq!(help("--help"), Some(Ok(overview)));
        assert_eq!(help("help grep"), Some(Ok(grep)));
        assert_eq!(help("grep --help"), Some(Ok(grep)));
        assert!(matches!(help("help nonsense"), Some(Err(_))));
        // Other prompts, including log arguments that mention help, run.
        assert_eq!(help("log help"), None);
        assert_eq!(help("grep help"), None);
    }

    #[test]
    fn log_pickaxe_repeats_an_anchored_pattern_in_show() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file.txt", "needle42\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);
        let cancel = git::Cancel::default();
        let mut app = prompt_command("log -G '^needle[0-9]+$'", None, &cancel).unwrap();
        app.mode = app::Mode::Show;
        app.load_show();
        app.repeat_search(false);
        assert_eq!(app.search_match, Some((app::Mode::Show, app.show_cursor)));
        assert_eq!(
            ansi::plain(&app.show_rows[app.show_cursor].text),
            "+needle42"
        );

        use ratatui::{backend::TestBackend, style::Color, Terminal};
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        let highlighted: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .filter(|cell| cell.bg == Color::Yellow)
            .map(|cell| cell.symbol())
            .collect();
        assert_eq!(highlighted, "needle42");
    }

    #[test]
    fn log_skips_seeding_dot_matches_on_undecodable_patch_lines() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file.txt", b"\xff\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);

        let cancel = git::Cancel::default();
        let app = prompt_command("log -G '^.$'", None, &cancel).unwrap();
        assert_eq!(app.commits.len(), 1);
        assert!(app.search.is_none());
    }

    #[test]
    fn log_skips_seeding_multiline_pickaxe_matches() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file.txt", "foo\nbar\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);

        let cancel = git::Cancel::default();
        let app =
            prompt_command("log --pickaxe-regex -S 'foo[[:space:]]+bar'", None, &cancel).unwrap();
        assert_eq!(app.commits.len(), 1);
        assert!(app.search.is_none());
    }

    #[test]
    fn log_leaves_pickaxe_matches_with_different_pager_semantics_to_git() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file.txt", "needle\nabc\nÄ\nä\né\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);

        let cancel = git::Cancel::default();
        for command in [
            "log -G 'n|needle'",
            "log -G '(ab)?(abc)?'",
            "log -G 'é+'",
            "log -i -S Ä",
        ] {
            let app = prompt_command(command, None, &cancel).unwrap();
            assert_eq!(app.commits.len(), 1, "{command}");
            assert!(app.search.is_none(), "{command}");
        }

        let app = prompt_command("log -i -G '^NEEDLE$'", None, &cancel).unwrap();
        assert_eq!(app.commits.len(), 1);
        assert!(app.search.unwrap().matches("needle"));
    }

    #[test]
    fn log_pickaxe_seeds_the_search() {
        use git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file.txt", "needle42\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);
        let cancel = git::Cancel::default();
        let app = prompt_command("log -G 'needle[0-9]+'", None, &cancel).unwrap();
        let search = app.search.as_ref().unwrap();
        assert!(search.saved().regex);
        assert!(search.matches("+needle42"));
    }

    #[test]
    fn prompt_commands_are_named_explicitly() {
        let cancel = git::Cancel::default();
        let error = prompt_command("HEAD~3", None, &cancel).err().unwrap();
        assert!(error.contains("HEAD~3"), "{error}");
        let error = prompt_command("--author=Alex", None, &cancel)
            .err()
            .unwrap();
        assert!(error.contains("--author=Alex"), "{error}");
    }

    #[test]
    fn clicks_after_a_wheel_burst_wait_for_the_scrolled_frame() {
        use event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let mut app = App::new(Vec::new());
        app.mode = app::Mode::Show;
        app.show_rows = (0..30)
            .map(|source| app::ShowRow {
                preview: None,
                path: None,
                text: String::new(),
                source,
                file: None,
                folded: false,
                summary: false,
            })
            .collect();
        app.visible_show_rows = 5;
        let mouse = |kind| {
            Event::Mouse(MouseEvent {
                kind,
                column: 0,
                row: 2,
                modifiers: KeyModifiers::NONE,
            })
        };
        let wheel = mouse(MouseEventKind::ScrollDown);
        let click = mouse(MouseEventKind::Down(MouseButton::Left));
        let mut queue = vec![wheel.clone(), click.clone(), wheel.clone()].into_iter();

        let (_, deferred) = handle_burst(&mut app, wheel.clone(), || Ok(queue.next())).unwrap();
        assert_eq!(deferred, Some(click.clone()));
        assert_eq!(
            app.show_offset, 6,
            "the wheel events before the click apply"
        );
        assert_eq!(
            queue.next(),
            Some(wheel),
            "events after the click stay queued"
        );

        // After the frame is drawn, the deferred click is handled first.
        let mut queue = std::iter::empty();
        assert_eq!(
            handle_burst(&mut app, click, || Ok(queue.next())).unwrap(),
            (true, None)
        );
    }

    #[test]
    fn exit_on_esc_leaves_subcommand_patterns_paths_and_values_intact() {
        for (args, enabled, forwarded) in [
            (
                vec!["grep", "--exit-on-esc", "-e", "--exit-on-esc"],
                true,
                vec!["-e", "--exit-on-esc"],
            ),
            (
                vec!["diff", "--", "--exit-on-esc"],
                false,
                vec!["--", "--exit-on-esc"],
            ),
            (vec!["stash", "show", "--exit-on-esc"], true, vec!["show"]),
            (vec!["bisect", "log", "--exit-on-esc"], true, vec!["log"]),
            (
                vec!["gh", "repo", "read-file", "--exit-on-esc", "README.md"],
                true,
                vec!["README.md"],
            ),
        ] {
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            let (command, args) = parse_command(&args);
            assert_eq!(
                exit_on_esc_option(command, args),
                (enabled, forwarded.into_iter().map(str::to_owned).collect())
            );
        }
    }

    #[test]
    fn value_free_flags_leave_the_next_argument_to_glog() {
        let args = |args: &[&str]| args.iter().map(|&arg| arg.to_owned()).collect::<Vec<_>>();
        for (command, given, forwarded) in [
            (
                Command::Blame,
                &["-n", "--context=5", "f"][..],
                &["-n", "f"][..],
            ),
            (Command::Blame, &["-wl", "--context=5", "f"], &["-wl", "f"]),
            (Command::Branch, &["-l", "--context=5"], &["-l"]),
        ] {
            let (_, rest) = command.parse_patch_options(&args(given)).unwrap();
            assert_eq!(rest, args(forwarded), "{command:?} {given:?}");
        }
        assert_eq!(
            blame::date_style(
                &args(&["-n", "--date=short", "f"]),
                Command::Blame.git_options()
            ),
            Some("short".to_owned())
        );
    }

    #[test]
    fn commands_preserve_log_shorthand_and_escape_reserved_names() {
        for (args, show, remaining) in [
            (vec!["reflog", "main"], Command::Reflog, vec!["main"]),
            (
                vec!["blame", "src/main.rs"],
                Command::Blame,
                vec!["src/main.rs"],
            ),
            (vec!["log", "blame"], Command::Log, vec!["blame"]),
            (vec!["log", "reflog"], Command::Log, vec!["reflog"]),
            (vec!["branch"], Command::Branch, vec![]),
            (vec!["bisect", "log"], Command::Bisect, vec!["log"]),
            (vec!["log", "branch"], Command::Log, vec!["branch"]),
            (vec!["stash"], Command::Stash, vec![]),
            (
                vec!["stash", "show", "1"],
                Command::Stash,
                vec!["show", "1"],
            ),
            (vec!["log", "stash"], Command::Log, vec!["stash"]),
            (vec!["status"], Command::Status, vec![]),
            (vec!["log", "status"], Command::Log, vec!["status"]),
            (vec!["show", "HEAD~2"], Command::Show, vec!["HEAD~2"]),
            (vec!["log", "show"], Command::Log, vec!["show"]),
            (vec!["log", "log"], Command::Log, vec!["log"]),
            (
                vec!["main", "--", "show"],
                Command::Log,
                vec!["main", "--", "show"],
            ),
            (vec![], Command::Log, vec![]),
            (vec!["diff"], Command::Diff, vec![]),
            (vec!["diff", "--cached"], Command::Diff, vec!["--cached"]),
            (vec!["log", "diff"], Command::Log, vec!["diff"]),
            (
                vec!["range-diff", "old...new"],
                Command::RangeDiff,
                vec!["old...new"],
            ),
            (vec!["log", "range-diff"], Command::Log, vec!["range-diff"]),
            (
                vec!["grep", "-i", "needle"],
                Command::Grep,
                vec!["-i", "needle"],
            ),
            (vec!["log", "grep"], Command::Log, vec!["grep"]),
            (
                vec!["gh", "search", "code", "--repo", "owner/repo", "needle"],
                Command::GithubSearch,
                vec!["--repo", "owner/repo", "needle"],
            ),
            (
                vec!["gh", "repo", "read-file", "src/lib.rs"],
                Command::GithubReadFile,
                vec!["src/lib.rs"],
            ),
            (vec!["log", "gh"], Command::Log, vec!["gh"]),
        ] {
            let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
            let (actual, rest) = parse_command(&args);
            assert_eq!(actual, show);
            assert_eq!(rest, remaining);
        }
    }

    #[test]
    fn watch_preserves_traversal_arguments_and_pathspecs() {
        let check = |args: &[&str]| {
            let args = args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
            let (_, options, git) = log_format::parse_args(&args)?;
            Ok::<_, String>((options.watch, git))
        };
        assert!(!check(&[]).unwrap().0);
        assert!(!check(&["--hide-types=test", "--hide-merges"]).unwrap().0);
        assert!(
            check(&[
                "--watch",
                "--fold-merges",
                "--hide-types=tests,doc",
                "--hide-merges"
            ])
            .unwrap()
            .0
        );
        assert!(
            check(&["--watch", "--hide-types", "test", "--oneline"])
                .unwrap()
                .0
        );
        assert_eq!(
            check(&["--watch", "--hide-merges", "--all"]).unwrap(),
            (true, vec!["--all".into()])
        );
        assert_eq!(
            check(&["main", "--watch"]).unwrap(),
            (true, vec!["main".into()])
        );
        assert_eq!(
            check(&["--watch", "main", "--", "src"]).unwrap(),
            (true, vec!["main".into(), "--".into(), "src".into()])
        );
        assert_eq!(
            check(&["--", "--watch"]).unwrap(),
            (false, vec!["--".into(), "--watch".into()])
        );
    }

    #[test]
    fn watch_preserves_git_search_pattern_operands() {
        for option in [
            "--grep",
            "--grep-reflog",
            "--author",
            "--committer",
            "-G",
            "-S",
        ] {
            for pattern in ["--watch", "--"] {
                for watch in [false, true] {
                    let mut args = vec![option.to_owned(), pattern.to_owned()];
                    let expected = args.clone();
                    if watch {
                        args.push("--watch".into());
                    }
                    let (_, options, git_args) = log_format::parse_args(&args).unwrap();
                    assert_eq!((options.watch, git_args), (watch, expected), "{args:?}");
                }
            }
        }
    }

    #[test]
    fn startup_filters_select_visible_history_and_can_be_cleared() {
        let mut commits = Vec::new();
        for (i, subject) in ["Merge topic", "tests: coverage", "feat: feature"]
            .iter()
            .enumerate()
        {
            let mut c = log_format::tests::commit();
            c.hash = i.to_string();
            c.subject = (*subject).into();
            c.decorations.clear();
            c.parents = if i == 0 {
                vec!["1".into(), "2".into()]
            } else {
                Vec::new()
            };
            commits.push(c);
        }
        let (_, options, _) =
            log_format::parse_args(&["--hide-merges".into(), "--hide-types=tests".into()]).unwrap();
        let mut app = App::new(commits);
        initialize_log_filters(&mut app, options);
        assert_eq!(app.selected, 2);
        assert_eq!(app.log_folds.hidden_count(), 2);
        assert!(app.status.is_none());
        app.replace_commits(app.commits.clone());
        assert_eq!(app.selected, 2);
        assert_eq!(app.log_folds.hidden_count(), 2);
        app.apply_log_action(LogAction::Reset);
        assert!((0..3).all(|i| app.log_folds.visible(i)));
        let (_, options, _) =
            log_format::parse_args(&["--hide-merges".into(), "--hide-types=test,feature".into()])
                .unwrap();
        initialize_log_filters(&mut app, options);
        // The newest commit stays when the filters match them all.
        assert_eq!(app.log_folds.hidden_count(), 2);
        assert_eq!(app.selected, 0);
        assert!(app.log_folds.visible(0));
        app.apply_log_action(LogAction::Reset);
        assert_eq!(app.log_folds.hidden_count(), 0);
    }
}
