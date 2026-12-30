use std::{
    collections::{hash_map::DefaultHasher, HashMap, HashSet},
    env, fs,
    hash::Hasher,
    io::{Read, Write},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
};

const RECORD: char = '\x1e';
const FIELD: char = '\x1f';
const COAUTHOR: char = '\x1d';

mod ancestry;
pub(crate) use ancestry::ancestor_pairs;
mod empty_commits;
pub(crate) mod interchanges;
mod reflog;
mod repository;
#[cfg(windows)]
mod windows_job;

pub(crate) use reflog::{load_reflog_app, start_reflog_app, PendingReflog, Update as ReflogUpdate};

pub(crate) use interchanges::Fork;
pub(crate) use repository::Repository;

// Patch paths are parsed relative to the repository, independent of user
// preferences such as diff.relative, diff.noprefix and diff.mnemonicPrefix.
// Git 2.55 stash frees parsed string arguments before rendering its patch,
// so use the default-prefix flag instead of borrowed src/dst-prefix values.
pub(crate) const DIFF_PREFIX_ARGS: [&str; 2] = ["--no-relative", "--default-prefix"];

/// Background readers must not lock or rewrite the index's stat cache.
pub(crate) fn read_command() -> Command {
    let mut command = Command::new("git");
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        // Some Git versions refresh the index from `diff` even when
        // optional locking is disabled.
        .args(["-c", "diff.autoRefreshIndex=false"]);
    command
}

/// `read` applied to each item, spread over the available cores.
pub(crate) fn read_concurrently<T: Sync, R: Send>(
    items: &[T],
    read: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let workers = std::thread::available_parallelism().map_or(1, usize::from);
    let chunk = items.len().div_ceil(workers).max(1);
    let read = &read;
    std::thread::scope(|scope| {
        let readers: Vec<_> = items
            .chunks(chunk)
            .map(|chunk| scope.spawn(move || chunk.iter().map(read).collect::<Vec<_>>()))
            .collect();
        readers
            .into_iter()
            .flat_map(|reader| reader.join().expect("reader panicked"))
            .collect()
    })
}

/// Detach a network command from the terminal, so prompts from ssh or
/// credential helpers fail instead of drawing over the TUI and reading keys.
fn without_terminal(command: &mut Command) -> &mut Command {
    command.env("GIT_TERMINAL_PROMPT", "0");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and touches no parent state.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    command
}

/// Build a reader for an explicitly selected repository without changing process state.
pub(crate) fn read_command_at(repository: Option<&Repository>) -> Command {
    match repository {
        Some(repository) => read_command_in(repository.directory()),
        None => read_command(),
    }
}

/// Build a reader running in `directory`, a working tree or Git directory.
pub(crate) fn read_command_in(directory: &std::path::Path) -> Command {
    let mut command = read_command();
    repository_env(&mut command, directory).current_dir(directory);
    command
}

pub(crate) fn patch_command() -> Command {
    patch_command_at(None)
}

/// Apply preferences in the repository being queried, including submodules.
pub(crate) fn patch_command_at(repository: Option<&Repository>) -> Command {
    match repository {
        Some(repository) => patch_command_in(repository.directory()),
        None => patch_options(read_command(), None),
    }
}

/// [`patch_command_at`] for a repository running in `directory`.
pub(crate) fn patch_command_in(directory: &std::path::Path) -> Command {
    patch_options(read_command_in(directory), Some(directory))
}

fn patch_options(mut command: Command, directory: Option<&std::path::Path>) -> Command {
    // Patches pass through UTF-8 text (and optionally delta) before parsing.
    // Quote non-ASCII path bytes so this conversion cannot lose file identities.
    command.args(["-c", "core.quotePath=true"]);
    crate::patch_options::apply(&mut command, directory);
    command
}

#[cfg(windows)]
const NULL_DEVICE: &str = "NUL";
#[cfg(not(windows))]
const NULL_DEVICE: &str = "/dev/null";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    pub kind: CommitKind,
    pub annotation: Option<Annotation>,
    pub diff_args: Vec<String>,
    pub hash: String,
    pub short_hash: String,
    pub decorations: Decorations,
    pub subject: String,
    pub author: String,
    pub author_email: String,
    pub author_date: String,
    pub collaborators: Collaborators,
    pub graph: Vec<String>,
    pub parents: Vec<String>,
    /// How the Log that loaded this commit traversed history.
    pub traversal: Traversal,
    /// Graph node marker, including Git comparisons/boundaries and our empty
    /// commit (`.`) and branch interchange (`@`) markers.
    pub graph_node: char,
    /// Branches not in the Log whose own history leaves it here.
    pub forks: Vec<Fork>,
}

/// Log-wide traversal options, which every commit of a Log shares.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Traversal {
    /// Follow only the first parent while retaining merge identity.
    pub first_parent_only: bool,
    /// Display Git's traversal in reverse order.
    pub reversed: bool,
}

impl Traversal {
    /// Option values and pathspecs can spell traversal flags. Git lets the last
    /// first-parent option win, while each --reverse toggles the display order.
    /// Also returns where a reversing --reverse is.
    fn parse(user_args: &[String]) -> (Self, Option<usize>) {
        let mut traversal = Self::default();
        let mut reverse = None;
        let mut args = user_args[..options_end(user_args)].iter().enumerate();
        while let Some((index, arg)) = args.next() {
            if crate::log_format::takes_git_value(arg) {
                args.next();
                continue;
            }
            match arg.as_str() {
                "--first-parent" => traversal.first_parent_only = true,
                "--no-first-parent" => traversal.first_parent_only = false,
                "--reverse" => {
                    traversal.reversed = !traversal.reversed;
                    reverse = Some(index);
                }
                _ => {}
            }
        }
        (traversal, reverse.filter(|_| traversal.reversed))
    }
}

/// Git's styled ref names, with a plain view for identity checks and search.
/// Keep both representations together so ANSI escapes never become ref text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Decorations {
    plain: String,
    ansi: String,
}

impl Decorations {
    pub fn ansi(&self) -> &str {
        &self.ansi
    }

    #[cfg(test)]
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

impl std::ops::Deref for Decorations {
    type Target = str;

    fn deref(&self) -> &str {
        &self.plain
    }
}

impl From<String> for Decorations {
    fn from(ansi: String) -> Self {
        let plain = crate::ansi::plain(&ansi);
        if plain.is_empty() {
            Self::default()
        } else {
            Self { plain, ansi }
        }
    }
}

impl From<&str> for Decorations {
    fn from(ansi: &str) -> Self {
        ansi.to_owned().into()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Collaborators {
    pub codex: bool,
    pub claude: bool,
    pub gemini: bool,
    pub copilot: bool,
    pub others: usize,
    /// `Co-authored-by` values crediting an agent, as Git parsed them from the
    /// trailers, so Show can mark them without asking Git again.
    pub agent_trailers: Vec<String>,
}

/// What a row of a view other than Log describes beyond its commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Annotation {
    Reflog(ReflogEntry),
    Blame(crate::blame::BlameLine),
    Stash(crate::stash::StashEntry),
    Branch(crate::branches::BranchNode),
    Bisect(crate::bisect::Entry),
}

impl Commit {
    pub fn graph_parents(&self) -> &[String] {
        if self.traversal.first_parent_only {
            &self.parents[..self.parents.len().min(1)]
        } else {
            &self.parents
        }
    }

    /// Stash headings identify a list entry as well as its saved commit.
    pub fn show_cache_key(&self) -> String {
        match &self.annotation {
            Some(Annotation::Stash(entry)) => format!("{} {}", self.hash, entry.selector),
            _ => self.hash.clone(),
        }
    }

    pub fn reflog(&self) -> Option<&ReflogEntry> {
        match &self.annotation {
            Some(Annotation::Reflog(entry)) => Some(entry),
            _ => None,
        }
    }

    pub fn branch(&self) -> Option<&crate::branches::BranchNode> {
        match &self.annotation {
            Some(Annotation::Branch(node)) => Some(node),
            _ => None,
        }
    }

    pub fn blame(&self) -> Option<&crate::blame::BlameLine> {
        match &self.annotation {
            Some(Annotation::Blame(line)) => Some(line),
            _ => None,
        }
    }

    /// Whether patches apply textconv, as the blame that listed this commit did.
    pub fn textconv(&self) -> bool {
        self.blame().is_none_or(|line| line.file.textconv)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReflogEntry {
    pub reference: String,
    pub show_reference: bool,
    /// Whether Git has a rebase of this ref in progress. Without one, a
    /// rebase start without an end was left by `git rebase --quit`.
    pub rebasing: bool,
    pub updated_at: String,
    /// Raw reflog time, independent of relative or truncated display dates.
    pub timestamp: String,
    /// Older identical events in the full reflog, before display count limits.
    pub occurrence: usize,
    pub actor: String,
    pub action: String,
}

/// Read ref-update events, preserving repeated visits to the same commit.
pub fn load_reflog(args: &[String]) -> Result<Vec<Commit>, String> {
    read_reflog(args, &Cancel::default(), None::<fn(Vec<Commit>)>)
}

fn read_reflog(
    args: &[String],
    cancel: &Cancel,
    mut recent: Option<impl FnOnce(Vec<Commit>)>,
) -> Result<Vec<Commit>, String> {
    let mut options = Vec::new();
    let mut reference = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-n" | "--max-count" | "--date" => {
                let value = args.next().ok_or_else(|| format!("{arg} requires a value"))?;
                let option = if arg == "-n" { "--max-count" } else { arg };
                options.push(format!("{option}={value}"));
            }
            "--all" => options.push(arg.clone()),
            _ if arg.starts_with("--max-count=") || arg.starts_with("--date=") => {
                options.push(arg.clone());
            }
            _ if arg.starts_with("-n") && arg[2..].bytes().all(|b| b.is_ascii_digit()) => {
                options.push(arg.clone());
            }
            _ if !arg.starts_with('-') && !arg.contains("@{") && reference.is_none() => {
                reference = Some(arg.clone());
            }
            _ => return Err(format!("unsupported reflog argument {arg:?}; use glog reflog [--watch] [ref] [--all] [-n COUNT] [--date=STYLE] [--color=WHEN]")),
        }
    }
    let date = configured_log_date("format-local:%Y-%m-%d %H:%M:%S")?;
    let command = || {
        let mut command = read_command();
        command
            .args(["--no-pager", "reflog", "show"])
            // Reflog selectors need an explicit --date to show times, not indices.
            .arg(format!("--date={date}"))
            .env("LC_ALL", "C")
            .args(&options)
            .args([
                "--no-color",
                "--no-patch",
                "--no-show-signature",
                "--no-notes",
            ])
            .arg("-z")
            .arg("--format=%H%x00%h%x00%gD%x00%gs%x00%s%x00%gn%x00%P%x00%ae%x00%(trailers:key=Co-authored-by,valueonly,unfold,separator=%x1d)")
            .args(&reference);
        command
    };
    let mut raw_command = command();
    raw_command.args(["--date=raw", "--max-count=-1"]);
    let rebasing = crate::operation::rebase_logged();
    let output = read_output_cancellable(command().arg("--"), cancel, |mut stdout, output| {
        if recent.is_none() {
            return stdout.read_to_end(output);
        }
        reflog::read_with_prefix(stdout, output, |bytes| {
            if let Ok(commits) = parse_reflog(&String::from_utf8_lossy(bytes), rebasing) {
                recent.take().unwrap()(commits);
            }
        })
    })
    .map_err(|error| format!("could not run git reflog: {error}"))?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        if error.contains("does not have any commits yet") {
            return Ok(Vec::new());
        }
        return Err(stderr_message("git reflog failed", &output.stderr));
    }
    let mut commits = parse_reflog(&String::from_utf8_lossy(&output.stdout), rebasing)?;
    if commits.is_empty() {
        return Ok(commits);
    }
    // A count limit can leave only a few displayed rows while the raw read
    // still spans years. Publish those rows when the raw stream crosses the
    // same threshold, then finish assigning their stable visit identities.
    let raw_output = read_output_cancellable(
        raw_command.arg("--"),
        cancel,
        |mut stdout, output| match recent {
            Some(recent) => reflog::read_with_prefix(stdout, output, |_| recent(commits.clone())),
            None => stdout.read_to_end(output),
        },
    )
    .map_err(|error| format!("could not read reflog timestamps: {error}"))?;
    if !raw_output.status.success() {
        return Err(stderr_message("git reflog failed", &raw_output.stderr));
    }
    let mut raw = parse_reflog(&String::from_utf8_lossy(&raw_output.stdout), rebasing)?;
    // Number identical visits from the end of the full reflog. Numbering only
    // displayed rows changes a visit's identity when a count limit trims one.
    // This keeps identities stable when visits are appended. Deleting an older
    // identical same-second visit renumbers survivors; Git exposes no unique
    // event ID to distinguish that deletion from removing a newer duplicate.
    let mut occurrences = std::collections::HashMap::new();
    for commit in raw.iter_mut().rev() {
        let Some(Annotation::Reflog(event)) = &mut commit.annotation else {
            unreachable!("parsed reflog entry");
        };
        let occurrence = occurrences
            .entry((
                &commit.hash,
                &event.reference,
                &event.timestamp,
                &event.actor,
                &event.action,
            ))
            .or_insert(0);
        event.occurrence = *occurrence;
        *occurrence += 1;
    }
    // Do not attach timestamps to unrelated rows if the reflog changed between
    // reads. Watch sessions retry this transient error automatically.
    if commits.len() > raw.len()
        || commits.iter().zip(&raw).any(|(display, raw)| {
            let display_event = display.reflog().expect("parsed reflog entry");
            let raw_event = raw.reflog().expect("parsed reflog entry");
            display.hash != raw.hash
                || display_event.reference != raw_event.reference
                || display_event.actor != raw_event.actor
                || display_event.action != raw_event.action
        })
    {
        return Err("reflog changed while loading; retry".into());
    }
    for (commit, raw) in commits.iter_mut().zip(raw) {
        let Some(Annotation::Reflog(event)) = &mut commit.annotation else {
            unreachable!("parsed reflog entry");
        };
        let raw_event = raw.reflog().expect("parsed reflog entry");
        event.timestamp = raw_event.timestamp.clone();
        event.occurrence = raw_event.occurrence;
    }
    Ok(commits)
}

fn parse_reflog(output: &str, rebasing: bool) -> Result<Vec<Commit>, String> {
    if output.is_empty() {
        return Ok(Vec::new());
    }
    let fields: Vec<_> = output
        .strip_suffix('\0')
        .unwrap_or(output)
        .split('\0')
        .collect();
    let (records, remainder) = fields.as_chunks::<{ reflog::FIELDS }>();
    if !remainder.is_empty() {
        return Err("invalid Git reflog output".into());
    }
    let first_ref = records
        .first()
        .and_then(|fields| fields[2].split_once("@{").map(|(reference, _)| reference));
    let show_reference = records
        .iter()
        .any(|fields| fields[2].split_once("@{").map(|(reference, _)| reference) != first_ref);
    records
        .iter()
        .map(|fields| {
            let (reference, date) = fields[2]
                .split_once("@{")
                .ok_or("missing reflog update time")?;
            let date = date.strip_suffix('}').ok_or("invalid reflog update time")?;
            if date.chars().any(char::is_control) {
                return Err("Git reflog dates must fit on one line; use --date=iso-strict".into());
            }
            let mut commit = pseudo_commit(CommitKind::Revision, fields[1], fields[4]);
            commit.hash = fields[0].into();
            commit.parents = fields[6].split_whitespace().map(str::to_owned).collect();
            // Deduplicate credits against the commit author, not the ref-update actor.
            commit.collaborators = Collaborators::parse(fields[8], fields[7]);
            commit.graph = vec![String::new()];
            commit.annotation = Some(Annotation::Reflog(ReflogEntry {
                reference: reference.into(),
                show_reference,
                rebasing: rebasing && reference == "HEAD",
                updated_at: date.into(),
                timestamp: date.into(),
                occurrence: 0,
                actor: fields[5].into(),
                action: fields[3].into(),
            }));
            Ok(commit)
        })
        .collect()
}

impl Collaborators {
    pub(crate) fn parse(trailers: &str, author_email: &str) -> Self {
        let mut result = Self::default();
        let mut seen = HashSet::new();
        seen.insert(author_email.trim().to_ascii_lowercase());
        for trailer in trailers.split(COAUTHOR) {
            let Some(email) = coauthor_email(trailer) else {
                continue;
            };
            let agent = Agent::from_email(&email);
            if agent.is_some() {
                // Keep repeated credits too: Show marks every line.
                result.agent_trailers.push(trailer.trim().to_owned());
            }
            if !seen.insert(email) {
                continue;
            }
            match agent {
                Some(Agent::Codex) => result.codex = true,
                Some(Agent::Claude) => result.claude = true,
                Some(Agent::Gemini) => result.gemini = true,
                Some(Agent::Copilot) => result.copilot = true,
                None => result.others += 1,
            }
        }
        result
    }
}

/// A coding agent recognized from its `Co-authored-by` email.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agent {
    Codex,
    Claude,
    Gemini,
    Copilot,
}

impl Agent {
    fn from_email(email: &str) -> Option<Self> {
        match email {
            "codex@openai.com" | "noreply@openai.com" => Some(Self::Codex),
            "noreply@anthropic.com" => Some(Self::Claude),
            "gemini-cli@google.com"
            | "176961590+gemini-code-assist[bot]@users.noreply.github.com" => Some(Self::Gemini),
            "175728472+copilot@users.noreply.github.com" => Some(Self::Copilot),
            _ => None,
        }
    }
}

/// The lowercase email of a `Name <email>` trailer value.
fn coauthor_email(value: &str) -> Option<String> {
    let (name, email) = value.trim().rsplit_once('<')?;
    let email = email.strip_suffix('>')?.trim().to_ascii_lowercase();
    (!name.trim().is_empty() && email.contains('@')).then_some(email)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitKind {
    WorkingTree,
    Revision,
    Staged,
    Unstaged,
    Comparison { worktree: bool },
}

pub(crate) fn configured_log_date(fallback: &str) -> Result<String, String> {
    configured_log_date_at(fallback, None)
}

pub(crate) fn configured_log_date_at(
    fallback: &str,
    repository: Option<&Repository>,
) -> Result<String, String> {
    let configured_date = read_command_at(repository)
        .args(["config", "--get", "log.date"])
        .output()
        .map_err(|error| format!("could not read Git date configuration: {error}"))?;
    match configured_date.status.code() {
        Some(0) => {
            let date = String::from_utf8_lossy(&configured_date.stdout);
            Ok(date.strip_suffix('\n').unwrap_or(&date).to_owned())
        }
        Some(1) => Ok(fallback.into()),
        _ => Err(stderr_message(
            "could not read Git date configuration",
            &configured_date.stderr,
        )),
    }
}

/// A Log of `user_args`, listed in Git's graph order even when they
/// reverse it, as Git draws no graph in reverse. Pass where that
/// `--reverse` is, to leave it out.
fn log_command(
    user_args: &[String],
    reverse: Option<usize>,
    repository: Option<&Repository>,
) -> Result<Command, String> {
    let mut command = read_command_at(repository);
    command.env("LC_ALL", "C");
    // Use configuration so --date and --relative-date retain their precedence.
    command.args([
        "-c",
        &format!(
            "log.date={}",
            configured_log_date_at("format-local:%Y-%m-%d %H:%M", repository)?
        ),
    ]);
    command.args(["--no-pager", "log"]);
    // User arguments come last because Git rejects options after a pathspec.
    command.args([
        "--graph",
        "--decorate=short",
        crate::print::session_color().view_arg(),
        "--no-abbrev-commit",
        "--pretty=format:%x1e%H%x1f%h%x1f%C(auto)%D%C(reset)%x1f%an%x1f%ae%x1f%ad%x1f%(trailers:key=Co-authored-by,valueonly,unfold,separator=%x1d)%x1f%P%x1f%m%S%x1f%s%x1f",
    ]);
    command.args(
        (user_args.iter().enumerate())
            .filter(|&(index, _)| Some(index) != reverse)
            .map(|(_, arg)| arg),
    );
    Ok(command)
}

/// A loaded history and optional marker work that does not delay its first frame.
pub struct LoadedLog {
    pub commits: Vec<Commit>,
    pub interchanges: Option<interchanges::Pending>,
}

impl From<Vec<Commit>> for LoadedLog {
    fn from(commits: Vec<Commit>) -> Self {
        Self {
            commits,
            interchanges: None,
        }
    }
}

impl std::ops::Deref for LoadedLog {
    type Target = [Commit];
    fn deref(&self) -> &Self::Target {
        &self.commits
    }
}

/// Tests that inspect the final graph without running the event loop.
#[cfg(test)]
pub fn load_log(user_args: &[String]) -> Result<Vec<Commit>, String> {
    let mut loaded = load_log_at(user_args, None)?;
    if let Some(pending) = loaded.interchanges.take() {
        pending.settle(&mut loaded.commits);
    }
    Ok(loaded.commits)
}

pub fn load_log_at(
    user_args: &[String],
    repository: Option<&Repository>,
) -> Result<LoadedLog, String> {
    load_log_cancellable(user_args, repository, &Cancel::default())
}

pub(crate) fn load_log_cancellable(
    user_args: &[String],
    repository: Option<&Repository>,
    cancel: &Cancel,
) -> Result<LoadedLog, String> {
    let (commits, sources) = read_log_sources_at(user_args, repository, Missing::Fetch, cancel)?;
    let interchanges = (!commits.is_empty())
        .then(|| interchanges::Pending::new(user_args, sources, repository, &commits));
    Ok(LoadedLog {
        commits,
        interchanges,
    })
}

/// Commits alone, for views that draw no graph and so need no markers.
fn read_log_at(
    user_args: &[String],
    repository: Option<&Repository>,
) -> Result<Vec<Commit>, String> {
    Ok(read_log_sources_at(user_args, repository, Missing::Fetch, &Cancel::default())?.0)
}

/// Commits already in the repository. A partial clone's missing commits
/// fail the read rather than being fetched from its promisor remote, which
/// can prompt on the terminal. Git before `GIT_NO_LAZY_FETCH` fetches them
/// anyway, so the read is also detached from the terminal.
pub(crate) fn read_present_log_cancellable(
    user_args: &[String],
    repository: Option<&Repository>,
    cancel: &Cancel,
) -> Result<Vec<Commit>, String> {
    Ok(read_log_sources_at(user_args, repository, Missing::Fail, cancel)?.0)
}

/// What a log read does with objects a partial clone lacks.
enum Missing {
    Fetch,
    Fail,
}

fn read_log_sources_at(
    user_args: &[String],
    repository: Option<&Repository>,
    missing: Missing,
    cancel: &Cancel,
) -> Result<(Vec<Commit>, HashSet<String>), String> {
    cancel.check()?;
    let (traversal, reverse) = Traversal::parse(user_args);
    let mut command = log_command(user_args, reverse, repository)?;
    let output = match missing {
        Missing::Fetch => output_cancellable(&mut command, cancel),
        Missing::Fail => {
            output_without_terminal_cancellable(command.env("GIT_NO_LAZY_FETCH", "1"), cancel)
        }
    }
    .map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            "git executable not found".to_owned()
        } else {
            format!("could not run git log: {error}")
        }
    })?;
    cancel.check()?;
    let (mut commits, sources) = if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("does not have any commits yet")
            || stderr.contains("your current branch appears to be broken")
        {
            Default::default()
        } else {
            return Err(stderr_message("git log failed", &output.stderr));
        }
    } else {
        parse_log_sources(&String::from_utf8_lossy(&output.stdout))?
    };
    if traversal.reversed {
        commits.reverse();
    }
    for commit in &mut commits {
        commit.traversal = traversal;
    }
    cancel.check()?;
    empty_commits::mark(&mut commits, repository, cancel);
    cancel.check()?;
    Ok((commits, sources))
}

/// Read metadata for pinned revisions without an argument per commit.
pub(crate) fn load_revisions(
    hashes: &[String],
    date_args: &[String],
) -> Result<Vec<Commit>, String> {
    let mut args = vec![
        "--no-walk=unsorted".into(),
        "--no-graph".into(),
        "--stdin".into(),
    ];
    args.extend_from_slice(date_args);
    let mut command = log_command(&args, None, None)?;
    let input = hashes.join("\n") + "\n";
    let output =
        pipe_through(&mut command, input.as_bytes()).ok_or("could not read commit metadata")?;
    let mut commits = parse_log(&output)?;
    empty_commits::mark(&mut commits, None, &Cancel::default());
    Ok(commits)
}

pub type AncestryRead = Box<
    dyn FnOnce(&Cancel) -> Result<std::collections::HashMap<String, Vec<String>>, String> + Send,
>;

/// Stops the Git process of a read whose result is no longer wanted.
#[derive(Clone, Default)]
pub struct Cancel(Arc<Mutex<Cancelled>>);

#[derive(Default)]
struct Cancelled {
    cancelled: bool,
    child: Option<(Child, Termination)>,
}

enum Termination {
    Child,
    #[cfg(unix)]
    ProcessGroup,
    #[cfg(windows)]
    Job(std::os::windows::io::OwnedHandle),
}

impl Termination {
    fn spawn(command: &mut Command, detached: bool) -> std::io::Result<(Child, Self)> {
        if detached {
            without_terminal(command);
            #[cfg(unix)]
            return command.spawn().map(|child| (child, Self::ProcessGroup));
            #[cfg(windows)]
            return windows_job::spawn(command).map(|(child, job)| (child, Self::Job(job)));
        }
        command.spawn().map(|child| (child, Self::Child))
    }

    fn kill(&self, child: &mut Child) {
        #[cfg(unix)]
        if matches!(self, Self::ProcessGroup) {
            // SAFETY: setsid made the unreaped child's PID its process group ID.
            if unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) } == 0 {
                return;
            }
        }
        #[cfg(windows)]
        if let Self::Job(job) = self {
            if windows_job::terminate(job) {
                return;
            }
        }
        let _ = child.kill();
    }
}

impl Cancel {
    pub(crate) fn is_cancelled(&self) -> bool {
        self.0.lock().unwrap().cancelled
    }
    pub(crate) fn check(&self) -> Result<(), String> {
        if self.is_cancelled() {
            Err("cancelled".into())
        } else {
            Ok(())
        }
    }

    pub fn cancel(&self) {
        let mut state = self.0.lock().unwrap();
        state.cancelled = true;
        if let Some((child, termination)) = &mut state.child {
            termination.kill(child);
        }
    }

    fn register(&self, child: Child) {
        self.register_with_termination(child, Termination::Child);
    }

    fn register_with_termination(&self, mut child: Child, termination: Termination) {
        let mut state = self.0.lock().unwrap();
        if state.cancelled {
            termination.kill(&mut child);
        }
        state.child = Some((child, termination));
    }

    /// Wait for the registered child. Its termination, such as a Windows
    /// job that kills its processes when closed, stays alive until it exits.
    fn wait(&self) -> Option<std::io::Result<std::process::ExitStatus>> {
        self.finish(false)
    }

    /// Like [`Self::wait`], but stop the child first.
    fn kill_and_wait(&self) -> Option<std::io::Result<std::process::ExitStatus>> {
        self.finish(true)
    }

    fn finish(&self, kill: bool) -> Option<std::io::Result<std::process::ExitStatus>> {
        let (mut child, termination) = self.0.lock().unwrap().child.take()?;
        if kill {
            termination.kill(&mut child);
        }
        // The termination binding outlives this wait.
        Some(child.wait())
    }
}

/// A background Git read that stops when its result is no longer needed.
pub(crate) struct BackgroundRead<T> {
    receiver: std::sync::mpsc::Receiver<T>,
    cancel: Cancel,
}

impl<T: Send + 'static> BackgroundRead<T> {
    pub(crate) fn start(read: impl FnOnce(&Cancel) -> T + Send + 'static) -> Self {
        let (sender, receiver) = std::sync::mpsc::channel();
        let cancel = Cancel::default();
        let worker_cancel = cancel.clone();
        std::thread::spawn(move || {
            let _ = sender.send(read(&worker_cancel));
        });
        Self { receiver, cancel }
    }

    pub(crate) fn try_recv(&self) -> Result<T, std::sync::mpsc::TryRecvError> {
        self.receiver.try_recv()
    }

    /// Wait for the result, but stop reading if it takes longer than `limit`.
    pub(crate) fn within(
        self,
        limit: std::time::Duration,
    ) -> Result<T, std::sync::mpsc::RecvTimeoutError> {
        self.receiver.recv_timeout(limit)
    }
}

impl<T> Drop for BackgroundRead<T> {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Parent links through commits omitted by log filters, for merge folding,
/// around all but the `known` oldest revisions, whose links were read. Stop
/// below the oldest displayed commit: its ancestors cannot be displayed
/// earlier in Git's topological graph order, and may be a very large history.
/// The returned read runs Git, so it can run off the UI thread.
pub fn log_ancestry(commits: &[&Commit], known: usize) -> AncestryRead {
    log_ancestry_at(commits, known, None)
}

pub fn log_ancestry_at(
    commits: &[&Commit],
    known: usize,
    repository: Option<&Repository>,
) -> AncestryRead {
    let revisions: Vec<_> = commits
        .iter()
        .filter(|c| c.kind == CommitKind::Revision)
        .collect();
    let (new, read) = revisions.split_at(revisions.len().saturating_sub(known));
    let mut input = String::new();
    for commit in new {
        input.push_str(&commit.hash);
        input.push('\n');
    }
    // Exclude history already read, through the oldest known revisions.
    for commit in read {
        input.push('^');
        input.push_str(&commit.hash);
        input.push('\n');
    }
    // Exclude the ancestors of the oldest displayed commit.
    let oldest = revisions.last().into_iter().flat_map(|c| c.graph_parents());
    for parent in oldest {
        input.push('^');
        input.push_str(parent);
        input.push('\n');
    }
    let first_parent = revisions
        .iter()
        .any(|commit| commit.traversal.first_parent_only);
    let mut command = read_command_at(repository);
    Box::new(move |cancel| {
        command
            .args(["rev-list", "--parents", "--stdin"])
            .env("GIT_NO_LAZY_FETCH", "1");
        if first_parent {
            command.arg("--first-parent");
        }
        let output = pipe_through_cancellable(&mut command, input.as_bytes(), cancel)
            .map(|output| String::from_utf8_lossy(&output).into_owned())
            .ok_or("could not read ancestry for merge folding")?;
        Ok(output
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                Some((
                    fields.next()?.to_owned(),
                    fields.map(str::to_owned).collect(),
                ))
            })
            .collect())
    })
}

/// Watch mode includes one stable working-tree item ahead of committed
/// history: first, or last when the Log lists history reversed.
#[cfg(test)]
pub fn load_watch_log() -> Result<Vec<Commit>, String> {
    Ok(load_log_with_working_tree(&[], &Worktree::current()?, &Cancel::default())?.commits)
}

pub fn load_log_with_working_tree(
    args: &[String],
    worktree: &Worktree,
    cancel: &Cancel,
) -> Result<LoadedLog, String> {
    let mut loaded = load_log_cancellable(args, None, cancel)?;
    let summary = crate::status::working_tree_summary(worktree)?;
    let working_tree = working_tree_commit(&summary);
    if loaded
        .commits
        .iter()
        .any(|commit| commit.traversal.reversed)
    {
        loaded.commits.push(working_tree);
    } else {
        loaded.commits.insert(0, working_tree);
    }
    Ok(loaded)
}

/// Label a simple, explicitly named revision. Complex queries keep a short
/// generic title rather than guessing which operand describes their history.
pub(crate) fn log_title_revision(args: &[String]) -> Option<String> {
    let end = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    let [revision] = &args[..end] else {
        return None;
    };
    if revision.starts_with('-') {
        return None;
    }
    let output = read_command()
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            revision,
        ])
        .output()
        .ok()?;
    output.status.success().then(|| revision.clone())
}

/// Whether a Log with these arguments leads with the working tree: Git finds
/// that they name no revision, so the Log starts at HEAD, and no path, whose
/// limit the repository-wide working tree item would ignore. Arguments Git
/// rejects count as naming one, leaving loading the Log to report them.
pub fn log_shows_working_tree(args: &[String]) -> bool {
    // Git uses `--default` only when no revision is named, which makes an
    // invalid ref name there fail.
    let names_revision = || log_probe(&[], &["--default", "glog no revision"], args);
    // Git rejects these global settings together only once it parses a
    // pathspec. `--all` keeps an unborn HEAD from failing.
    let names_no_path = || {
        log_probe(
            &["--literal-pathspecs", "--icase-pathspecs"],
            &["--all"],
            args,
        )
    };
    args.is_empty() || (!names_revision() && names_no_path())
}

/// Whether Git accepts a Log with these arguments, without listing commits.
/// Unlike `--no-walk`, `--max-count=0` combines with options such as `--graph`.
/// It follows the user's options so that it overrides their `-n`.
fn log_probe(global: &[&str], options: &[&str], args: &[String]) -> bool {
    let (user_options, rest) = args.split_at(options_end(args));
    read_command()
        .args(global)
        .args(["log", "--format="])
        .args(options)
        .args(user_options)
        .arg("--max-count=0")
        .args(rest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

pub(crate) fn is_options_end(arg: &str) -> bool {
    matches!(arg, "--" | "--end-of-options")
}

/// Where Git stops reading options in Log arguments: at `--` or
/// `--end-of-options`, except when it belongs to an option as its value.
fn options_end(args: &[String]) -> usize {
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        if is_options_end(arg) {
            return index;
        }
        index += if crate::log_format::takes_git_value(arg) {
            2
        } else {
            1
        };
    }
    args.len()
}

pub fn working_tree_commit(summary: &crate::status::WorkingTreeSummary) -> Commit {
    let mut commit = pseudo_commit(
        CommitKind::WorkingTree,
        "worktree",
        &format!("Working tree · {summary}"),
    );
    commit.graph_node = if summary.is_idle() { '.' } else { '*' };
    commit.graph = vec![format!("{} ", commit.graph_node)];
    commit
}

/// Resolve a single commit before opening the terminal; defer ancestry traversal.
pub fn load_show_app(args: &[String]) -> Result<crate::app::App, String> {
    load_show_app_with(args, None, |_| {})
}

/// Load `glog show`, letting `prepare` configure a commit's view before its
/// Show text loads.
pub fn load_show_app_with(
    args: &[String],
    repository: Option<&Repository>,
    prepare: impl FnOnce(&mut crate::app::App),
) -> Result<crate::app::App, String> {
    let separator = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    let stat = args[..separator].iter().any(|arg| arg == "--stat");
    let revisions: Vec<_> = args[..separator]
        .iter()
        .filter(|arg| *arg != "--stat")
        .collect();
    let revision = match revisions.as_slice() {
        [] => "HEAD",
        [revision] if !revision.starts_with('-') => revision.as_str(),
        _ => return Err("usage: glog show [--stat] [commit] [-- pathspec...]".to_owned()),
    };
    // An unresolvable revision keeps Git's error, rather than one about a
    // file found by splitting a search pattern such as :/fix: at a colon.
    let object = resolve_revision(revision, repository)?;
    let hash = match peel_commit(&object, repository) {
        Ok(hash) => hash,
        Err(error) => {
            // Let Git interpret revision syntax: braces can be literal in ref
            // names and search patterns, and selectors can contain colons.
            for (index, _) in revision.match_indices(':') {
                if let Ok(hash) = resolve_show_commit(&revision[..index], repository) {
                    if stat || separator != args.len() {
                        return Err("use glog show REV:path without --stat or path filters".into());
                    }
                    return crate::blame::load_file(hash, &revision[index + 1..]);
                }
            }
            return Err(error);
        }
    };
    let commits = read_log_at(
        &["-1".to_owned(), hash.clone(), "--".to_owned()],
        repository,
    )?;
    let mut app = crate::app::App::new(commits);
    app.set_repository(repository.cloned());
    app.title_revision = revisions.first().map(|revision| revision.to_string());
    app.show_stat = stat;
    app.show_paths = args.get(separator + 1..).unwrap_or_default().to_vec();
    let mut history = if revisions.is_empty() {
        Vec::new()
    } else {
        vec![hash]
    };
    history.push("--".to_owned());
    history.extend(app.show_paths.iter().cloned());
    app.pending_history = Some(history);
    prepare(&mut app);
    app.switch_mode();
    Ok(app)
}

#[cfg(test)]
pub(crate) fn github_repository() -> Option<String> {
    github_repository_at(None)
}

pub(crate) fn github_repository_at(repository: Option<&Repository>) -> Option<String> {
    github_remote_at(repository).map(|(_, url)| url)
}

/// Use origin if it exists; otherwise the sole GitHub repository among the remotes.
pub(crate) fn github_remote_at(repository: Option<&Repository>) -> Option<(String, String)> {
    let remotes = remote_urls(repository)?;
    let github_url = |(remote, stored): &(String, String)| {
        remote_github_url(repository, remote, stored).map(|url| (remote.clone(), url))
    };
    if let Some(origin) = remotes.iter().find(|(remote, _)| remote == "origin") {
        return github_url(origin);
    }
    let mut repositories = remotes.iter().filter_map(github_url);
    let (remote, url) = repositories.next()?;
    repositories
        .all(|(_, other)| other == url)
        .then_some((remote, url))
}

/// Every remote's GitHub repository, origin's first, each repository once.
pub(crate) fn github_remotes_at(repository: Option<&Repository>) -> Vec<(String, String)> {
    let mut remotes: Vec<_> = remote_urls(repository)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(remote, stored)| {
            let url = remote_github_url(repository, &remote, &stored)?;
            Some((remote, url))
        })
        .collect();
    remotes.sort_by_key(|(remote, _)| remote != "origin");
    let mut seen = std::collections::HashSet::new();
    remotes.retain(|(_, url)| seen.insert(url.clone()));
    remotes
}

/// Each remote in configuration order, with the URL Git fetches from first.
fn remote_urls(repository: Option<&Repository>) -> Option<Vec<(String, String)>> {
    let output = read_command_at(repository)
        .args(["config", "--get-regexp", r"^remote\..*\.url$"])
        .output()
        .ok()?;
    let config = String::from_utf8(output.stdout).ok()?;
    let mut remotes: Vec<(String, String)> = Vec::new();
    for line in config.lines() {
        let Some((remote, url)) = line
            .split_once(' ')
            .and_then(|(key, url)| Some((key.strip_prefix("remote.")?.strip_suffix(".url")?, url)))
        else {
            continue;
        };
        if !remotes.iter().any(|(seen, _)| seen == remote) {
            remotes.push((remote.to_owned(), url.to_owned()));
        }
    }
    Some(remotes)
}

/// Preserve a stored GitHub URL even if transport is rewritten; resolve aliases locally.
fn remote_github_url(
    repository: Option<&Repository>,
    remote: &str,
    stored: &str,
) -> Option<String> {
    github_repository_url(stored).or_else(|| {
        let output = read_command_at(repository)
            .args(["remote", "get-url", remote])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let url = String::from_utf8(output.stdout).ok()?;
        github_repository_url(url.trim())
    })
}

pub(crate) fn github_repository_url(remote: &str) -> Option<String> {
    let path = if let Some((scheme, rest)) = remote.split_once("://") {
        if !matches!(scheme, "https" | "http" | "ssh" | "git") {
            return None;
        }
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit('@').next()?.split(':').next()?;
        if !host.eq_ignore_ascii_case("github.com") {
            return None;
        }
        path
    } else {
        let (authority, path) = remote.split_once(':')?;
        if !authority
            .rsplit('@')
            .next()?
            .eq_ignore_ascii_case("github.com")
        {
            return None;
        }
        path
    };
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, repo) = path.split_once('/')?;
    let valid = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    if !valid(owner) || !valid(repo) {
        return None;
    }
    Some(format!("https://github.com/{owner}/{repo}"))
}

/// What a revision name refers to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Object {
    /// The type of the object the name itself denotes, such as `tree` for
    /// `HEAD:src`. Absent where Git finds the name ambiguous, which it then
    /// rejects as a revision argument.
    pub kind: Option<String>,
    /// The commit the name peels to, preferring a commit among ambiguous
    /// abbreviations as Git does where it expects one.
    pub commit: Option<String>,
}

/// Map each name to the object it names. Names that resolve to nothing are
/// absent. One Git process checks every name, plus one after each name Git
/// exits on rather than answering.
pub(crate) fn resolve_objects<'a>(
    names: impl IntoIterator<Item = &'a str>,
    repository: Option<&Repository>,
) -> std::collections::HashMap<&'a str, Object> {
    // The batch protocol is line-based, so a name spanning lines names nothing.
    let names: Vec<_> = names
        .into_iter()
        .filter(|name| !name.contains('\n'))
        .collect();
    if names.is_empty() {
        return std::collections::HashMap::new();
    }
    // Ask for each name both as given and peeled to a commit. Peeling cannot
    // be the only query: Git reads a suffix after `REV:path` as part of the
    // path, so a tree such as `HEAD:src` would seem to name nothing.
    let queries: Vec<_> = names
        .iter()
        .flat_map(|name| [name.to_string(), format!("{name}^{{commit}}")])
        .collect();
    // Git answers each line in order; failures echo the name and a reason,
    // such as `missing` or `ambiguous`, in place of an object type.
    let found = |line: &str| {
        let (hash, kind) = line.rsplit_once(' ')?;
        matches!(kind, "commit" | "tree" | "blob" | "tag")
            .then(|| (hash.to_owned(), kind.to_owned()))
    };
    let answers = batch_check(&queries, "%(objectname) %(objecttype)", repository);
    names
        .into_iter()
        .zip(answers.chunks(2))
        .filter_map(|(name, answers)| {
            let [given, peeled] = answers else {
                return None;
            };
            let kind = given.as_deref().and_then(found).map(|(_, kind)| kind);
            let commit = peeled
                .as_deref()
                .and_then(found)
                .filter(|(_, kind)| kind == "commit")
                .map(|(hash, _)| hash);
            (kind.is_some() || commit.is_some()).then_some((name, Object { kind, commit }))
        })
        .collect()
}

/// Git's `cat-file --batch-check` answer to each query, one line per query.
/// Rather than answer some names, such as `HEAD@{99}`, Git exits; such a
/// query gets no answer and checking resumes after it.
pub(crate) fn batch_check(
    queries: &[String],
    format: &str,
    repository: Option<&Repository>,
) -> Vec<Option<String>> {
    let mut answers = Vec::with_capacity(queries.len());
    while answers.len() < queries.len() {
        let rest = &queries[answers.len()..];
        let input: String = rest.iter().map(|query| format!("{query}\n")).collect();
        let Some((output, success)) = pipe_through_with_status(
            read_command_at(repository)
                .arg("cat-file")
                .arg(format!("--batch-check={format}"))
                .env("GIT_NO_LAZY_FETCH", "1"),
            input.as_bytes(),
            &Cancel::default(),
        ) else {
            break;
        };
        let output = String::from_utf8_lossy(&output);
        answers.extend(
            output
                .lines()
                .take(rest.len())
                .map(|line| Some(line.to_owned())),
        );
        if success {
            break;
        }
        // Git exited at the first query it left unanswered.
        answers.push(None);
    }
    answers.resize(queries.len(), None);
    answers
}

/// Map each name to the commit it names, as autosquash resolves a revision:
/// tags peel to their commits, an ambiguous abbreviation names the one commit
/// among its candidates, and a name for another object type names nothing.
pub(crate) fn resolve_names<'a>(
    names: impl IntoIterator<Item = &'a str>,
    repository: Option<&Repository>,
) -> std::collections::HashMap<&'a str, String> {
    resolve_objects(names, repository)
        .into_iter()
        .filter_map(|(name, object)| Some((name, object.commit?)))
        .collect()
}

/// Map each abbreviated commit hash to its full hash. One Git process
/// checks every hash, plus one per hash that a hex-like ref name shadows.
pub(crate) fn resolve_commits<'a>(
    hashes: impl IntoIterator<Item = &'a str>,
    repository: Option<&Repository>,
) -> std::collections::HashMap<String, String> {
    let mut hashes: Vec<_> = hashes.into_iter().collect();
    hashes.sort_unstable();
    hashes.dedup();
    let check = |objects: &[&str]| {
        resolve_names(objects.iter().copied(), repository)
            .into_iter()
            .map(|(object, full)| (object.to_owned(), full))
            .collect::<std::collections::HashMap<_, _>>()
    };
    if hashes.is_empty() {
        return std::collections::HashMap::new();
    }
    let mut resolved = check(&hashes);
    // Git prefers a ref named like the hash, so look up such hashes as objects.
    for hash in hashes {
        if resolved.get(hash).is_none_or(|full| full.starts_with(hash)) {
            continue;
        }
        let objects = read_command_at(repository)
            .args(["rev-parse", &format!("--disambiguate={hash}")])
            .env("GIT_NO_LAZY_FETCH", "1")
            .stderr(Stdio::null())
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
            .unwrap_or_default();
        let objects: Vec<_> = objects.lines().collect();
        // Tags and trees may share the prefix; only a unique commit counts.
        let mut commits = check(&objects)
            .into_iter()
            .filter(|(object, full)| object == full)
            .map(|(_, full)| full);
        match (commits.next(), commits.next()) {
            (Some(full), None) => resolved.insert(hash.to_owned(), full),
            _ => resolved.remove(hash),
        };
    }
    resolved
}

/// Git's default Show format places the indented message after the header.
pub(crate) fn commit_message_range(text: &str) -> std::ops::Range<usize> {
    let mut lines = text.lines().enumerate();
    let Some((blank, _)) = lines.find(|(_, line)| crate::ansi::plain(line).trim().is_empty())
    else {
        return 0..0;
    };
    let start = blank + 1;
    let end = start
        + lines
            .take_while(|(_, line)| crate::ansi::plain(line).starts_with("    "))
            .count();
    start..end
}

fn resolve_show_commit(revision: &str, repository: Option<&Repository>) -> Result<String, String> {
    peel_commit(&resolve_revision(revision, repository)?, repository)
}

fn resolve_revision(revision: &str, repository: Option<&Repository>) -> Result<String, String> {
    let output = read_command_at(repository)
        .args(["rev-parse", "--verify", "--end-of-options", revision])
        .output()
        .map_err(|error| format!("could not resolve revision: {error}"))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned());
    }
    // rev-parse --verify only says it needed a single revision; cat-file
    // names the missing object or path.
    let stderr = read_command_at(repository)
        .args(["cat-file", "-t", revision])
        .output()
        .ok()
        .filter(|diagnosis| !diagnosis.status.success())
        .map_or(output.stderr, |diagnosis| diagnosis.stderr);
    Err(stderr_message("could not resolve revision", &stderr))
}

/// The commit HEAD points to, or None on an unborn branch.
pub(crate) fn head_commit(repository: Option<&Repository>) -> Result<Option<String>, String> {
    let output = read_command_at(repository)
        .args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
        .output()
        .map_err(|error| format!("could not resolve HEAD: {error}"))?;
    match output.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        )),
        Some(1) => Ok(None),
        _ => Err(stderr_message("could not resolve HEAD", &output.stderr)),
    }
}

/// Peel a resolved object: after REV:, Git treats an appended ^{commit} as
/// part of the filename instead of a type requirement.
fn peel_commit(object: &str, repository: Option<&Repository>) -> Result<String, String> {
    let output = read_command_at(repository)
        .args(["rev-parse", "--verify", "--end-of-options"])
        .arg(format!("{object}^{{commit}}"))
        .output()
        .map_err(|error| format!("could not resolve commit: {error}"))?;
    if !output.status.success() {
        return Err(stderr_message("could not resolve commit", &output.stderr));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Open a diff without traversing committed history.
pub fn load_diff_app(args: &[String]) -> Result<crate::app::App, String> {
    let (separator, paths_start) = match args.iter().position(|arg| arg == "--") {
        Some(separator) => (separator, separator + 1),
        None => {
            let start = diff_paths_start(args)?;
            (start, start)
        }
    };
    let stat = args[..separator].iter().any(|arg| arg == "--stat");
    let options: Vec<_> = args[..separator]
        .iter()
        .filter(|arg| *arg != "--stat")
        .cloned()
        .collect();
    let (cached, revisions) = comparison_options(&options);
    if revisions.iter().any(|arg| arg.starts_with('-'))
        || revisions.len() > if cached { 1 } else { 2 }
    {
        return Err(
            "usage: glog diff [--cached] [--stat] [-UN] [revision [revision]] [[--] pathspec...]"
                .to_owned(),
        );
    }
    // Resolve the sides before loading the patch, so Blame reads the versions
    // it shows even after refs move.
    // Only Blame needs the sides, so failing to resolve them reports there.
    let sides = comparison_sides(&options, None).and_then(|sides| {
        sides.ok_or_else(|| "Cannot blame a combined diff of several revisions".to_owned())
    });
    let kind = match (revisions.is_empty(), cached) {
        (true, true) => CommitKind::Staged,
        (true, false) => CommitKind::Unstaged,
        (false, _) => CommitKind::Comparison {
            worktree: matches!(sides, Ok((_, Version::Worktree))),
        },
    };
    let mut entry = match kind {
        CommitKind::Unstaged => pseudo_commit(kind, "worktree", "Unstaged changes"),
        CommitKind::Staged => pseudo_commit(kind, "index", "Staged changes"),
        _ => pseudo_commit(kind, "diff", &format!("Diff {}", options.join(" "))),
    };
    entry.diff_args = if matches!(kind, CommitKind::Comparison { .. }) {
        options
    } else {
        options
            .into_iter()
            .filter(|arg| crate::patch_options::unified_context(arg).is_some())
            .collect()
    };
    let paths = args[paths_start..].to_vec();
    let text = show(&entry, &paths)?;
    let mut app = crate::app::App::new(if text.is_empty() {
        Vec::new()
    } else {
        vec![entry]
    });
    app.show_stat = stat;
    app.show_paths = paths;
    app.diff_sides = Some(sides.map(|(old, new)| crate::blame::PatchSides::Pair { old, new }));
    app.title_command = Some(
        std::iter::once("Diff")
            .chain(args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" "),
    );
    if !app.commits.is_empty() {
        app.mode = crate::app::Mode::Show;
        app.show_text = text;
        app.ensure_show_rows();
    }
    Ok(app)
}

/// Without `--`, git diff starts its paths at the first argument that is not
/// a revision. As in Git, they must all exist and cannot be followed by options.
fn diff_paths_start(args: &[String]) -> Result<usize, String> {
    let candidates: Vec<_> = (0..args.len())
        .filter(|&index| !args[index].starts_with('-'))
        .collect();
    if candidates.is_empty() {
        return Ok(args.len());
    }
    let output = read_command()
        .args(["rev-parse", "--no-revs"])
        .args(candidates.iter().map(|&index| &args[index]))
        .output()
        .map_err(|error| format!("could not resolve diff revisions: {error}"))?;
    if !output.status.success() {
        return Err(stderr_message(
            "could not resolve diff revisions",
            &output.stderr,
        ));
    }
    // Git echoes the paths, which are the trailing candidates.
    let first = (0..=candidates.len())
        .find(|&first| {
            let mut expected = Vec::new();
            for &index in &candidates[first..] {
                expected.extend_from_slice(args[index].as_bytes());
                expected.push(b'\n');
            }
            expected == output.stdout
        })
        .ok_or("could not separate diff revisions from paths")?;
    let start = candidates.get(first).copied().unwrap_or(args.len());
    if let Some(option) = args[start..].iter().find(|arg| arg.starts_with('-')) {
        return Err(format!(
            "option '{option}' must come before non-option arguments"
        ));
    }
    Ok(start)
}

/// Whether `glog diff` options compare against the index, and their revisions.
fn comparison_options(options: &[String]) -> (bool, Vec<&String>) {
    let cached = options.iter().any(|arg| arg == "--cached");
    (
        cached,
        options
            .iter()
            .filter(|arg| {
                *arg != "--cached" && crate::patch_options::unified_context(arg).is_none()
            })
            .collect(),
    )
}

/// The endpoints Git resolves diff revisions to, with a `^` marking
/// excluded ones.
fn resolve_revisions(
    revisions: &[&String],
    repository: Option<&Repository>,
) -> Result<Vec<String>, String> {
    // One argument can expand to multiple endpoints (HEAD^!, HEAD^-),
    // while HEAD^@ can expand to just one parent or none for a root commit.
    let output = read_command_at(repository)
        .args(["rev-parse", "--revs-only", "--end-of-options"])
        .args(revisions)
        .arg("--")
        .output()
        .map_err(|error| format!("could not resolve diff revisions: {error}"))?;
    if !output.status.success() {
        return Err(stderr_message(
            "could not resolve diff revisions",
            &output.stderr,
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_owned)
        .collect())
}

/// A version of the repository's files that a diff side can show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Version {
    Revision(String),
    Index,
    ConflictStage(u8),
    Worktree,
    /// A working tree file that Git does not track.
    Untracked,
}

/// The old and new sides of a `glog diff` comparison, as git diff picks
/// them, or None for a combined diff of several revisions. The old side is
/// None when it is an unborn HEAD.
fn comparison_sides(
    diff_args: &[String],
    repository: Option<&Repository>,
) -> Result<Option<(Option<Version>, Version)>, String> {
    let (cached, revisions) = comparison_options(diff_args);
    let resolved = resolve_revisions(&revisions, repository)?;
    let (excluded, included): (Vec<_>, Vec<_>) = resolved
        .iter()
        .partition(|revision| revision.starts_with('^'));
    let revision = |revision: &str| Version::Revision(revision.to_owned());
    let current = if cached {
        Version::Index
    } else {
        Version::Worktree
    };
    Ok(match (&excluded[..], &included[..]) {
        // A..B and B^! exclude the old side; A...B excludes the merge bases
        // and lists B first. A merge's M^! excludes several parents, so Git
        // shows a combined diff for it.
        ([old], [new]) | ([old, ..], [new, _]) => Some((Some(revision(&old[1..])), revision(new))),
        ([], []) if cached => Some((
            head_commit(repository)?.map(Version::Revision),
            Version::Index,
        )),
        ([], []) => Some((Some(Version::Index), Version::Worktree)),
        ([], [old]) => Some((Some(revision(old)), current)),
        ([], [old, new]) => Some((Some(revision(old)), revision(new))),
        _ => None,
    })
}

#[cfg(test)]
pub fn watch_fingerprint() -> Result<u64, String> {
    watch_fingerprint_in(&Worktree::current()?)
}

/// What watching the working tree reloads on.
pub fn watch_fingerprint_in(worktree: &Worktree) -> Result<u64, String> {
    let mut fingerprint = DefaultHasher::new();
    hash_command(
        &mut fingerprint,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        false,
    )?;
    hash_command(
        &mut fingerprint,
        &["diff", "--binary", "--no-ext-diff"],
        false,
    )?;
    hash_command(
        &mut fingerprint,
        &["diff", "--cached", "--binary", "--no-ext-diff"],
        false,
    )?;
    fingerprint.write_u64(refs_fingerprint_at(None)?);
    let root = worktree.root();
    // Operations such as a rebase can change without changing any file.
    worktree.operations.fingerprint(&mut fingerprint);
    for path in untracked_paths(&[])? {
        fingerprint.write(path.as_os_str().as_encoded_bytes());
        let display = path.display();
        let path = root.join(&path);
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| format!("could not inspect untracked file {display}: {error}"))?;
        let file_type = metadata.file_type();
        fingerprint.write_u64(metadata.len());
        fingerprint.write_u8(u8::from(file_type.is_file()));
        fingerprint.write_u8(u8::from(file_type.is_dir()));
        fingerprint.write_u8(u8::from(file_type.is_symlink()));
        fingerprint.write_u8(u8::from(metadata.permissions().readonly()));
        let modified = metadata
            .modified()
            .map_err(|error| format!("could not inspect untracked file {display}: {error}"))?
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| format!("invalid modification time for {display}: {error}"))?;
        fingerprint.write_u64(modified.as_secs());
        fingerprint.write_u32(modified.subsec_nanos());
        if file_type.is_symlink() {
            let target = fs::read_link(&path)
                .map_err(|error| format!("could not read untracked symlink {display}: {error}"))?;
            fingerprint.write(target.as_os_str().as_encoded_bytes());
        }
    }
    Ok(fingerprint.finish())
}

/// Branch pickers and scoped Logs need only ref changes, including switching
/// between branches at the same commit or changing origin's default branch.
pub fn refs_fingerprint_at(repository: Option<&Repository>) -> Result<u64, String> {
    let mut fingerprint = DefaultHasher::new();
    for args in [
        vec!["show-ref", "--head", "--dereference"],
        vec!["symbolic-ref", "--quiet", "HEAD"],
        vec!["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
    ] {
        hash_command_at(&mut fingerprint, &args, true, repository)?;
    }
    Ok(fingerprint.finish())
}

/// Reflog edits can leave every ref unchanged (drop, expire, or reset to HEAD).
/// Raw selectors include timestamps independently of the display date format.
pub(crate) fn reflog_fingerprint() -> Result<u64, String> {
    let mut fingerprint = DefaultHasher::new();
    hash_command(
        &mut fingerprint,
        &[
            "reflog",
            "show",
            "--all",
            "--date=raw",
            "--no-color",
            "--format=%H %gD %gs %gn",
        ],
        true,
    )?;
    fingerprint.write_u8(u8::from(crate::operation::rebase_logged()));
    Ok(fingerprint.finish())
}

fn hash_command(
    fingerprint: &mut impl Hasher,
    args: &[&str],
    allow_failure: bool,
) -> Result<(), String> {
    hash_command_at(fingerprint, args, allow_failure, None)
}

fn hash_command_at(
    fingerprint: &mut impl Hasher,
    args: &[&str],
    allow_failure: bool,
    repository: Option<&Repository>,
) -> Result<(), String> {
    let output = read_command_at(repository)
        .args(args)
        .output()
        .map_err(|error| format!("could not inspect repository: {error}"))?;
    if !output.status.success() && !allow_failure {
        return Err(stderr_message(
            "git repository inspection failed",
            &output.stderr,
        ));
    }
    fingerprint.write(&output.stdout);
    fingerprint.write(&output.stderr);
    Ok(())
}

fn parse_log(output: &str) -> Result<Vec<Commit>, String> {
    Ok(parse_log_sources(output)?.0)
}

/// Commits, with the revisions as given to Git from which it reached them.
/// Boundary commits are reached from excluded revisions, so they add none.
fn parse_log_sources(output: &str) -> Result<(Vec<Commit>, HashSet<String>), String> {
    // Inspect dates before splitting into graph lines: a newline in %ad would
    // otherwise split the metadata record and silently discard the commit.
    for record in output.split(RECORD).skip(1) {
        if let Some(date) = record.split(FIELD).nth(5) {
            if date.contains(['\n', '\r']) {
                return Err(
                    "Git author dates must fit on one line; use --date=short or change log.date"
                        .to_owned(),
                );
            }
        }
    }
    let mut pending_graph = Vec::new();
    let mut commits = Vec::new();
    let mut sources = HashSet::new();
    for line in output.lines() {
        if let Some(marker) = line.find(RECORD) {
            let fields: Vec<_> = line[marker + 1..].splitn(10, FIELD).collect();
            if fields.len() == 10 {
                pending_graph.push(line[..marker].to_owned());
                let mut source = fields[8].chars();
                if source.next() != Some('-') {
                    sources.insert(source.as_str().to_owned());
                }
                commits.push(Commit {
                    kind: CommitKind::Revision,
                    annotation: None,
                    diff_args: Vec::new(),
                    hash: fields[0].to_owned(),
                    short_hash: fields[1].to_owned(),
                    decorations: fields[2].into(),
                    author: fields[3].to_owned(),
                    author_email: fields[4].to_owned(),
                    author_date: fields[5].to_owned(),
                    collaborators: Collaborators::parse(fields[6], fields[4]),
                    parents: fields[7].split_whitespace().map(str::to_owned).collect(),
                    // With a patch, Git continues the graph after the subject.
                    subject: (fields[9].rsplit_once(FIELD))
                        .map_or(fields[9], |(subject, _)| subject)
                        .to_owned(),
                    graph: std::mem::take(&mut pending_graph),
                    traversal: Traversal::default(),
                    graph_node: crate::ansi::plain(&line[..marker])
                        .chars()
                        .find(|c| matches!(c, '*' | 'o' | '<' | '>' | '=' | '+'))
                        .unwrap_or('*'),
                    forks: Vec::new(),
                });
            }
        } else if !line.is_empty() {
            pending_graph.push(line.to_owned());
        }
    }
    Ok((commits, sources))
}

#[cfg(test)]
fn working_tree_entries() -> Result<Vec<Commit>, String> {
    let unstaged =
        has_diff(&["diff", "--quiet", "--no-ext-diff"])? || !untracked_paths(&[])?.is_empty();
    let staged = has_diff(&["diff", "--cached", "--quiet", "--no-ext-diff"])?;
    let mut entries = Vec::new();
    if unstaged {
        entries.push(pseudo_commit(
            CommitKind::Unstaged,
            "worktree",
            "Unstaged changes",
        ));
    }
    if staged {
        entries.push(pseudo_commit(CommitKind::Staged, "index", "Staged changes"));
    }
    Ok(entries)
}

fn pseudo_commit(kind: CommitKind, short_hash: &str, subject: &str) -> Commit {
    Commit {
        kind,
        annotation: None,
        diff_args: Vec::new(),
        hash: format!("[{short_hash}]"),
        short_hash: short_hash.to_owned(),
        decorations: Default::default(),
        author: String::new(),
        author_email: String::new(),
        author_date: String::new(),
        collaborators: Collaborators::default(),
        subject: subject.to_owned(),
        graph: vec!["* ".to_owned()],
        traversal: Traversal::default(),
        graph_node: '*',
        forks: Vec::new(),
        parents: Vec::new(),
    }
}

#[cfg(test)]
fn has_diff(args: &[&str]) -> Result<bool, String> {
    let status = read_command()
        .args(args)
        .status()
        .map_err(|error| format!("could not inspect working tree: {error}"))?;
    match status.code() {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => Err("git diff failed while inspecting working tree".to_owned()),
    }
}

pub fn show(commit: &Commit, paths: &[String]) -> Result<String, String> {
    show_at(commit, paths, None)
}

pub fn show_at(
    commit: &Commit,
    paths: &[String],
    repository: Option<&Repository>,
) -> Result<String, String> {
    if let Some(Annotation::Stash(entry)) = &commit.annotation {
        return crate::stash::show(commit, entry);
    }
    match commit.kind {
        CommitKind::WorkingTree => Err("Working tree opens the Status view".to_owned()),
        CommitKind::Comparison { .. } => {
            let mut args = vec!["diff", "--color=always", "--no-ext-diff"];
            args.extend(commit.diff_args.iter().map(String::as_str));
            show_diff(&args, paths)
        }
        CommitKind::Revision => {
            let text = show_revision(commit, paths, repository)?;
            Ok(mark_agent_coauthors(
                &text,
                &commit.collaborators.agent_trailers,
            ))
        }
        CommitKind::Staged => {
            let mut args = vec!["diff", "--cached", "--color=always", "--no-ext-diff"];
            args.extend(commit.diff_args.iter().map(String::as_str));
            show_diff(&args, paths)
        }
        CommitKind::Unstaged => show_unstaged(&commit.diff_args, paths),
    }
}

fn show_revision(
    commit: &Commit,
    paths: &[String],
    repository: Option<&Repository>,
) -> Result<String, String> {
    let mut command = patch_command_at(repository);
    command.args(["--no-pager", "show"]);
    if !commit.textconv() {
        command.arg("--no-textconv");
    }
    let output = command
        .args([
            // Message links and styles require the full, indented message.
            "--format=medium",
            "--decorate=short",
            "--color=always",
            "--no-ext-diff",
            "--full-index",
            "--submodule=short",
        ])
        .args(DIFF_PREFIX_ARGS)
        .arg(&commit.hash)
        .arg("--")
        .args(paths)
        .env("GIT_PAGER", "cat")
        .output()
        .map_err(|error| format!("could not run git show: {error}"))?;
    if !output.status.success() {
        return Err(stderr_message("git show failed", &output.stderr));
    }
    let mut text = format_output(output.stdout)?;
    if !paths.is_empty() && crate::diff::file_sections(&text).is_empty() {
        text.push_str("\nNo changes matched the supplied paths.\n");
    }
    Ok(text)
}

/// Put Log's agent icons before the names of agent coauthors in Show's message.
/// Only `Co-authored-by` lines of the message's final paragraph whose values Git
/// reported as trailers are marked, so quoted trailers in the body stay as written.
fn mark_agent_coauthors(text: &str, agent_trailers: &[String]) -> String {
    if agent_trailers.is_empty() {
        return text.to_owned();
    }
    let mut lines: Vec<String> = text.split_inclusive('\n').map(str::to_owned).collect();
    let message_range = commit_message_range(text);
    let message = message_range.start;
    let end = message_range.end;
    let paragraph = (message..end)
        .rev()
        .find(|&index| lines[index].trim().is_empty())
        .map_or(message, |index| index + 1);
    for line in &mut lines[paragraph..end] {
        if line.contains('\x1b') {
            continue;
        }
        let Some((key, value)) = line.trim().split_once(':') else {
            continue;
        };
        if !key.eq_ignore_ascii_case("co-authored-by")
            || !agent_trailers.iter().any(|trailer| trailer == value.trim())
        {
            continue;
        }
        let Some(agent) = coauthor_email(value).and_then(|email| Agent::from_email(&email)) else {
            continue;
        };
        let newline = if line.ends_with('\n') { "\n" } else { "" };
        *line = format!(
            "    {key}: {} {}{newline}",
            crate::log_format::agent_icon_ansi(agent),
            value.trim()
        );
    }
    lines.concat()
}

fn show_diff(args: &[&str], paths: &[String]) -> Result<String, String> {
    let output = patch_command()
        .args(args)
        .args(["--full-index", "--submodule=short"])
        .args(DIFF_PREFIX_ARGS)
        .arg("--")
        .args(paths)
        .env("GIT_PAGER", "cat")
        .output()
        .map_err(|error| format!("could not run git diff: {error}"))?;
    if !output.status.success() {
        return Err(stderr_message("git diff failed", &output.stderr));
    }
    format_output(output.stdout)
}

fn show_unstaged(options: &[String], paths: &[String]) -> Result<String, String> {
    let output = patch_command()
        .args([
            "diff",
            "--color=always",
            "--no-ext-diff",
            "--full-index",
            "--submodule=short",
        ])
        .args(options)
        .args(DIFF_PREFIX_ARGS)
        .arg("--")
        .args(paths)
        .output()
        .map_err(|error| format!("could not run git diff: {error}"))?;
    if !output.status.success() {
        return Err(stderr_message("git diff failed", &output.stderr));
    }
    let mut formatted = format_output(output.stdout)?;
    let root = repository_root()?;
    for path in untracked_paths(paths)? {
        let metadata = fs::symlink_metadata(root.join(&path)).map_err(|error| {
            format!(
                "could not inspect untracked file {}: {error}",
                path.display()
            )
        })?;
        let bytes = path.as_os_str().as_encoded_bytes();
        let old_path = git_quote_path(&[b"a/", bytes].concat());
        let new_path = git_quote_path(&[b"b/", bytes].concat());
        let mode = file_mode(&metadata);
        formatted.push_str(&format!(
            "\x1b[1mdiff --git {old_path} {new_path}\x1b[m\n\x1b[1mnew file mode {mode:o}\x1b[m\nglog-lazy-untracked:{}\n",
            hex_encode(bytes)
        ));
    }
    Ok(formatted)
}

/// The URL that `gitmodules`, the contents of a `.gitmodules` file, records
/// for the submodule at `path`. Relative URLs resolve against `superproject`,
/// the URL of the repository holding the file.
pub(crate) fn submodule_url(
    gitmodules: &[u8],
    path: &[u8],
    superproject: Option<&str>,
) -> Option<String> {
    let mut config = read_command();
    config.args(["config", "--file", "-", "--null", "--list"]);
    let output = pipe_through_bytes(&mut config, gitmodules)?;
    // Each entry is `KEY\nVALUE`; submodule names may hold dots.
    let entries: Vec<_> = output
        .split(|&byte| byte == 0)
        .filter_map(|entry| {
            let newline = entry.iter().position(|&byte| byte == b'\n')?;
            let key = std::str::from_utf8(&entry[..newline]).ok()?;
            let name = key.strip_prefix("submodule.")?;
            let (name, variable) = name.rsplit_once('.')?;
            Some((name, variable, &entry[newline + 1..]))
        })
        .collect();
    let (name, _, _) = entries
        .iter()
        .find(|(_, variable, value)| *variable == "path" && *value == path)?;
    let url = entries.iter().find_map(|(other, variable, value)| {
        (other == name && *variable == "url").then(|| String::from_utf8(value.to_vec()).ok())?
    })?;
    if !(url.starts_with("./") || url.starts_with("../")) {
        return Some(url);
    }
    let mut resolved: Vec<_> = superproject?.trim_end_matches('/').split('/').collect();
    for component in url.split('/') {
        match component {
            "." | "" => {}
            ".." => {
                resolved.pop()?;
            }
            component => resolved.push(component),
        }
    }
    Some(resolved.join("/"))
}

/// Read only local objects; never fetch or compare against the current checkout.
pub fn show_submodule(
    repository: Option<&Repository>,
    path: impl AsRef<std::path::Path>,
    old: &str,
    new: &str,
) -> Result<(Repository, String), String> {
    let root = match repository {
        Some(repository) => repository.work_tree()?.to_owned(),
        None => repository_root()?,
    };
    let directory = root.join(path.as_ref());
    let path = path.as_ref().display();
    // Without this check Git can walk up to the superproject for an empty,
    // uninitialized submodule directory.
    if !directory.join(".git").exists() {
        return Err(format!("Submodule {path} is not initialized locally"));
    }
    let output = patch_command_in(&directory)
        .env("GIT_NO_LAZY_FETCH", "1")
        .args([
            "--no-pager",
            "diff",
            "--color=always",
            "--no-ext-diff",
            "--no-textconv",
            "--full-index",
            "--submodule=short",
        ])
        .args(DIFF_PREFIX_ARGS)
        .args([old, new, "--"])
        .output()
        .map_err(|e| format!("could not read submodule {path}: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "Submodule {path}: cannot compare recorded commits (history may be missing locally)"
        ));
    }
    Ok((
        Repository::checked_out(directory),
        format_output(output.stdout)?,
    ))
}

/// Shows untracked `path`, relative to the repository root.
pub fn show_untracked(path: &std::path::Path) -> Result<String, String> {
    show_untracked_in(&repository_root()?, path)
}

/// Shows untracked `path`, relative to `root`, labeled by that relative path.
pub fn show_untracked_in(root: &std::path::Path, path: &std::path::Path) -> Result<String, String> {
    let name = path.to_string_lossy();
    // Git lists untracked nested repositories as directories, which have no
    // content of their own to diff.
    if fs::symlink_metadata(root.join(path)).is_ok_and(|metadata| metadata.is_dir()) {
        return Err(format!(
            "{name} is an untracked nested repository; add it as a submodule to see its changes"
        ));
    }
    let mut output = Vec::new();
    if !untracked_regular_file_diff(&root.join(path), path, &mut output)? {
        let untracked = patch_command_in(root)
            .args([
                "--no-pager",
                "diff",
                "--no-index",
                "--color=always",
                "--no-ext-diff",
            ])
            .args(DIFF_PREFIX_ARGS)
            .args(["--", NULL_DEVICE])
            .arg(path)
            .output()
            .map_err(|error| format!("could not diff untracked file {name}: {error}"))?;
        // Exit code 1 means the files differ, but Git also uses it for
        // errors such as unreadable paths.
        let reported_error = untracked
            .stderr
            .split(|&byte| byte == b'\n')
            .any(|line| line.starts_with(b"error:"));
        if !matches!(untracked.status.code(), Some(0 | 1)) || reported_error {
            return Err(stderr_message("git diff failed", &untracked.stderr));
        }
        output = untracked.stdout;
    }
    format_output(output)
}

fn untracked_regular_file_diff(
    full_path: &std::path::Path,
    path: &std::path::Path,
    output: &mut Vec<u8>,
) -> Result<bool, String> {
    let name = path.to_string_lossy();
    let metadata = fs::symlink_metadata(full_path)
        .map_err(|error| format!("could not inspect untracked file {name}: {error}"))?;
    if !metadata.file_type().is_file() {
        return Ok(false);
    }

    // Generate the simple new-file patch directly. Spawning `git diff
    // --no-index` once per untracked file is painfully slow for generated
    // trees containing thousands of files, even when every binary file only
    // contributes a three-line notice.
    let mut file = fs::File::open(full_path)
        .map_err(|error| format!("could not read untracked file {name}: {error}"))?;
    let mut contents = Vec::with_capacity(8_000);
    Read::by_ref(&mut file)
        .take(8_000)
        .read_to_end(&mut contents)
        .map_err(|error| format!("could not read untracked file {name}: {error}"))?;

    let bytes = path.as_os_str().as_encoded_bytes();
    let old_path = git_quote_path(&[b"a/", bytes].concat());
    let new_path = git_quote_path(&[b"b/", bytes].concat());
    let mode = file_mode(&metadata);
    output.extend_from_slice(
        format!(
            "\x1b[1mdiff --git {old_path} {new_path}\x1b[m\n\x1b[1mnew file mode {mode:o}\x1b[m\n"
        )
        .as_bytes(),
    );
    if contents.contains(&0) {
        output.extend_from_slice(
            format!("\x1b[1mBinary files /dev/null and {new_path} differ\x1b[m\n").as_bytes(),
        );
        return Ok(true);
    }

    file.read_to_end(&mut contents)
        .map_err(|error| format!("could not read untracked file {name}: {error}"))?;

    let line_count = contents.iter().filter(|byte| **byte == b'\n').count()
        + usize::from(!contents.is_empty() && contents.last() != Some(&b'\n'));
    if contents.is_empty() {
        return Ok(true);
    }
    output.extend_from_slice(
        format!(
            "\x1b[1m--- /dev/null\x1b[m\n\x1b[1m+++ {new_path}\x1b[m\n\x1b[36m@@ -0,0 +1,{line_count} @@\x1b[m\n"
        )
        .as_bytes(),
    );
    for line in contents.split_inclusive(|byte| *byte == b'\n') {
        output.extend_from_slice(b"\x1b[32m+");
        output.extend_from_slice(line);
        output.extend_from_slice(b"\x1b[m");
        if line.last() != Some(&b'\n') {
            output.extend_from_slice(b"\n\x1b[1m\\ No newline at end of file\x1b[m\n");
        }
    }
    Ok(true)
}

fn git_quote_path(path: &[u8]) -> String {
    if path
        .iter()
        .all(|&byte| (b' '..=b'~').contains(&byte) && byte != b'"' && byte != b'\\')
    {
        return String::from_utf8_lossy(path).into_owned();
    }
    let mut quoted = String::from("\"");
    for &byte in path {
        match byte {
            b'"' => quoted.push_str("\\\""),
            b'\\' => quoted.push_str("\\\\"),
            b'\n' => quoted.push_str("\\n"),
            b'\r' => quoted.push_str("\\r"),
            b'\t' => quoted.push_str("\\t"),
            b' '..=b'~' => quoted.push(byte as char),
            _ => quoted.push_str(&format!("\\{byte:03o}")),
        }
    }
    quoted.push('"');
    quoted
}

pub(crate) fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&hex[index..index + 2], 16))
        .collect::<Result<Vec<_>, _>>()
        .ok()
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX[usize::from(byte >> 4)] as char);
        encoded.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    encoded
}

#[cfg(unix)]
fn file_mode(metadata: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    if metadata.file_type().is_symlink() {
        0o120000
    } else if metadata.permissions().mode() & 0o111 == 0 {
        0o100644
    } else {
        0o100755
    }
}

#[cfg(not(unix))]
fn file_mode(_metadata: &fs::Metadata) -> u32 {
    0o100644
}

/// Lists untracked paths relative to the repository root, matching patch
/// headers, while `paths` stay relative to the current directory.
fn untracked_paths(paths: &[String]) -> Result<Vec<std::path::PathBuf>, String> {
    // Unlike `git diff`, `ls-files` only covers the current directory by default.
    let whole_repository = [":/".to_owned()];
    let output = read_command()
        .args([
            "ls-files",
            "--others",
            "--exclude-standard",
            "--full-name",
            "-z",
            "--",
        ])
        .args(if paths.is_empty() {
            &whole_repository[..]
        } else {
            paths
        })
        .output()
        .map_err(|error| format!("could not list untracked files: {error}"))?;
    if !output.status.success() {
        return Err(stderr_message("git ls-files failed", &output.stderr));
    }
    Ok(parse_untracked_paths(&output.stdout))
}

pub(crate) fn raw_path(bytes: &[u8]) -> std::path::PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::OsStr::from_bytes(bytes).into()
    }
    #[cfg(not(unix))]
    {
        String::from_utf8_lossy(bytes).into_owned().into()
    }
}

/// The inverse of `raw_path`.
pub(crate) fn path_bytes(path: &std::path::Path) -> std::borrow::Cow<'_, [u8]> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().into()
    }
    #[cfg(not(unix))]
    {
        match path.to_string_lossy() {
            std::borrow::Cow::Borrowed(text) => text.as_bytes().into(),
            std::borrow::Cow::Owned(text) => text.into_bytes().into(),
        }
    }
}

/// Repository variables such as GIT_DIR take precedence over `-C` and the
/// working directory. They describe the repository glog was started in, so
/// like Git's own submodule commands, clear them (keeping `-c` configuration)
/// for commands in another repository.
const REPOSITORY_ENV: [&str; 13] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// Prepares `command` to run in `directory`, which may be a submodule.
fn repository_env<'a>(command: &'a mut Command, directory: &std::path::Path) -> &'a mut Command {
    static MAIN_ROOT: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    if !REPOSITORY_ENV
        .iter()
        .any(|name| env::var_os(name).is_some())
    {
        return command;
    }
    if MAIN_ROOT
        .get_or_init(|| {
            Repository::main()
                .ok()
                .map(|main| main.directory().to_owned())
        })
        .as_deref()
        != Some(directory)
    {
        for name in REPOSITORY_ENV {
            command.env_remove(name);
        }
        return command;
    }
    // Git resolves relative paths in these after changing to `directory`, so
    // anchor them to the directory glog was started in.
    let Ok(current) = env::current_dir() else {
        return command;
    };
    for name in REPOSITORY_PATH_ENV {
        if let Some(value) = env::var_os(name) {
            command.env(name, current.join(value));
        }
    }
    if let Some(value) = env::var_os("GIT_ALTERNATE_OBJECT_DIRECTORIES") {
        let paths = env::split_paths(&value).map(|path| current.join(path));
        if let Ok(value) = env::join_paths(paths) {
            command.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", value);
        }
    }
    command
}

/// The variables in [`REPOSITORY_ENV`] holding a single path.
const REPOSITORY_PATH_ENV: [&str; 8] = [
    "GIT_CONFIG",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// The current worktree, which stays the same while glog watches it, and
/// its operations in progress.
#[derive(Clone)]
pub struct Worktree {
    pub operations: crate::operation::Reader,
}

impl Worktree {
    pub fn current() -> Result<Self, String> {
        Ok(Self {
            operations: crate::operation::Reader::new(repository_root()?),
        })
    }

    pub fn root(&self) -> &std::path::Path {
        self.operations.root()
    }
}

/// Git terminates its raw repository path with exactly one newline.
pub(crate) fn repository_root() -> Result<std::path::PathBuf, String> {
    let output = read_command()
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|error| format!("could not locate repository: {error}"))?;
    if !output.status.success() {
        return Err(stderr_message(
            "could not locate repository",
            &output.stderr,
        ));
    }
    Ok(raw_path(
        output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout),
    ))
}

fn parse_untracked_paths(output: &[u8]) -> Vec<std::path::PathBuf> {
    output
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(raw_path)
        .collect()
}

pub(crate) fn format_output(output: Vec<u8>) -> Result<String, String> {
    let plain = String::from_utf8_lossy(&output).into_owned();
    if delta_enabled() {
        if let Some(formatted) = run_delta(&output) {
            return Ok(formatted);
        }
    }
    Ok(plain)
}

pub(crate) fn delta_enabled() -> bool {
    !matches!(
        env::var("GLOG_DELTA").as_deref(),
        Ok("0" | "false" | "no" | "off")
    )
}

fn delta_command() -> Command {
    // Even with piped stdio, delta can open the controlling terminal to
    // query colors. Its reads race glog's input and leave fragments of
    // terminal replies in the pager. Older versions lack this option.
    const NO_QUERY: &str = "--detect-dark-light=never";
    static SUPPORTS_NO_QUERY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let mut command = Command::new("delta");
    command.args(["--paging=never", "--color-only"]);
    if *SUPPORTS_NO_QUERY.get_or_init(|| {
        Command::new("delta")
            .args([NO_QUERY, "--version"])
            .output()
            .is_ok_and(|out| out.status.success())
    }) {
        command.arg(NO_QUERY);
    }
    command
}

pub(crate) fn run_delta(input: &[u8]) -> Option<String> {
    pipe_through(&mut delta_command(), input)
}

/// Highlight independent snippets as context hunks in a single delta process.
/// Lines that delta changes (for example, by truncating them) have no styles.
pub(crate) fn highlight_sources<'a>(
    sources: impl IntoIterator<Item = (&'a str, &'a [String])>,
) -> Option<Vec<Vec<Option<String>>>> {
    use std::fmt::Write;
    if !delta_enabled() {
        return None;
    }
    let mut diff = String::new();
    let mut snippets = Vec::new();
    for (path, lines) in sources {
        if lines.is_empty() || path.chars().any(char::is_control) {
            return None;
        }
        let count = lines.len();
        let _ = writeln!(
            diff,
            "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1,{count} +1,{count} @@"
        );
        for line in lines {
            let _ = writeln!(diff, " {line}");
        }
        snippets.push(lines);
    }
    if snippets.is_empty() {
        return None;
    }
    let output = pipe_through(delta_command().arg("--tabs=0"), diff.as_bytes())?;
    let mut formatted = output.lines();
    let mut colored = Vec::with_capacity(snippets.len());
    for lines in snippets {
        let mut snippet = Vec::with_capacity(lines.len());
        formatted.nth(3)?;
        for source in lines {
            let line = formatted.next()?;
            let unchanged = crate::ansi::plain(line).strip_prefix(' ') == Some(source.as_str());
            snippet.push(unchanged.then(|| line.to_owned()));
        }
        colored.push(snippet);
    }
    formatted.next().is_none().then_some(colored)
}

pub(crate) fn pipe_through(command: &mut Command, input: &[u8]) -> Option<String> {
    pipe_through_bytes(command, input).map(|output| String::from_utf8_lossy(&output).into_owned())
}

/// Stream canonical patches into patch-id without keeping diff contents in
/// memory. Each process is cancellable when its branch snapshot is replaced.
pub(crate) fn patch_ids(
    repository: &Repository,
    hashes: &[String],
    cancel: &[Cancel; 2],
) -> Option<HashMap<String, String>> {
    use std::collections::HashMap;
    if hashes.is_empty() {
        return Some(HashMap::new());
    }
    let input = hashes.join("\n") + "\n";
    let mut diff = read_command_at(Some(repository))
        .args([
            "-c",
            "core.quotePath=true",
            "diff-tree",
            "--stdin",
            "--root",
            "-p",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--full-index",
            "--binary",
            "--diff-algorithm=myers",
            "--no-indent-heuristic",
            "--unified=3",
            "--inter-hunk-context=0",
            "--ignore-submodules=none",
            "--submodule=short",
            "--output-indicator-new=+",
            "--output-indicator-old=-",
            "--output-indicator-context= ",
        ])
        .args(DIFF_PREFIX_ARGS)
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdin = diff.stdin.take()?;
    let stdout = diff.stdout.take()?;
    cancel[0].register(diff);
    let output = std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input.as_bytes()));
        let read = (|| {
            let mut patch = read_command_at(Some(repository))
                .args(["-c", "patchid.verbatim=false", "patch-id", "--stable"])
                .stdin(stdout)
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let mut output = patch.stdout.take()?;
            cancel[1].register(patch);
            let mut text = String::new();
            output.read_to_string(&mut text).ok()?;
            cancel[1].wait()?.ok()?.success().then_some(text)
        })();
        if read.is_none() {
            cancel[0].cancel();
        }
        let success = cancel[0]
            .wait()
            .and_then(Result::ok)
            .is_some_and(|status| status.success());
        let written = matches!(writer.join(), Ok(Ok(())));
        (success && written).then_some(read).flatten()
    })?;
    let mut ids = HashMap::new();
    for line in output.lines() {
        let (patch, hash) = line.split_once(' ')?;
        ids.insert(hash.to_owned(), patch.to_owned());
    }
    Some(ids)
}

pub(crate) fn pipe_through_bytes(command: &mut Command, input: &[u8]) -> Option<Vec<u8>> {
    pipe_through_cancellable(command, input, &Cancel::default())
}

pub(crate) fn pipe_through_cancellable(
    command: &mut Command,
    input: &[u8],
    cancel: &Cancel,
) -> Option<Vec<u8>> {
    pipe_through_with_status(command, input, cancel)
        .and_then(|(output, success)| success.then_some(output))
}

/// Read object metadata without letting older Git versions prompt during a lazy fetch.
fn pipe_through_without_terminal_cancellable(
    command: &mut Command,
    input: &[u8],
    cancel: &Cancel,
) -> Option<Vec<u8>> {
    pipe_through_with_termination(command, input, cancel, true)
        .and_then(|(output, success)| success.then_some(output))
}

/// Like [`Command::output`] without input, but cancellable.
pub(crate) fn output_cancellable(
    command: &mut Command,
    cancel: &Cancel,
) -> std::io::Result<std::process::Output> {
    read_output_cancellable(command, cancel, |mut stdout, output| {
        stdout.read_to_end(output)
    })
}

pub(crate) fn read_output_cancellable(
    command: &mut Command,
    cancel: &Cancel,
    read_stdout: impl FnOnce(std::process::ChildStdout, &mut Vec<u8>) -> std::io::Result<usize>,
) -> std::io::Result<std::process::Output> {
    read_output_with_termination(command, cancel, false, read_stdout)
}

/// Run a Git command without prompting and cancel its transport helpers
/// along with Git so they close any inherited output pipes.
pub(crate) fn output_without_terminal_cancellable(
    command: &mut Command,
    cancel: &Cancel,
) -> std::io::Result<std::process::Output> {
    read_output_with_termination(command, cancel, true, |mut stdout, output| {
        stdout.read_to_end(output)
    })
}

fn read_output_with_termination(
    command: &mut Command,
    cancel: &Cancel,
    detached: bool,
    read_stdout: impl FnOnce(std::process::ChildStdout, &mut Vec<u8>) -> std::io::Result<usize>,
) -> std::io::Result<std::process::Output> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, termination) = Termination::spawn(command, detached)?;
    let pipes = child.stdout.take().zip(child.stderr.take());
    cancel.register_with_termination(child, termination);
    let (stdout, mut stderr) = pipes.ok_or_else(|| std::io::Error::other("missing pipes"))?;
    std::thread::scope(|scope| {
        let errors = scope.spawn(move || {
            let mut errors = Vec::new();
            stderr.read_to_end(&mut errors).map(|_| errors)
        });
        let mut output = Vec::new();
        let read = read_stdout(stdout, &mut output);
        let errors = errors
            .join()
            .map_err(|_| std::io::Error::other("stderr reader panicked"))?;
        let status = cancel
            .wait()
            .ok_or_else(|| std::io::Error::other("cancelled"))??;
        read?;
        Ok(std::process::Output {
            status,
            stdout: output,
            stderr: errors?,
        })
    })
}

/// The output, even where the command failed, and whether it succeeded.
fn pipe_through_with_status(
    command: &mut Command,
    input: &[u8],
    cancel: &Cancel,
) -> Option<(Vec<u8>, bool)> {
    pipe_through_with_termination(command, input, cancel, false)
}

fn pipe_through_with_termination(
    command: &mut Command,
    input: &[u8],
    cancel: &Cancel,
    detached: bool,
) -> Option<(Vec<u8>, bool)> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (mut child, termination) = Termination::spawn(command, detached).ok()?;
    let mut stdin = child.stdin.take()?;
    let mut stdout = child.stdout.take()?;
    cancel.register_with_termination(child, termination);
    std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input));
        let mut output = Vec::new();
        let read = stdout.read_to_end(&mut output);
        let written = writer.join();
        let status = cancel.wait()?.ok()?;
        // A failing command may stop reading early, so only a successful one
        // must have taken all the input.
        let written = matches!(written, Ok(Ok(())));
        read.is_ok()
            .then_some((output, written && status.success()))
    })
}

pub(crate) fn stderr_message(prefix: &str, stderr: &[u8]) -> String {
    let detail = String::from_utf8_lossy(stderr);
    let detail = detail.trim();
    if detail.is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix}: {detail}")
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #[cfg(unix)]
    #[test]
    fn commands_without_terminal_cannot_prompt_on_it() {
        let mut probe = Command::new("sh");
        probe.args(["-c", ": </dev/tty"]);
        assert!(!super::without_terminal(&mut probe)
            .status()
            .unwrap()
            .success());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn cancelling_a_detached_read_stops_helpers_holding_its_pipes() {
        use std::time::{Duration, Instant};

        #[cfg(windows)]
        const ROLE: &str = "GLOG_TEST_DETACHED_READ_ROLE";
        #[cfg(windows)]
        match env::var(ROLE).as_deref() {
            Ok("parent") => {
                let _helper = detached_read_test_command()
                    .env(ROLE, "helper")
                    .spawn()
                    .unwrap();
                // Leave the helper holding our inherited output pipes.
                std::process::exit(0);
            }
            Ok("helper") => {
                fs::write("ready", "").unwrap();
                std::thread::sleep(Duration::from_secs(30));
                return;
            }
            _ => {}
        }
        let directory = TestDirectory::new();
        #[cfg(unix)]
        let mut command = Command::new("sh");
        #[cfg(unix)]
        command.args(["-c", "sh -c 'touch ready; exec sleep 30' & wait"]);
        #[cfg(windows)]
        let mut command = detached_read_test_command();
        #[cfg(windows)]
        command.env(ROLE, "parent");
        command.current_dir(directory.path());
        let cancel = super::Cancel::default();
        let worker_cancel = cancel.clone();
        let (send, receive) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = super::output_without_terminal_cancellable(&mut command, &worker_cancel);
            send.send(result).ok();
        });

        let ready = || {
            #[cfg(windows)]
            // Test cancellation after Git's equivalent has already exited.
            if !cancel
                .0
                .lock()
                .unwrap()
                .child
                .as_mut()
                .is_some_and(|(child, _)| {
                    child
                        .try_wait()
                        .unwrap()
                        .is_some_and(|status| status.success())
                })
            {
                return false;
            }
            directory.path().join("ready").exists()
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let started = ready();
        cancel.cancel();
        assert!(started, "helper did not start");
        let output = receive
            .recv_timeout(Duration::from_secs(5))
            .expect("cancelled worker is still waiting on the helper's pipes")
            .unwrap();
        assert_eq!(output.status.success(), cfg!(windows));
        worker.join().unwrap();
    }

    #[cfg(windows)]
    fn detached_read_test_command() -> Command {
        let mut command = Command::new(env::current_exe().unwrap());
        command.args([
            "--exact",
            "git::tests::cancelling_a_detached_read_stops_helpers_holding_its_pipes",
        ]);
        command
    }

    #[test]
    fn delta_highlighting_disables_terminal_queries_when_supported() {
        let Ok(help) = Command::new("delta").arg("--help").output() else {
            return;
        };
        if String::from_utf8_lossy(&help.stdout).contains("--detect-dark-light") {
            assert!(delta_command()
                .get_args()
                .any(|arg| arg == "--detect-dark-light=never"));
        }
    }

    #[test]
    fn cancelling_a_read_stops_its_process() {
        let cancel = super::Cancel::default();
        let read = std::thread::spawn({
            let cancel = cancel.clone();
            move || {
                let mut command = std::process::Command::new("sleep");
                command.arg("30");
                super::pipe_through_cancellable(&mut command, b"", &cancel)
            }
        });
        let started = std::time::Instant::now();
        cancel.cancel();
        assert_eq!(read.join().unwrap(), None);
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    #[test]
    fn github_remote_urls_and_repository_selection() {
        for url in [
            "https://github.com/owner/repo.git",
            "git@github.com:owner/repo.git",
            "ssh://git@github.com/owner/repo.git",
            "ssh://git@github.com:22/owner/repo.git",
            "git://github.com/owner/repo/",
            "https://github.com/owner/repo",
        ] {
            assert_eq!(
                github_repository_url(url).as_deref(),
                Some("https://github.com/owner/repo"),
                "{url}"
            );
        }
        for url in [
            "https://gitlab.com/owner/repo",
            "https://github.com.evil/owner/repo",
            "https://github.com/owner/repo/issues",
            "https://github.com/../repo",
            "https://github.com/owner/repo?query",
            "owner/repo",
            "/tmp/owner/repo",
        ] {
            assert!(github_repository_url(url).is_none(), "{url}");
        }
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        assert!(github_repository().is_none());
        git(&[
            "config",
            "url.https://transport.invalid/.insteadOf",
            "git@github.com:",
        ]);
        git(&["remote", "add", "upstream", "git@github.com:owner/repo.git"]);
        assert_eq!(
            github_repository().as_deref(),
            Some("https://github.com/owner/repo")
        );
        git(&[
            "remote",
            "add",
            "other",
            "https://github.com/another/repo.git",
        ]);
        assert!(
            github_repository().is_none(),
            "ambiguous repositories are not guessed"
        );
        git(&["remote", "add", "origin", "https://gitlab.com/me/fork.git"]);
        assert!(
            github_repository().is_none(),
            "a non-GitHub origin is not replaced by another remote"
        );
        git(&["config", "url.https://github.com/.insteadOf", "gh:"]);
        git(&["remote", "set-url", "origin", "gh:me/fork.git"]);
        assert_eq!(
            github_repository().as_deref(),
            Some("https://github.com/me/fork")
        );
    }

    use super::*;
    use crate::app::LogAction;
    use std::{
        fmt::Write,
        fs,
        path::{Path, PathBuf},
        sync::{atomic::AtomicUsize, atomic::Ordering, Mutex, MutexGuard},
    };

    static CURRENT_DIR_LOCK: Mutex<()> = Mutex::new(());
    static NEXT_TEST_DIRECTORY: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn reflog_keeps_update_times_repeated_commits_and_navigation() {
        use crate::{
            app::{App, Mode},
            input, ui,
        };
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use ratatui::{backend::TestBackend, Terminal};

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        let git = |args: &[&str], date: &str| {
            trimmed(succeed(
                git_command(args)
                    .env("GIT_AUTHOR_DATE", "2001-01-01T00:00:00+00:00")
                    .env("GIT_AUTHOR_NAME", "Original author")
                    .env("GIT_COMMITTER_DATE", date),
            ))
        };
        let first = "2020-01-01T10:00:00+03:00";
        let second = "2020-01-02T11:00:00+03:00";
        let reset = "2020-01-03T12:00:00+03:00";
        git(&["init", "-q"], first);
        git(&["symbolic-ref", "HEAD", "refs/heads/main"], first);
        assert!(load_reflog(&[]).unwrap().is_empty());
        git(&["commit", "--allow-empty", "-qm", "feat: first"], first);
        git(&["commit", "--allow-empty", "-qm", "fix: second"], second);
        git(&["reset", "--soft", "HEAD~1"], reset);

        let entries = load_reflog(&["--date=iso-strict".into()]).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].hash, entries[2].hash);
        assert_eq!(entries[1].parents, [entries[0].hash.clone()]);
        assert!(entries[0].parents.is_empty());
        assert!(entries[2].parents.is_empty());
        let format = crate::log_format::LogFormat::default();
        assert_eq!(
            format.text(&entries[0]),
            format!(
                "{} {reset} Test reset: moving to HEAD~1",
                entries[0].short_hash
            )
        );
        for (entry, date) in entries.iter().zip([reset, second, first]) {
            assert_eq!(entry.reflog().unwrap().updated_at, date);
        }
        assert!(entries[0].reflog().unwrap().action.starts_with("reset:"));
        let named = load_reflog(&[
            "main".into(),
            "-n".into(),
            "1".into(),
            "--date=short".into(),
        ])
        .unwrap();
        assert_eq!(named.len(), 1);
        assert_eq!(named[0].reflog().unwrap().reference, "main");
        assert_eq!(named[0].reflog().unwrap().updated_at, "2020-01-03");
        let all = load_reflog(&["--all".into()]).unwrap();
        assert!(all.len() > entries.len());
        for entry in &all {
            let event = entry.reflog().unwrap();
            assert!(event.show_reference);
            assert!(format
                .text(entry)
                .contains(&format!("({})", event.reference)));
        }
        let default_entries = load_reflog(&[]).unwrap();
        let expected_date = git(
            &[
                "show",
                "-s",
                "--format=%cd",
                &format!(
                    "--date={}",
                    configured_log_date("format-local:%Y-%m-%d %H:%M:%S").unwrap()
                ),
                "HEAD@{1}",
            ],
            second,
        );
        assert_eq!(
            default_entries[1].reflog().unwrap().updated_at,
            expected_date
        );
        git(&["config", "log.date", "short"], first);
        assert_eq!(
            load_reflog(&[]).unwrap()[0].reflog().unwrap().updated_at,
            "2020-01-03"
        );
        assert_eq!(
            load_reflog(&["--date=iso-strict".into()]).unwrap()[0]
                .reflog()
                .unwrap()
                .updated_at,
            reset
        );
        for args in [
            vec!["--watch"],
            vec!["--date"],
            vec!["--delete"],
            vec!["HEAD@{0}"],
            vec!["missing-ref"],
        ] {
            assert!(load_reflog(&args.into_iter().map(str::to_owned).collect::<Vec<_>>()).is_err());
        }

        let mut app = App::new(entries);
        crate::initialize_log_filters(&mut app, Default::default());
        let mut terminal = Terminal::new(TestBackend::new(120, 10)).unwrap();
        terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("Reflog"));
        assert!(screen.contains(reset));
        assert!(screen.contains("reset: moving to HEAD~1"));
        assert_eq!(&app.visible_log_rows[..3], &[Some(0), Some(1), Some(2)]);
        assert!(app.type_buttons.is_empty());
        let key = |code, app: &mut App| {
            input::handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), app)
        };
        key(KeyCode::Char('G'), &mut app);
        assert_eq!(app.selected, 2);
        for code in ['t', 'M', 'Z', 'z'] {
            key(KeyCode::Char(code), &mut app);
        }
        assert!(app.status.is_none());
        key(KeyCode::Enter, &mut app);
        assert_eq!(app.mode, Mode::Show);
        assert!(crate::ansi::plain(&app.show_text).contains("feat: first"));
        input::handle(
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT)),
            &mut app,
        );
        assert_eq!(app.selected, 1);
        assert!(crate::ansi::plain(&app.show_text).contains("fix: second"));
        key(KeyCode::Tab, &mut app);
        assert_eq!(app.mode, Mode::Log);
        assert_eq!(app.selected, 1);
        app.search = Some("reset: moving".into());
        app.next_match(false);
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn opening_reflog_commits_preserves_coauthor_icons() {
        use crate::{app::Mode, input};
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        for (trailer, icon) in [
            ("Codex <codex@openai.com>", "꩜"),
            ("Claude Code <noreply@anthropic.com>", "❋"),
            ("Gemini CLI <gemini-cli@google.com>", "✦"),
            (
                "Copilot Autofix powered by AI <175728472+Copilot@users.noreply.github.com>",
                "🤖",
            ),
        ] {
            git(&[
                "commit",
                "--allow-empty",
                "-qm",
                &format!("Assisted commit\n\nCo-authored-by: {trailer}"),
            ]);
            let normal = load_log(&["-1".into()]).unwrap().remove(0);
            let mut app = load_reflog_app(&["-n1".into()]).unwrap();
            input::handle(
                Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                &mut app,
            );
            assert_eq!(app.mode, Mode::Show);
            assert!(crate::ansi::plain(&app.show_text)
                .contains(&format!("    Co-authored-by: {icon} {trailer}")));
            assert_eq!(app.commits[0].collaborators, normal.collaborators);
        }
    }

    #[test]
    fn reflog_amend_folds_keep_original_versions_available_in_show() {
        use crate::{app::App, input, ui};
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use ratatui::{backend::TestBackend, Terminal};

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["commit", "--allow-empty", "-qm", "base"]);
        std::fs::write("file", "original\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "original version"]);
        for version in ["middle", "newest"] {
            std::fs::write("file", format!("{version}\n")).unwrap();
            git(&["commit", "--amend", "-qam", &format!("{version} version")]);
        }
        let mut app = App::new(load_reflog(&[]).unwrap());
        assert_eq!(app.commits.len(), 4);
        let key = |code, app: &mut App| {
            input::handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), app)
        };
        let mut terminal = Terminal::new(TestBackend::new(140, 12)).unwrap();
        terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("newest version"));
        assert!(screen.contains("2 earlier versions"));
        assert!(!screen.contains("original version"));
        assert!(!screen.contains("middle version"));
        let visible: Vec<_> = app.visible_log_rows.iter().flatten().copied().collect();
        assert_eq!(visible, [0, 3]);
        key(KeyCode::Down, &mut app);
        assert_eq!(app.selected, 3);
        key(KeyCode::Up, &mut app);
        key(KeyCode::Char('z'), &mut app);
        key(KeyCode::Down, &mut app);
        assert_eq!(app.selected, 1);
        key(KeyCode::Enter, &mut app);
        assert_eq!(app.mode, crate::app::Mode::Show);
        assert!(crate::ansi::plain(&app.show_text).contains("+middle"));
        key(KeyCode::Tab, &mut app);
        key(KeyCode::Char('z'), &mut app);
        assert_eq!(app.selected, 0);
        app.search = Some("original version".into());
        app.next_match(false);
        assert_eq!(app.selected, 2);
        assert!(app.log_folds.visible(2));
        key(KeyCode::Enter, &mut app);
        assert!(crate::ansi::plain(&app.show_text).contains("+original"));
    }

    #[test]
    fn reflog_rebase_chains_allow_skipped_targets_and_reveal_nested_steps() {
        use crate::app::{App, LogAction};
        use ratatui::{backend::TestBackend, Terminal};

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        git(&["commit", "--allow-empty", "-qm", "base"]);
        git(&["checkout", "-qb", "topic"]);
        std::fs::write("topic", "change\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "topic change"]);
        git(&["checkout", "-q", "main"]);
        for name in ["first target", "skipped target", "last target"] {
            git(&["commit", "--allow-empty", "-qm", name]);
        }
        let old = git(&["rev-parse", "HEAD~2"]);
        let new = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-q", "topic"]);
        git(&["rebase", &old]);
        git(&["rebase", &new]);

        let mut app = App::new(load_reflog(&[]).unwrap());
        let shown = |app: &App| {
            (0..app.commits.len())
                .filter(|&index| app.log_folds.visible(index))
                .collect::<Vec<_>>()
        };
        let tail: Vec<_> = (6..app.commits.len())
            .filter(|&row| app.log_folds.visible(row))
            .collect();
        assert_eq!(shown(&app), [vec![0], tail.clone()].concat());
        assert_eq!(app.log_folds.label(0), " · 2 rebases");
        let mut terminal = Terminal::new(TestBackend::new(160, 15)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("2 rebases"));
        assert!(!screen.contains("rebase (pick):"));

        app.apply_log_action(LogAction::Fold);
        assert_eq!(shown(&app), [vec![0, 3], tail.clone()].concat());
        assert_eq!(app.log_folds.next_fold(0), Some("latest steps"));
        app.apply_log_action(LogAction::Fold);
        assert_eq!(shown(&app), [vec![0, 1, 2, 3], tail.clone()].concat());
        assert_eq!(app.log_folds.next_fold(0), Some("fold chain"));
        app.apply_log_action(LogAction::Fold);
        assert_eq!(shown(&app), [vec![0], tail.clone()].concat());

        app.search = Some(old.clone().into());
        app.next_match(false);
        assert_eq!(app.selected, 5);
        assert_eq!(shown(&app), [vec![0, 3, 4, 5], tail.clone()].concat());
        app.apply_log_action(LogAction::Fold);
        assert_eq!(app.selected, 3);
        assert_eq!(shown(&app), [vec![0, 3], tail].concat());

        // A partial oldest operation cannot become a child of the chain.
        let truncated = App::new(load_reflog(&["-n5".into()]).unwrap());
        assert_eq!(truncated.log_folds.label(0), " · 2 rebase steps");
        assert!(truncated.log_folds.visible(3));
        assert!(truncated.log_folds.visible(4));

        // --all interleaves branch updates; they remain independently visible.
        let all = App::new(load_reflog(&["--all".into()]).unwrap());
        let header = all
            .commits
            .iter()
            .position(|commit| {
                let entry = commit.reflog().unwrap();
                entry.reference == "HEAD" && entry.action.starts_with("rebase (finish):")
            })
            .unwrap();
        assert_eq!(all.log_folds.label(header), " · 2 rebases");
        for (index, commit) in all.commits.iter().enumerate() {
            if commit.reflog().unwrap().reference != "HEAD" {
                assert!(all.log_folds.visible(index));
            }
        }

        // A later rebase backwards does not absorb the earlier forward chain.
        git(&["rebase", "--onto", &old, &new]);
        let backwards = App::new(load_reflog(&[]).unwrap());
        assert_eq!(backwards.log_folds.label(0), " · 2 rebase steps");
        assert_eq!(backwards.log_folds.label(3), " · 2 rebases");
    }

    #[test]
    fn reflog_rebase_folds_follow_real_git_events_and_reveal_search_matches() {
        use crate::{app::App, input, ui};
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use ratatui::{backend::TestBackend, Terminal};

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file", "base\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        for text in ["first", "second"] {
            std::fs::write("file", format!("base\n{text}\n")).unwrap();
            git(&["commit", "-qam", text]);
        }
        let old_tip = git(&["rev-parse", "HEAD"]);
        git(&["rebase", "--force-rebase", "HEAD~2"]);
        let entries = load_reflog(&[]).unwrap();
        assert!(entries[0]
            .reflog()
            .unwrap()
            .action
            .starts_with("rebase (finish):"));
        let start = entries
            .iter()
            .position(|c| c.reflog().unwrap().action.starts_with("rebase (start):"))
            .unwrap();
        assert_eq!(start, 3);
        assert_eq!(entries[start + 1].hash, old_tip);
        // A count limit can cut off the start marker; that is not a fold.
        let truncated = App::new(load_reflog(&["-n".into(), "2".into()]).unwrap());
        assert!(truncated.log_folds.visible(1));
        assert_eq!(truncated.log_folds.marker(0), None);

        let mut app = App::new(entries);
        let key = |code, app: &mut App| {
            input::handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), app)
        };
        let mut terminal = Terminal::new(TestBackend::new(140, 12)).unwrap();
        terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("▶"));
        assert!(screen.contains("3 rebase steps"));
        assert!(!screen.contains("rebase (pick):"));
        let visible: Vec<_> = app.visible_log_rows.iter().flatten().copied().collect();
        assert_eq!(
            visible,
            [vec![0], (start + 1..app.commits.len()).collect()].concat()
        );
        key(KeyCode::Down, &mut app);
        assert_eq!(app.selected, start + 1);
        key(KeyCode::Up, &mut app);
        key(KeyCode::Char('z'), &mut app);
        assert!(app.log_folds.visible(1));
        key(KeyCode::Down, &mut app);
        assert_eq!(app.selected, 1);
        // Collapse from inside the operation and keep selection on its finish.
        key(KeyCode::Char('z'), &mut app);
        assert_eq!(app.selected, 0);
        assert!(!app.log_folds.visible(1));
        app.search = Some("rebase (pick): second".into());
        app.next_match(false);
        assert_eq!(app.selected, 1);
        assert!(app.log_folds.visible(1));
        terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        assert!(app.visible_log_rows.contains(&Some(1)));
        key(KeyCode::Enter, &mut app);
        assert_eq!(app.mode, crate::app::Mode::Show);
        assert!(crate::ansi::plain(&app.show_text).contains("+second"));
        key(KeyCode::Tab, &mut app);
        assert_eq!(app.selected, 1);
        assert_eq!(app.log_folds.marker(0), Some("▼"));

        let original = git(&["rev-parse", "HEAD"]);
        // Stop after replaying the first commit, then abandon the operation.
        fail(
            git_command(&["rebase", "--force-rebase", "--exec", "false", "HEAD~2"])
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com"),
        );
        assert!(load_reflog(&[]).unwrap()[0]
            .reflog()
            .unwrap()
            .action
            .starts_with("rebase (pick):"));
        git(&["rebase", "--abort"]);
        let mut aborted = App::new(load_reflog(&[]).unwrap());
        assert_eq!(aborted.commits[0].hash, original);
        assert!(aborted.commits[0]
            .reflog()
            .unwrap()
            .action
            .starts_with("rebase (abort):"));
        assert_eq!(aborted.log_folds.marker(0), Some("▶"));
        assert!(!aborted.log_folds.visible(1));
        assert!(!aborted.log_folds.visible(2));
        assert!(aborted.log_folds.visible(3));
        assert_eq!(aborted.commits[3].hash, original);
        terminal
            .draw(|frame| ui::draw(frame, &mut aborted))
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("rebase (abort):"));
        aborted.search = Some("rebase (pick): first".into());
        aborted.next_match(false);
        assert_eq!(aborted.selected, 1);
        assert!(aborted.log_folds.visible(1));
        key(KeyCode::Enter, &mut aborted);
        assert!(crate::ansi::plain(&aborted.show_text).contains("+first"));
    }

    #[test]
    fn reflog_amends_fold_while_a_rebase_todo_is_being_edited() {
        use crate::app::App;

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["commit", "--allow-empty", "-qm", "base"]);
        git(&["commit", "--allow-empty", "-qm", "original"]);
        git(&["commit", "--amend", "--allow-empty", "-qm", "amended"]);
        // Capture the state Git leaves while the todo editor is open, before
        // the rebase logs its start, then make the editor fail to end it.
        fail(&mut git_command(&[
            "-c",
            "sequence.editor=cp -R .git/rebase-merge editing; false",
            "rebase",
            "-qi",
            "HEAD~1",
        ]));
        std::fs::rename("editing", ".git/rebase-merge").unwrap();

        let app = App::new(load_reflog(&[]).unwrap());
        assert!(app.commits[0].reflog().unwrap().action.ends_with("amended"));
        assert_eq!(app.log_folds.marker(0), Some("▶"));
    }

    #[test]
    fn reflog_amends_fold_after_a_rebase_ends_without_a_reflog_entry() {
        use crate::app::App;

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        for message in ["base", "edited"] {
            git(&["commit", "--allow-empty", "-qm", message]);
        }
        git(&[
            "-c",
            "sequence.editor=sed -i.bak s/^pick/edit/",
            "rebase",
            "-qi",
            "HEAD~1",
        ]);
        for message in ["edit during the rebase", "second edit during the rebase"] {
            git(&["commit", "--amend", "--allow-empty", "-qm", message]);
        }
        // Amendments while Git still has the rebase in progress stay expanded.
        let rebasing = App::new(load_reflog(&[]).unwrap());
        assert_eq!(rebasing.log_folds.marker(0), None);
        assert!(rebasing.log_folds.visible(1));

        // --quit ends the rebase without recording anything.
        git(&["rebase", "--quit"]);
        git(&["commit", "--allow-empty", "-qm", "after the rebase"]);
        for message in ["amended", "amended again"] {
            git(&["commit", "--amend", "--allow-empty", "-qm", message]);
        }
        let app = App::new(load_reflog(&[]).unwrap());
        assert!(app.commits[0]
            .reflog()
            .unwrap()
            .action
            .ends_with("amended again"));
        assert_eq!(app.log_folds.marker(0), Some("▶"));
        assert_eq!(app.log_folds.label(0), " · 2 earlier versions");
        assert!(!app.log_folds.visible(1));
        assert!(!app.log_folds.visible(2));
        assert!(app.log_folds.visible(3));
    }

    #[test]
    fn reflog_amends_fold_while_git_am_is_stopped() {
        use crate::app::App;

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("file", "base\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        fs::write("file", "patched\n").unwrap();
        git(&["commit", "-qam", "patch"]);
        let patch = git(&["format-patch", "-1", "--stdout"]) + "\n";
        git(&["reset", "-q", "--hard", "HEAD~1"]);
        fs::write("file", "conflicting\n").unwrap();
        git(&["commit", "-qam", "original"]);
        for message in ["amended", "amended again"] {
            git(&["commit", "--amend", "-qm", message]);
        }
        // `git am` keeps its state in rebase-apply, like some rebases.
        fs::write("patch.mbox", patch).unwrap();
        fail(
            git_command(&["am", "patch.mbox"])
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com"),
        );
        assert!(Path::new(&git(&["rev-parse", "--git-path", "rebase-apply"])).exists());

        let app = App::new(load_reflog(&[]).unwrap());
        assert_eq!(app.log_folds.marker(0), Some("▶"));
        assert_eq!(app.log_folds.label(0), " · 2 earlier versions");
        assert!(!app.log_folds.visible(1));
        assert!(!app.log_folds.visible(2));
        assert!(app.log_folds.visible(3));
    }

    #[test]
    fn reflog_amends_fold_beside_a_rebase_apply_without_a_rebase_marker() {
        use crate::app::App;

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["commit", "--allow-empty", "-qm", "original"]);
        for message in ["amended", "amended again"] {
            git(&["commit", "--amend", "--allow-empty", "-qm", message]);
        }
        // A leftover state directory, as from older `git am` versions,
        // without the `rebasing` marker that rebases write.
        fs::create_dir(git(&["rev-parse", "--git-path", "rebase-apply"])).unwrap();

        let app = App::new(load_reflog(&[]).unwrap());
        assert_eq!(app.log_folds.marker(0), Some("▶"));
        assert_eq!(app.log_folds.label(0), " · 2 earlier versions");
    }

    #[test]
    fn reflog_initial_selection_follows_a_folded_visit_to_its_header() {
        use crate::app::{App, Mode};

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        git(&["commit", "--allow-empty", "-qm", "base"]);
        git(&["reset", "HEAD"]);

        let mut app = App::new(load_reflog(&[]).unwrap());
        assert!(!app.log_folds.visible(0));
        assert_eq!(app.selected, 1);
        assert!(app.log_folds.visible(app.selected));
        app.switch_mode();
        assert_eq!(app.mode, Mode::Show);
    }

    #[test]
    fn reflog_no_op_resets_fold_visits_around_an_amend_operation() {
        use crate::app::{App, LogAction};

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        git(&["commit", "--allow-empty", "-qm", "base"]);
        git(&["commit", "--allow-empty", "-qm", "original"]);
        git(&["commit", "--allow-empty", "--amend", "-qm", "amended"]);
        git(&["reset", "HEAD"]);
        git(&["reset", "HEAD"]);
        let mut app = App::new(load_reflog(&[]).unwrap());
        assert_eq!(app.commits.len(), 5);
        assert_eq!(app.commits[0].hash, app.commits[2].hash);
        assert_eq!(
            app.log_folds.label(2),
            " · 1 earlier version · 2 later visits"
        );
        assert!([0, 1, 3].into_iter().all(|row| !app.log_folds.visible(row)));
        assert_eq!(app.log_folds.shown_or_containing(3), 2);
        assert_eq!(
            crate::ansi::plain(&app.log_folds.display_graph(2, &app.commits[2])[0]),
            "▲ "
        );
        app.apply_log_action(LogAction::Fold);
        assert!(app.log_folds.visible(1));
        assert!(app.log_folds.visible(2));
        assert!(!app.log_folds.visible(3));
        assert_eq!(
            app.log_folds.label(2),
            " · 1 earlier version · 2 later visits"
        );
        app.search = Some("original".into());
        app.next_match(false);
        assert_eq!(app.selected, 3);
        assert!((0..5).all(|row| app.log_folds.visible(row)));
        app.apply_log_action(LogAction::Fold);
        assert_eq!(app.selected, 2);
        assert!(!app.log_folds.visible(3));
        app.selected = 2;
        assert_eq!(app.log_folds.marker(2), Some("▲"));
        app.apply_log_action(LogAction::Fold);
        assert_eq!(app.log_folds.marker(2), Some("↕"));
        app.apply_log_action(LogAction::Fold);
        assert!([0, 1, 3].into_iter().all(|row| !app.log_folds.visible(row)));
        assert_eq!(app.log_folds.shown_or_containing(3), 2);
    }

    #[test]
    fn reflog_rejects_multiline_dates_and_malformed_records() {
        assert!(parse_reflog(
            "hash\0short\0HEAD@{2020\n01}\0reset\0subject\0Actor\0\0author@example.com\0\0",
            false
        )
        .is_err());
        assert!(parse_reflog("hash\0short\0", false).is_err());
    }

    #[test]
    fn reflog_dates_may_contain_selector_syntax() {
        // Ref names cannot contain "@{", but custom date formats can.
        let entries = parse_reflog(
            "hash\0short\0HEAD@{01@{x}\0reset: moving\0subject\0Actor\0\0author@example.com\0\0\
             hash\0short\0HEAD@{02@{x}\0reset: moving\0subject\0Actor\0\0author@example.com\0\0",
            false,
        )
        .unwrap();
        for (entry, date) in entries.iter().zip(["01@{x", "02@{x"]) {
            let event = entry.reflog().unwrap();
            assert_eq!(event.reference, "HEAD");
            assert_eq!(event.updated_at, date);
            assert!(!event.show_reference);
        }
    }

    #[test]
    fn reflog_folding_an_entry_without_a_fold_keeps_the_status() {
        use crate::app::{App, LogAction};

        let mut app = App::new(
            parse_reflog(
                "hash\0short\0HEAD@{1}\0checkout: moving\0subject\0Actor\0\0author@example.com\0\0",
                false,
            )
            .unwrap(),
        );
        app.status = Some("Not found: missing".into());
        app.apply_log_action(LogAction::Fold);
        assert_eq!(app.status.as_deref(), Some("Not found: missing"));
    }

    #[test]
    fn merge_folds_keep_history_reached_through_filtered_out_parents() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let tree = git(&["mktree"]);
        let commit = |name: &str, parents: &[&str]| {
            let mut args = vec!["commit-tree", &tree, "-m", name];
            for parent in parents {
                args.extend(["-p", parent]);
            }
            git(&args)
        };
        let base = commit("keep base", &[]);
        let main = commit("keep main", &[&base]);
        let side = commit("keep shared side", &[&base]);
        let tip = commit("keep merged tip", &[&side]);
        let merge = commit("keep merge", &[&main, &tip]);
        let omitted = commit("omitted parent", &[&side]);
        let omitted_tip = commit("omitted tip", &[&omitted]);
        let extra = commit("keep extra", &[&omitted_tip]);
        git(&["update-ref", "refs/heads/main", &merge]);
        git(&["update-ref", "refs/heads/extra", &extra]);
        git(&["symbolic-ref", "HEAD", "refs/heads/main"]);

        let commits = load_log(&["--all".into(), "--grep=keep".into()]).unwrap();
        let index = |hash: &str| commits.iter().position(|c| c.hash == hash).unwrap();
        assert!(!commits
            .iter()
            .any(|c| c.hash == omitted || c.hash == omitted_tip));
        // The visible extra branch reaches side through two omitted rows.
        // Only tip belongs exclusively to the folded merge's visible history.
        for mode in ["single", "all", "startup"] {
            let mut folds = crate::log_folds::LogFolds::default();
            folds.start_collapsed = mode == "startup";
            // Startup folding waits for the omitted history.
            let _ = folds.refresh(&commits);
            folds.settle(&commits).unwrap().unwrap();
            match mode {
                "single" => folds.toggle(index(&merge), &commits).unwrap(),
                "all" => {
                    folds.toggle_all(index(&merge), &commits).unwrap();
                }
                _ => {}
            }
            assert!(folds.visible(index(&extra)), "{mode}");
            assert!(
                folds.visible(index(&side)),
                "{mode}: side is reachable from extra"
            );
            assert!(folds.visible(index(&base)), "{mode}");
            assert!(!folds.visible(index(&tip)), "{mode}");
            assert_eq!(folds.label(index(&merge)), " · 1 merged commit", "{mode}");
        }
    }

    #[test]
    fn filtered_out_side_parent_folds_only_on_request() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let tree = git(&["mktree"]);
        let commit = |name: &str, parents: &[&str]| {
            let mut args = vec!["commit-tree", &tree, "-m", name];
            for parent in parents {
                args.extend(["-p", parent]);
            }
            git(&args)
        };
        let base = commit("base", &[]);
        let main = commit("main", &[&base]);
        let side = commit("keep side", &[&base]);
        let tip = commit("omitted tip", &[&side]);
        let merge = commit("keep merge", &[&main, &tip]);
        git(&["update-ref", "refs/heads/main", &merge]);
        git(&["symbolic-ref", "HEAD", "refs/heads/main"]);

        // First-parent walks genuinely have no side history to disclose.
        let first_parent = load_log(&["--first-parent".into()]).unwrap();
        let mut folds = crate::log_folds::LogFolds::default();
        folds.refresh(&first_parent).unwrap();
        assert_eq!(folds.marker(0), None);

        let commits = load_log(&["--grep=keep".into()]).unwrap();
        assert_eq!(
            commits.iter().map(|c| &c.hash).collect::<Vec<_>>(),
            [&merge, &side]
        );
        // Resolving a filtered-out side parent could walk the whole history,
        // so no fold is offered, but z still finds the loaded side commit.
        folds.refresh(&commits).unwrap();
        assert_eq!(folds.marker(0), None);
        // The Log stays responsive while z waits for that history.
        folds.toggle(0, &commits).unwrap();
        assert!(folds.reading());
        assert!(folds.visible(1));
        folds.settle(&commits).unwrap().unwrap();
        assert!(!folds.visible(1));
        assert_eq!(folds.label(0), " · 1 merged commit");
        folds.toggle(0, &commits).unwrap();
        folds.refresh(&commits).unwrap();
        assert!(folds.visible(1));
        assert_eq!(folds.marker(0), Some("▼"));
    }

    #[test]
    fn refresh_keeps_merge_folds_when_the_selected_commit_disappears() {
        use crate::app::App;
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        // Commit dates fix the order of rows Git may otherwise tie.
        let git_at = |args: &[&str], date: &str| {
            trimmed(succeed(
                git_command(args)
                    .env("GIT_AUTHOR_DATE", date)
                    .env("GIT_COMMITTER_DATE", date),
            ))
        };
        let git = |args: &[&str]| git_at(args, "1700000000 +0000");
        git(&["init", "-q"]);
        let tree = git(&["mktree"]);
        let commit = |name: &str, parents: &[&str], time: u32| {
            let mut args = vec!["commit-tree", &tree, "-m", name];
            for parent in parents {
                args.extend(["-p", parent]);
            }
            git_at(&args, &format!("{} +0000", 1_700_000_000 + time))
        };
        let base = commit("base", &[], 1);
        let side = commit("side", &[&base], 2);
        let main = commit("main", &[&base], 3);
        let tip = commit("tip", &[&side], 4);
        let merge = commit("merge", &[&main, &tip], 6);
        // A branch that continued the topic from before its merged tip.
        let extra = commit("extra", &[&side], 5);
        git(&["update-ref", "refs/heads/main", &merge]);
        git(&["update-ref", "refs/heads/extra", &extra]);
        git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
        let commits = load_log(&["--all".into()]).unwrap();
        let order: Vec<_> = commits.iter().map(|c| c.hash.as_str()).collect();
        assert_eq!(order, [&merge, &tip, &main, &extra, &side, &base]);
        let mut app = App::new(commits.clone());
        app.apply_log_action(LogAction::Fold);
        assert!(app.status.is_none(), "{:?}", app.status);
        app.selected = 3;

        // Deleting the selected branch leaves its row to the side commit
        // it kept visible, which the fold now hides.
        let mut refreshed = commits;
        refreshed.retain(|c| c.hash != extra);
        app.replace_commits(refreshed);
        let index = |hash: &str| app.commits.iter().position(|c| c.hash == hash).unwrap();
        assert_eq!(app.log_folds.marker(0), Some("▶"));
        assert!(!app.log_folds.visible(index(&tip)));
        assert!(!app.log_folds.visible(index(&side)));
        assert!(app.log_folds.visible(app.selected));
        assert_eq!(app.selected, index(&base));
    }

    #[test]
    fn watch_merge_folds_refresh_members_after_deepening() {
        use crate::app::App;
        let directory = TestDirectory::new();
        let source = directory.path().join("source");
        let clone = directory.path().join("clone");
        fs::create_dir(&source).unwrap();
        let git = |dir: &Path, args: &[&str]| trimmed(succeed(git_command(args).current_dir(dir)));
        git(&source, &["init", "-q"]);
        let tree = git(&source, &["mktree"]);
        let commit = |name: &str, parents: &[&str]| {
            let mut args = vec!["commit-tree", &tree, "-m", name];
            for parent in parents {
                args.extend(["-p", parent]);
            }
            git(&source, &args)
        };
        let base = commit("base", &[]);
        let main = commit("main", &[&base]);
        let older = commit("older side", &[&base]);
        let side = commit("side tip", &[&older]);
        let merge = commit("first merge", &[&main, &side]);
        let second_side = commit("second side", &[&merge]);
        let second_merge = commit("second merge", &[&merge, &second_side]);
        git(&source, &["update-ref", "refs/heads/main", &second_merge]);
        git(&source, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git(
            directory.path(),
            &[
                "clone",
                "-q",
                "--depth=3",
                &format!("file://{}", source.display()),
                clone.to_str().unwrap(),
            ],
        );
        let _cwd = CurrentDirGuard::enter(&clone);
        let initial = load_watch_log().unwrap();
        assert!(!initial.iter().any(|c| c.hash == older));
        let mut apps: Vec<_> = [false, true]
            .into_iter()
            .map(|start_collapsed| {
                let mut app = App::new(initial.clone());
                app.log_folds.start_collapsed = start_collapsed;
                app.log_folds.refresh(&app.commits).unwrap();
                if !start_collapsed {
                    app.apply_log_action(LogAction::FoldAll);
                }
                // An explicit expansion must survive cache invalidation too.
                app.selected = app
                    .commits
                    .iter()
                    .position(|c| c.hash == second_merge)
                    .unwrap();
                app.apply_log_action(LogAction::Fold);
                app.top();
                app
            })
            .collect();
        git(&clone, &["fetch", "-q", "--unshallow"]);
        for app in &mut apps {
            app.replace_commits(load_watch_log().unwrap());
            let index = |hash: &str| app.commits.iter().position(|c| c.hash == hash).unwrap();
            let merge_index = index(&merge);
            assert_eq!(app.log_folds.marker(merge_index), Some("▶"));
            assert!(
                !app.log_folds.visible(index(&older)),
                "deepened side history must remain folded"
            );
            assert_eq!(app.log_folds.label(merge_index), " · 2 merged commits");
            assert!(app.log_folds.visible(index(&second_side)));
            assert_eq!(app.log_folds.marker(index(&second_merge)), Some("▼"));
            app.selected = merge_index;
            app.apply_log_action(LogAction::Fold);
            app.apply_log_action(LogAction::Fold);
            let older_index = app.commits.iter().position(|c| c.hash == older).unwrap();
            assert!(!app.log_folds.visible(older_index));
        }
    }

    #[test]
    fn merge_folding_preserves_topology_navigation_search_and_refresh() {
        use crate::{
            app::{App, Mode},
            input, ui,
        };
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use ratatui::{backend::TestBackend, Terminal};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let tree = git(&["mktree"]);
        let commit = |name: &str, parents: &[&str]| {
            let mut args = vec!["commit-tree", &tree, "-m", name];
            for parent in parents {
                args.extend(["-p", parent]);
            }
            git(&args)
        };
        let base = commit("base", &[]);
        let main = commit("mainline", &[&base]);
        let feature = commit("feature start", &[&base]);
        let inner = commit("needle inner change", &[&feature]);
        let nested = commit("nested merge", &[&feature, &inner]);
        let tip = commit("feature tip", &[&nested]);
        let merge = commit("outer merge", &[&main, &tip]);
        let x = commit("octopus X", &[&main]);
        let y = commit("octopus Y", &[&main]);
        let octopus = commit("octopus merge", &[&merge, &x, &y]);
        let unrelated = commit("unrelated branch", &[&base]);
        git(&["update-ref", "refs/heads/main", &octopus]);
        git(&["update-ref", "refs/heads/unrelated", &unrelated]);
        git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
        // Git's own account of what a merge brought in.
        let merged_commits = |merge: &str| -> HashSet<String> {
            git(&["rev-list", &format!("{merge}^@"), &format!("^{merge}^1")])
                .lines()
                .map(str::to_owned)
                .collect()
        };
        assert_eq!(
            merged_commits(&merge),
            [&feature, &inner, &nested, &tip]
                .into_iter()
                .cloned()
                .collect()
        );
        assert_eq!(
            merged_commits(&octopus),
            [&x, &y].into_iter().cloned().collect()
        );
        let commits = load_log(&["--all".into()]).unwrap();
        let index = |hash: &str| commits.iter().position(|c| c.hash == hash).unwrap();
        let mut app = App::new(commits.clone());
        let key = |app: &mut App, code| {
            input::handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), app)
        };
        assert!((0..commits.len()).all(|i| app.log_folds.visible(i)));
        app.selected = index(&merge);
        key(&mut app, KeyCode::Char('z'));
        for hash in [&feature, &inner, &nested, &tip] {
            assert!(!app.log_folds.visible(index(hash)));
        }
        for hash in [&base, &main, &unrelated, &x, &y, &octopus] {
            assert!(app.log_folds.visible(index(hash)));
        }
        assert_eq!(app.log_folds.label(index(&merge)), " · 4 merged commits");
        let mut terminal = Terminal::new(TestBackend::new(140, 24)).unwrap();
        terminal.draw(|f| ui::draw(f, &mut app)).unwrap();
        let screen = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();
        assert!(terminal.backend().buffer().content.chunks(140).any(|row| {
            let row = row.iter().map(|c| c.symbol()).collect::<String>();
            row.contains('▶') && row.contains(&commits[index(&merge)].short_hash)
        }));
        assert!(screen.contains("outer merge · 4 merged commits"));
        assert!(!screen.contains("needle inner change"));
        assert!(app
            .visible_log_rows
            .iter()
            .flatten()
            .all(|&i| app.log_folds.visible(i)));
        let next = (app.selected + 1..commits.len())
            .find(|&i| app.log_folds.visible(i))
            .unwrap();
        key(&mut app, KeyCode::Down);
        assert_eq!(app.selected, next);
        app.selected = index(&merge);
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.mode, Mode::Show);
        assert!(app.show_text.contains("outer merge"));
        input::handle(
            Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT)),
            &mut app,
        );
        assert_eq!(app.selected, next);
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.mode, Mode::Log);

        // Start folded, then retain explicit expansion and nested folds on refresh.
        let mut app = App::new(commits.clone());
        app.log_folds.start_collapsed = true;
        app.log_folds.refresh(&app.commits).unwrap();
        app.selected = index(&merge);
        key(&mut app, KeyCode::Char('z'));
        assert!(app.log_folds.visible(index(&nested)));
        assert!(!app.log_folds.visible(index(&inner)));
        app.replace_commits(commits.clone());
        assert!(app.log_folds.visible(index(&nested)));
        assert!(!app.log_folds.visible(index(&inner)));
        key(&mut app, KeyCode::Char('z')); // close outer again
        app.search = Some("needle".into());
        app.next_match(false);
        assert_eq!(app.selected, index(&inner));
        assert!(app.log_folds.visible(app.selected));
        assert!(app.log_folds.visible(index(&nested)));
        assert!(!app.log_folds.visible(index(&x))); // independent fold stays closed
        app.replace_commits(commits.clone());
        assert_eq!(app.selected, index(&inner));
        assert!(app.log_folds.visible(app.selected));

        // The global shortcut collapses mixed/nested folds and selects the
        // containing visible merge, then expands every fold on the next press.
        key(&mut app, KeyCode::Char('Z'));
        assert_eq!(app.selected, index(&merge));
        for hash in [&inner, &nested, &feature, &tip, &x, &y] {
            assert!(!app.log_folds.visible(index(hash)));
        }
        app.replace_commits(commits.clone());
        assert_eq!(app.selected, index(&merge));
        assert!(!app.log_folds.visible(index(&inner)));
        key(&mut app, KeyCode::Char('Z'));
        assert!((0..commits.len()).all(|i| app.log_folds.visible(i)));
        let subject = app.log_format.text(&commits[index(&merge)]);
        key(&mut app, KeyCode::Char('s'));
        assert!(!app
            .log_format
            .text(&commits[index(&merge)])
            .contains("outer merge"));
        key(&mut app, KeyCode::Char('s'));
        assert_eq!(app.log_format.text(&commits[index(&merge)]), subject);

        // A wholly folded main branch is a single lane, not the original graph
        // with dangling branch connectors left behind.
        let mut app = App::new(load_log(&["main".into()]).unwrap());
        app.log_folds.start_collapsed = true;
        app.log_folds.refresh(&app.commits).unwrap();
        let visible: Vec<_> = app
            .commits
            .iter()
            .enumerate()
            .filter(|(i, _)| app.log_folds.visible(*i))
            .collect();
        assert_eq!(
            visible
                .iter()
                .map(|(_, c)| c.hash.as_str())
                .collect::<Vec<_>>(),
            [&octopus, &merge, &main, &base]
        );
        assert!(visible.iter().all(
            |(i, c)| matches!(&*app.log_folds.graph(*i, c), [row] if row == "* " || row == ". " || row == "@ ")
        ));

        // Limited history may omit the first parent. What is folded still
        // comes from Git's complete ancestry, and never loads rows outside
        // the filter.
        for args in [
            vec![merge.clone(), "-3".into()],
            vec!["--all".into(), "--grep=outer\\|feature".into()],
        ] {
            let filtered = load_log(&args).unwrap();
            let mut app = App::new(filtered.clone());
            app.selected = filtered.iter().position(|c| c.hash == merge).unwrap();
            app.apply_log_action(LogAction::Fold);
            app.settle_log();
            for (i, c) in app.commits.iter().enumerate() {
                assert_eq!(
                    app.log_folds.visible(i),
                    !merged_commits(&merge).contains(&c.hash)
                );
            }
            app.apply_log_action(LogAction::Fold);
            assert_eq!(app.commits.len(), filtered.len());
            assert!((0..filtered.len()).all(|i| app.log_folds.visible(i)));
        }
        let mut app = App::new(load_log(&["--first-parent".into(), "main".into()]).unwrap());
        app.apply_log_action(LogAction::Fold);
        assert!(app.status.as_ref().unwrap().contains("No merged commits"));
        assert!((0..app.commits.len()).all(|i| app.log_folds.visible(i)));

        // Filtered-out intermediate parents must still connect to visible bases.
        let mut app = App::new(
            load_log(&[
                "--all".into(),
                "--grep=outer\\|feature\\|base\\|unrelated".into(),
            ])
            .unwrap(),
        );
        app.selected = app.commits.iter().position(|c| c.hash == merge).unwrap();
        assert!(!app.commits.iter().any(|c| c.hash == main));
        app.apply_log_action(LogAction::Fold);
        app.settle_log();
        assert!(app.status.is_none(), "{:?}", app.status);
        let base_index = app.commits.iter().position(|c| c.hash == base).unwrap();
        // The merge's lane runs through omitted main into base, which the
        // unrelated branch joins.
        let graph: Vec<String> = app
            .log_folds
            .graph(base_index, &app.commits[base_index])
            .iter()
            .map(|row| {
                crate::ansi::parse_line(row)
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect();
        assert_eq!(graph, ["|/ ", "@ "]);

        // Actual watch updates introduce folded merges without moving selection
        // away from the Working tree or overriding an explicitly expanded merge.
        let mut app = App::new(load_watch_log().unwrap());
        app.watch = true;
        app.log_folds.start_collapsed = true;
        app.log_folds.refresh(&app.commits).unwrap();
        app.selected = app.commits.iter().position(|c| c.hash == merge).unwrap();
        app.apply_log_action(LogAction::Fold);
        app.top();
        let newest_side = commit("new side", &[&octopus]);
        let newest_merge = commit("new merge", &[&octopus, &newest_side]);
        git(&["update-ref", "refs/heads/main", &newest_merge]);
        app.replace_commits(load_watch_log().unwrap());
        assert_eq!(app.commits[app.selected].kind, CommitKind::WorkingTree);
        let side_index = app
            .commits
            .iter()
            .position(|c| c.hash == newest_side)
            .unwrap();
        assert!(!app.log_folds.visible(side_index));
        assert!(app
            .log_folds
            .visible(app.commits.iter().position(|c| c.hash == feature).unwrap()));
        app.bottom();
        assert_eq!(app.commits[app.selected].hash, base);
        app.move_by(-2, 100);
        assert_eq!(app.commits[app.selected].kind, CommitKind::WorkingTree);
        app.move_by(2, 100);
        assert_eq!(app.commits[app.selected].hash, base);
        app.search = Some("new side".into());
        app.next_match(true);
        assert_eq!(app.commits[app.selected].hash, newest_side);
        assert!(app.log_folds.visible(app.selected));
    }

    #[test]
    fn patch_paths_ignore_disabled_git_quoting() {
        let results = {
            let directory = TestDirectory::new();
            let _guard = CurrentDirGuard::enter(directory.path());
            let git = |args: &[&str]| succeed(&mut git_command(args)).stdout;
            git(&["init", "-q"]);
            git(&["config", "user.name", "Test"]);
            git(&["config", "user.email", "test@example.com"]);
            git(&["config", "commit.gpgsign", "false"]);
            git(&["config", "core.quotePath", "false"]);
            git(&["commit", "--allow-empty", "-qm", "base"]);
            // Build the index directly: these names need not be supported by
            // the host filesystem (notably on macOS).
            let blob = pipe_through_bytes(
                &mut git_command(&["hash-object", "-w", "--stdin"]),
                b"contents\n",
            )
            .unwrap();
            let oid = String::from_utf8(blob).unwrap();
            let mut index = Vec::new();
            for path in [b"deps-\xfe.txt", b"deps-\xff.txt"] {
                index.extend_from_slice(format!("100644 {}\t", oid.trim()).as_bytes());
                index.extend_from_slice(path);
                index.push(0);
            }
            pipe_through_bytes(
                &mut git_command(&["update-index", "-z", "--index-info"]),
                &index,
            )
            .unwrap();
            let staged = load_diff_app(&["--cached".into(), "--stat".into()]).unwrap();
            git(&["commit", "-qm", "raw names"]);
            let mut results = Vec::new();
            for mut app in [
                staged,
                load_show_app(&["--stat".into()]).unwrap(),
                load_diff_app(&["HEAD~..HEAD".into(), "--stat".into()]).unwrap(),
                load_diff_app(&["--stat".into()]).unwrap(),
            ] {
                let paths: Vec<_> = crate::diff::file_sections(&app.show_text)
                    .into_iter()
                    .map(|file| file.path_bytes)
                    .collect();
                app.show_cursor = app.show_rows.iter().position(|row| row.summary).unwrap();
                app.toggle_show_file();
                let expanded = app
                    .show_rows
                    .iter()
                    .filter(|row| row.summary && !row.folded)
                    .count();
                results.push((paths, Some(expanded)));
            }
            let (_, patch) = show_submodule(
                Some(&Repository::checked_out(directory.path().to_owned())),
                ".",
                "HEAD~",
                "HEAD",
            )
            .unwrap();
            results.push((
                crate::diff::file_sections(&patch)
                    .into_iter()
                    .map(|file| file.path_bytes)
                    .collect(),
                None,
            ));
            results
        };
        for (paths, expanded) in results {
            assert_eq!(
                paths,
                [b"deps-\xfe.txt".to_vec(), b"deps-\xff.txt".to_vec()]
            );
            if let Some(expanded) = expanded {
                assert_eq!(expanded, 1, "only the selected summary should expand");
            }
        }
    }

    #[test]
    fn watch_summary_honors_the_starting_repository_environment() {
        watch_summary_with_repository_environment(
            "watch_summary_honors_the_starting_repository_environment",
            false,
        );
    }

    #[test]
    fn watch_summary_honors_a_relative_repository_environment() {
        watch_summary_with_repository_environment(
            "watch_summary_honors_a_relative_repository_environment",
            true,
        );
    }

    /// Runs `test` in a dotfiles-style repository selected by GIT_DIR,
    /// GIT_WORK_TREE and GIT_INDEX_FILE, relative to a work tree subdirectory
    /// if `relative`.
    fn watch_summary_with_repository_environment(test: &str, relative: bool) {
        // GIT_DIR would redirect Git in concurrently running tests, so set it
        // only for a child process running just this test.
        const CHILD: &str = "GLOG_TEST_REPOSITORY_ENV_CHILD";
        if env::var_os(CHILD).is_some() {
            let log = load_watch_log().unwrap();
            assert_eq!(log[0].subject, "Working tree · 2 changed files");
            assert_eq!(log.len(), 2);
            return;
        }
        let directory = TestDirectory::new();
        let git_dir = directory.path().join("dotfiles.git");
        let work_tree = directory.path().join("home");
        let index = directory.path().join("index");
        fs::create_dir(&work_tree).unwrap();
        let git = |index_file: Option<&Path>, args: &[&str]| {
            let mut command = git_command(&["--git-dir"]);
            // This test does not hold CURRENT_DIR_LOCK, so the inherited working
            // directory may belong to another test and be deleted mid-command.
            command
                .current_dir(directory.path())
                .arg(&git_dir)
                .arg("--work-tree")
                .arg(&work_tree)
                .args(args);
            if let Some(index_file) = index_file {
                command.env("GIT_INDEX_FILE", index_file);
            }
            succeed(&mut command);
        };
        git(None, &["init", "-q"]);
        git(None, &["config", "user.name", "Test"]);
        git(None, &["config", "user.email", "test@example.com"]);
        git(None, &["config", "commit.gpgsign", "false"]);
        fs::write(work_tree.join(".profile"), "base\n").unwrap();
        git(None, &["add", ".profile"]);
        git(None, &["commit", "-qm", "base"]);
        fs::write(work_tree.join(".profile"), "edited\n").unwrap();
        // Only the alternate index tracks this file; in the default one it
        // would count as untracked.
        fs::write(work_tree.join(".extra"), "extra\n").unwrap();
        fs::copy(git_dir.join("index"), &index).unwrap();
        git(Some(&index), &["add", ".extra"]);
        let mut child = Command::new(env::current_exe().unwrap());
        child
            .args(["--exact", &format!("git::tests::{test}")])
            .env(CHILD, "1");
        if relative {
            let subdirectory = work_tree.join("sub");
            fs::create_dir(&subdirectory).unwrap();
            child
                .current_dir(subdirectory)
                .env("GIT_DIR", "../../dotfiles.git")
                .env("GIT_WORK_TREE", "..")
                .env("GIT_INDEX_FILE", "../../index");
        } else {
            child
                .current_dir(&work_tree)
                .env("GIT_DIR", &git_dir)
                .env("GIT_WORK_TREE", &work_tree)
                .env("GIT_INDEX_FILE", &index);
        }
        let output = child.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains("1 passed"), "{stdout}");
    }

    mod graph_regressions {
        use super::*;

        #[test]
        fn unicode_graph_follows_first_parents_of_a_grep_omitted_merge() {
            let history = History::new();
            let tree = git(&["mktree"]);
            let tip = git(&["commit-tree", &tree, "-p", &history.merge, "-m", "tip"]);
            let commits = load_log(&["--grep=merge".into(), "--invert-grep".into(), tip]).unwrap();
            assert_eq!(commits.len(), 4);
            assert!(commits.iter().all(|c| c.hash != history.merge));

            let mut folds = crate::log_folds::LogFolds::default();
            folds.refresh(&commits).unwrap();
            folds.settle(&commits);
            let drawing = |folds: &crate::log_folds::LogFolds| {
                commits
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        folds
                            .display_graph(i, c)
                            .iter()
                            .map(|row| crate::ansi::plain(row))
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>()
            };
            // As Git does for filtered history, follow the omitted merge's
            // first parent only. Following every parent of omitted merges
            // made filtered logs of long histories hundreds of lanes wide.
            let expected = vec![
                vec!["● ".to_owned()],
                vec!["│ ● ".to_owned()],
                vec!["● │ ".to_owned()],
                vec!["├─╯ ".to_owned(), "● ".to_owned()],
            ];
            assert_eq!(drawing(&folds), expected);
            // View filters redraw the graph after loading omitted ancestry.
            folds.toggle_type(Some("nonexistent"), &commits).unwrap();
            assert_eq!(folds.hidden_count(), 0);
            assert_eq!(drawing(&folds), expected);
            folds.toggle_type(None, &commits).unwrap();
            assert_eq!(drawing(&folds), expected);
        }

        fn assert_comparison_markers(option: &str, expected: &[(String, char)]) {
            let commits = load_log(&[option.into(), "left...right".into()]).unwrap();
            let mut folds = crate::log_folds::LogFolds::default();
            folds.refresh(&commits).unwrap();
            for ascii in [false, true] {
                folds.ascii_graph = ascii;
                for filtered in [false, true] {
                    if filtered {
                        // Redraw without hiding any of the comparison commits.
                        folds.toggle_type(Some("nonexistent"), &commits).unwrap();
                    }
                    for (hash, marker) in expected {
                        let index = commits.iter().position(|c| &c.hash == hash).unwrap();
                        let node = crate::ansi::plain(
                            folds.display_graph(index, &commits[index]).last().unwrap(),
                        );
                        let marker = if !ascii && *marker == '*' {
                            '●'
                        } else {
                            *marker
                        };
                        assert!(
                            node.contains(marker),
                            "{option}, ascii={ascii}, filtered={filtered}: expected {marker} in {node:?}"
                        );
                    }
                    if filtered {
                        folds.toggle_type(None, &commits).unwrap();
                    }
                }
            }
        }

        #[test]
        fn comparison_graphs_preserve_left_and_right_markers() {
            let history = History::new();
            git(&["update-ref", "refs/heads/left", &history.merge]);
            // Give the right side an independent commit with the same parent.
            let tree = git(&["mktree"]);
            let right = git(&["commit-tree", &tree, "-p", &history.base, "-m", "right"]);
            git(&["update-ref", "refs/heads/right", &right]);
            assert_comparison_markers(
                "--left-right",
                &[(history.merge.clone(), '<'), (right, '>')],
            );
        }

        #[test]
        fn comparison_graphs_preserve_patch_equivalence_markers() {
            let history = History::new();
            std::fs::write("file", "shared patch\n").unwrap();
            git(&["add", "file"]);
            let shared = git(&["write-tree"]);
            let left = git(&["commit-tree", &shared, "-p", &history.base, "-m", "left"]);
            let right = git(&["commit-tree", &shared, "-p", &history.base, "-m", "right"]);
            std::fs::write("file", "unique patch\n").unwrap();
            git(&["add", "file"]);
            let unique = git(&["write-tree"]);
            let tip = git(&["commit-tree", &unique, "-p", &left, "-m", "tip"]);
            git(&["update-ref", "refs/heads/left", &tip]);
            git(&["update-ref", "refs/heads/right", &right]);
            assert_comparison_markers("--cherry-mark", &[(left, '='), (right, '='), (tip, '*')]);
        }

        struct History {
            // Restore the working directory before deleting the fixture.
            _cwd: CurrentDirGuard,
            _directory: TestDirectory,
            base: String,
            merge: String,
            side: String,
        }

        impl History {
            fn new() -> Self {
                let directory = TestDirectory::new();
                let cwd = CurrentDirGuard::enter(directory.path());
                git(&["init", "-q"]);
                let commit = |name: &str, parents: &[&str]| {
                    // These tests distinguish boundary markers from ordinary
                    // commits, so each ordinary commit must change its tree.
                    fs::write("node", name).unwrap();
                    git(&["add", "node"]);
                    let tree = git(&["write-tree"]);
                    let mut args = vec!["commit-tree", &tree, "-m", name];
                    for parent in parents {
                        args.extend(["-p", parent]);
                    }
                    git(&args)
                };
                let base = commit("base", &[]);
                let main = commit("main", &[&base]);
                let side = commit("side", &[&base]);
                let merge = commit("merge", &[&main, &side]);
                git(&["update-ref", "refs/heads/main", &merge]);
                git(&["update-ref", "refs/heads/side", &side]);
                git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
                Self {
                    _cwd: cwd,
                    _directory: directory,
                    base,
                    merge,
                    side,
                }
            }
        }

        #[test]
        fn unicode_graph_keeps_first_parent_histories_independent() {
            let history = History::new();
            let commits = load_log(&["--first-parent".into(), "--all".into()]).unwrap();
            let mut folds = crate::log_folds::LogFolds::default();
            folds.refresh(&commits).unwrap();
            let merge = commits
                .iter()
                .position(|c| c.hash == history.merge)
                .unwrap();
            let side = commits.iter().position(|c| c.hash == history.side).unwrap();
            // Keep the merge's identity for the existing merge filter.
            assert_eq!(commits[merge].parents.len(), 2);
            let drawing: String = commits
                .iter()
                .enumerate()
                .take(side + 1)
                .flat_map(|(i, c)| folds.display_graph(i, c).into_owned())
                .map(|row| crate::ansi::plain(&row))
                .collect();
            assert!(
                !drawing.contains(['╱', '╲', '├', '┤', '╭', '╮', '╰', '╯', '─']),
                "{drawing}"
            );
            assert_eq!(folds.marker(merge), None);
            folds.toggle_merges(&commits).unwrap();
            assert!(!folds.visible(merge));
            assert!(folds.visible(side));
        }

        #[test]
        fn unicode_graph_distinguishes_excluded_boundary_commits() {
            let history = History::new();
            let commits = load_log(&[
                "--boundary".into(),
                format!("{}..{}", history.base, history.merge),
            ])
            .unwrap();
            let mut folds = crate::log_folds::LogFolds::default();
            folds.refresh(&commits).unwrap();
            let base = commits.iter().position(|c| c.hash == history.base).unwrap();
            assert!(crate::ansi::plain(commits[base].graph.last().unwrap()).contains('o'));
            for (i, commit) in commits.iter().enumerate() {
                let node = crate::ansi::plain(folds.display_graph(i, commit).last().unwrap());
                let marker = if i == base { '○' } else { '●' };
                assert!(node.contains(marker), "{node}");
            }
            folds.toggle_merges(&commits).unwrap();
            assert!(
                crate::ansi::plain(folds.display_graph(base, &commits[base]).last().unwrap())
                    .contains('○')
            );
        }
    }

    pub(crate) struct TestDirectory(PathBuf);

    impl TestDirectory {
        pub(crate) fn new() -> Self {
            let sequence = NEXT_TEST_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!("glog-test-{}-{sequence}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A Git command with a test identity and no signing, so tests do not
    /// depend on the user's configuration. Environment variables such as
    /// `GIT_AUTHOR_NAME` still override the identity.
    pub(crate) fn git_command(args: &[&str]) -> Command {
        let mut command = Command::new("git");
        command
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(args)
            .stdin(Stdio::null());
        command
    }

    /// Run `command`, asserting that it succeeds.
    pub(crate) fn succeed(command: &mut Command) -> std::process::Output {
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        output
    }

    /// Run `command`, asserting that it fails, as when Git stops on a
    /// conflict.
    pub(crate) fn fail(command: &mut Command) -> std::process::Output {
        let output = command.output().unwrap();
        assert!(!output.status.success(), "{output:?}");
        output
    }

    /// Run Git in the current directory with a test identity, returning its
    /// trimmed output.
    pub(crate) fn git(args: &[&str]) -> String {
        trimmed(succeed(&mut git_command(args)))
    }

    pub(crate) fn trimmed(output: std::process::Output) -> String {
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    pub(crate) struct CurrentDirGuard {
        original: std::path::PathBuf,
        _lock: MutexGuard<'static, ()>,
    }

    impl CurrentDirGuard {
        pub(crate) fn enter(path: &Path) -> Self {
            // A test that panicked while holding the lock has restored the
            // directory on drop, so its failure need not fail others.
            let lock = CURRENT_DIR_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let original = env::current_dir().unwrap();
            env::set_current_dir(path).unwrap();
            Self {
                original,
                _lock: lock,
            }
        }
    }

    impl Drop for CurrentDirGuard {
        fn drop(&mut self) {
            env::set_current_dir(&self.original).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn untracked_paths_preserve_bytes_for_watch_fingerprints() {
        use std::os::unix::ffi::OsStrExt;
        // Exercise Git's NUL-delimited output even on filesystems that cannot
        // create these names (including the default macOS filesystem).
        let paths = parse_untracked_paths(b"caf\xe9.txt\0ordinary.txt\0");
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0].as_os_str().as_bytes(), b"caf\xe9.txt");
        assert_eq!(paths[1].as_os_str().as_bytes(), b"ordinary.txt");
    }

    #[test]
    fn watch_and_status_checks_leave_index_stat_cache_unchanged() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        fs::write("tracked", "contents\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        let index = git(&["rev-parse", "--git-path", "index"]);
        let before = fs::read(&index).unwrap();
        // The file's content is unchanged, but its stat cache needs refreshing.
        fs::OpenOptions::new()
            .write(true)
            .open("tracked")
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(946684800))
            .unwrap();
        watch_fingerprint().unwrap();
        crate::status::StatusView::load().unwrap();
        assert_eq!(
            fs::read(&index).unwrap(),
            before,
            "glog readers must not write the index"
        );

        // Verify that this setup really would refresh the index without the
        // protection, rather than passing because there was nothing to write.
        succeed(git_command(&["status", "--porcelain"]).env("GIT_OPTIONAL_LOCKS", "1"));
        assert_ne!(fs::read(&index).unwrap(), before);
    }

    #[cfg(unix)]
    #[test]
    fn watch_fingerprint_accepts_non_utf8_untracked_files() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        succeed(&mut git_command(&["init", "-q"]));
        let path = OsStr::from_bytes(b"caf\xe9.txt");
        if let Err(error) = fs::write(path, "first\n") {
            // Darwin EILSEQ: this filesystem rejects non-UTF-8 names.
            #[cfg(target_os = "macos")]
            if error.raw_os_error() == Some(92) {
                return;
            }
            panic!("could not create filename fixture: {error}");
        }
        let before = watch_fingerprint().unwrap();
        fs::write(path, "different contents\n").unwrap();
        assert_ne!(before, watch_fingerprint().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn diff_expands_non_utf8_untracked_files_independently() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        succeed(&mut git_command(&["init", "-q"]));
        for (name, contents) in [(b"a\xff.txt", "first\n"), (b"a\xfe.txt", "second\n")] {
            if let Err(error) = fs::write(OsStr::from_bytes(name), contents) {
                // Darwin EILSEQ: this filesystem rejects non-UTF-8 names.
                #[cfg(target_os = "macos")]
                if error.raw_os_error() == Some(92) {
                    return;
                }
                panic!("could not create filename fixture: {error}");
            }
        }
        let mut app = load_diff_app(&[]).unwrap();
        let files = crate::diff::file_sections(&app.show_text);
        assert_eq!(files.len(), 2);
        assert_ne!(files[0].path_bytes, files[1].path_bytes);
        for file in 0..2 {
            app.show_cursor = app
                .show_rows
                .iter()
                .position(|row| row.folded && row.file == Some(file))
                .unwrap();
            app.toggle_show_file();
            assert!(app.status.is_none(), "{:?}", app.status);
        }
        let text = crate::ansi::plain(&app.show_text);
        assert!(text.contains("+first"), "{text}");
        assert!(text.contains("+second"), "{text}");
    }

    #[test]
    fn changed_dependency_pins_link_to_github_comparisons() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let (old, new) = ("1".repeat(40), "2".repeat(40));
        let stack = |commit: &str| {
            format!(
                "resolver: lts-22.0\nextra-deps:\n- git: https://github.com/owner/dep.git\n  commit: {commit}\n"
            )
        };
        fs::create_dir("sub dir").unwrap();
        fs::write("sub dir/stack.yaml", stack(&old)).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        fs::write("sub dir/stack.yaml", stack(&new)).unwrap();
        git(&["commit", "-qam", "bump"]);
        let mut app = load_show_app(&["HEAD".into()]).unwrap();
        app.resolve_pins(0..app.show_rows.len());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.resolving_pins() {
            assert!(
                std::time::Instant::now() < deadline,
                "pin links did not arrive"
            );
            app.poll_pins();
            std::thread::yield_now();
        }
        let url = format!("https://github.com/owner/dep/compare/{old}...{new}");
        for (marker, revision) in [("-", &old), ("+", &new)] {
            let index = app
                .show_rows
                .iter()
                .position(|row| {
                    crate::ansi::plain(&row.text).starts_with(&format!("{marker}  commit:"))
                })
                .unwrap();
            let links = app.pin_links(index).unwrap();
            let text = crate::ansi::plain(&app.show_rows[index].text);
            assert_eq!(&text[links[0].range.clone()], revision);
            // A revision does not look like a link, so confirm before
            // opening a browser.
            app.click_show_link(links[0].target.clone());
            let menu = app.show_link_menu.take().unwrap();
            assert_eq!(
                menu.options,
                [(
                    "Compare owner/dep 1111111...2222222 on GitHub".into(),
                    Some(crate::commit_links::Target::Url(url.clone()))
                )]
            );
        }
    }

    #[test]
    fn submodule_url_reads_large_gitmodules() {
        let mut gitmodules =
            b"[submodule \"dep\"]\npath = deps/dep\nurl = https://github.com/owner/dep.git\n"
                .to_vec();
        // Git echoes the settings to stdout while it is still reading stdin.
        gitmodules.extend_from_slice(b"ignored = value\n".repeat(100_000).as_slice());
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = send.send(super::submodule_url(&gitmodules, b"deps/dep", None));
        });

        assert_eq!(
            receive
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("git config stalled while reading .gitmodules")
                .as_deref(),
            Some("https://github.com/owner/dep.git")
        );
    }

    #[test]
    fn unavailable_submodules_offer_github_comparisons() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["remote", "add", "origin", "git@github.com:owner/super.git"]);
        let (old, new) = ("1".repeat(40), "2".repeat(40));
        fs::write(
            ".gitmodules",
            "[submodule \"dep.name\"]\n\tpath = deps/the dep\n\turl = ../dep.git\n",
        )
        .unwrap();
        git(&["add", ".gitmodules"]);
        for commit in [&old, &new] {
            git(&[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{commit},deps/the dep"),
            ]);
            git(&["commit", "-qm", "dep"]);
        }
        let mut app = load_show_app(&["HEAD".into()]).unwrap();
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.file.is_some())
            .unwrap();
        app.toggle_show_file();
        assert_eq!(
            app.status.as_deref(),
            Some("Submodule deps/the dep is not initialized locally")
        );
        assert_eq!(
            app.show_link_menu.unwrap().options,
            [(
                "Compare owner/dep 1111111...2222222 on GitHub".into(),
                Some(crate::commit_links::Target::Url(format!(
                    "https://github.com/owner/dep/compare/{old}...{new}"
                )))
            )]
        );
    }

    #[test]
    fn submodule_replacements_do_not_offer_comparisons() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        for (repo, digit) in [("old", "1"), ("new", "2")] {
            let hash = digit.repeat(40);
            fs::write(
                ".gitmodules",
                format!(
                    "[submodule \"dep\"]\npath = dep\nurl = https://github.com/owner/{repo}.git\n"
                ),
            )
            .unwrap();
            git(&["add", ".gitmodules"]);
            git(&[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{hash},dep"),
            ]);
            git(&["commit", "-qm", repo]);
        }
        let mut app = load_show_app(&["HEAD".into(), "--".into(), "dep".into()]).unwrap();
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.file.is_some())
            .unwrap();
        app.toggle_show_file();
        assert!(app.show_link_menu.is_none());
        assert_eq!(
            app.status.as_deref(),
            Some("Submodule dep is not initialized locally")
        );
    }

    #[test]
    fn diff_applies_explicit_context_to_all_comparisons() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "diff.context", "2"]);
        for (value, message) in [
            ("original", "base"),
            ("committed", "commit"),
            ("staged", ""),
        ] {
            fs::write("file.txt", format!("top\nabove\n{value}\nbelow\nbottom\n")).unwrap();
            git(&["add", "file.txt"]);
            if !message.is_empty() {
                git(&["commit", "-qm", message]);
            }
        }
        fs::write("file.txt", "top\nabove\nunstaged\nbelow\nbottom\n").unwrap();
        for (operands, changed) in [
            (&[][..], "+unstaged"),
            (&["--cached"][..], "+staged"),
            (&["HEAD~1", "HEAD"][..], "+committed"),
        ] {
            for (flags, has_context) in [(&["-U0"][..], false), (&["-U0", "--unified=1"][..], true)]
            {
                let args = flags
                    .iter()
                    .chain(operands)
                    .map(|arg| (*arg).to_owned())
                    .collect::<Vec<_>>();
                let patch = load_diff_app(&args).unwrap();
                let text = crate::ansi::plain(&patch.show_text);
                assert!(text.lines().any(|line| line == changed), "{args:?}: {text}");
                assert_eq!(
                    text.lines().any(|line| line == " above"),
                    has_context,
                    "{args:?}: {text}"
                );
                assert!(patch.diff_sides.as_ref().unwrap().is_ok());
            }
        }
    }

    #[test]
    fn submodule_expansion_uses_recorded_commits_and_nested_folds() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        let git = |args: &[&str]| {
            let output = succeed(&mut git_command(args));
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "commit.gpgsign", "false"]);
        git(&["init", "-q", "module space"]);
        for (name, value) in [
            ("user.name", "Test"),
            ("user.email", "test@example.com"),
            ("commit.gpgsign", "false"),
        ] {
            git(&["-C", "module space", "config", name, value]);
        }
        fs::write("module space/file.txt", "before\n").unwrap();
        git(&["-C", "module space", "add", "."]);
        git(&["-C", "module space", "commit", "-qm", "first"]);
        let old = git(&["-C", "module space", "rev-parse", "HEAD"]);
        fs::write(
            ".gitmodules",
            "[submodule \"module space\"]\n\tpath = module space\n\turl = ./unused-local-url\n",
        )
        .unwrap();
        git(&["add", "module space", ".gitmodules"]);
        git(&["commit", "-qm", "base"]);
        git(&["submodule", "absorbgitdirs"]);
        fs::write("module space/file.txt", "after\n").unwrap();
        git(&["-C", "module space", "commit", "-qam", "second"]);
        let new = git(&["-C", "module space", "rev-parse", "HEAD"]);
        git(&["add", "module space"]);
        git(&["commit", "-qm", "update"]);
        // Both merge parents record the old gitlink; the merge records the new
        // one. Git emits a combined diff with no mode on its index header.
        let old_tree = git(&["rev-parse", "HEAD~^{tree}"]);
        let new_tree = git(&["rev-parse", "HEAD^{tree}"]);
        let left = git(&["commit-tree", &old_tree, "-p", "HEAD~", "-m", "left"]);
        let right = git(&["commit-tree", &old_tree, "-p", "HEAD~", "-m", "right"]);
        let merge = git(&[
            "commit-tree",
            &new_tree,
            "-p",
            &left,
            "-p",
            &right,
            "-m",
            "merge",
        ]);
        // User configuration must not change the parseable gitlink format.
        git(&["config", "diff.submodule", "log"]);
        git(&["config", "diff.noprefix", "true"]);
        git(&["-C", "module space", "checkout", "-q", &old]);
        fs::write("module space/file.txt", "unrelated checkout edit\n").unwrap();
        fs::create_dir("subdirectory").unwrap();
        env::set_current_dir(directory.path().join("subdirectory")).unwrap();
        for mut app in [
            load_diff_app(&["HEAD~..HEAD".into()]).unwrap(),
            load_diff_app(&["HEAD~..HEAD".into(), "--stat".into()]).unwrap(),
            load_show_app(&["HEAD".into()]).unwrap(),
            load_show_app(&["HEAD".into(), "--stat".into()]).unwrap(),
            load_show_app(std::slice::from_ref(&merge)).unwrap(),
            load_show_app(&[merge, "--stat".into()]).unwrap(),
        ] {
            app.show_cursor = app
                .show_rows
                .iter()
                .position(|r| r.folded && r.text.contains("module space"))
                .unwrap();
            assert!(!app.show_rows.iter().any(|r| r.text.contains("file.txt")));
            app.toggle_show_file();
            assert!(app.status.is_none(), "{:?}", app.status);
            let parent = app.show_cursor;
            app.show_cursor = app
                .show_rows
                .iter()
                .position(|r| r.folded && r.text.contains("file.txt"))
                .unwrap();
            app.toggle_show_file();
            let text = app
                .show_rows
                .iter()
                .map(|r| crate::ansi::plain(&r.text))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("-before"), "{text}");
            assert!(text.contains("+after"), "{text}");
            assert!(!text.contains("unrelated checkout edit"));
            app.show_cursor = parent;
            app.toggle_show_file();
            assert!(!app.show_rows.iter().any(|r| r.text.contains("file.txt")));
            app.toggle_show_file();
            assert!(app.show_rows.iter().any(|r| r.text.contains("file.txt")));
            // Search should reveal already-loaded contents even after folding
            // both the nested file and its submodule.
            app.show_cursor = app
                .show_rows
                .iter()
                .position(|r| r.summary && r.text.contains("file.txt"))
                .unwrap();
            app.toggle_show_file();
            app.show_cursor = parent;
            app.toggle_show_file();
            app.begin_search(false);
            app.search_input = Some("+after".into());
            app.submit_search();
            assert!(app.status.is_none(), "{:?}", app.status);
            assert!(crate::ansi::plain(&app.show_rows[app.show_cursor].text).contains("+after"));
        }
        assert!(show_submodule(None, "module space", &old, &"1".repeat(40))
            .unwrap_err()
            .contains("history may be missing"));
        fs::rename(
            directory.path().join("module space/.git"),
            directory.path().join("module-git"),
        )
        .unwrap();
        assert!(show_submodule(None, "module space", &old, &new)
            .unwrap_err()
            .contains("not initialized"));
    }

    #[test]
    fn committed_submodule_images_use_recorded_blobs() {
        let results = {
            let directory = TestDirectory::new();
            let _guard = CurrentDirGuard::enter(directory.path());
            git(&["init", "-q"]);
            git(&["init", "-q", "module"]);
            let picture = |value| {
                image::RgbaImage::from_pixel(2, 2, image::Rgba([value, 10, 20, 255]))
                    .save("module/picture.png")
                    .unwrap();
            };
            picture(1);
            git(&["-C", "module", "add", "."]);
            git(&["-C", "module", "commit", "-qm", "before"]);
            let before = git(&["-C", "module", "rev-parse", "HEAD:picture.png"]);
            git(&["add", "module"]);
            git(&["commit", "-qm", "base"]);
            picture(2);
            git(&["-C", "module", "commit", "-qam", "after"]);
            let after = git(&["-C", "module", "rev-parse", "HEAD:picture.png"]);
            git(&["add", "module"]);
            git(&["commit", "-qm", "update"]);
            // Previews must use recorded objects, even with another checkout.
            git(&["-C", "module", "checkout", "-q", "HEAD~"]);
            picture(3);
            let module_root = directory.path().join("module").canonicalize().unwrap();
            let expected = vec![
                crate::images::Source::Blob(module_root.clone(), before),
                crate::images::Source::Blob(module_root, after),
            ];
            let mut results = Vec::new();
            for mut app in [
                load_show_app(&["HEAD".into(), "--stat".into()]).unwrap(),
                load_diff_app(&["HEAD~..HEAD".into(), "--stat".into()]).unwrap(),
            ] {
                app.images.enabled = true;
                app.images.root = directory.path().to_owned();
                app.show_cursor = app.show_rows.iter().position(|r| r.summary).unwrap();
                app.toggle_show_file();
                app.show_cursor = app
                    .show_rows
                    .iter()
                    .position(|r| r.summary && r.text.contains("picture.png"))
                    .unwrap();
                app.toggle_show_file();
                let previews: Vec<_> = app
                    .show_rows
                    .iter()
                    .filter_map(|row| row.preview.as_ref())
                    .filter(|preview| preview.row == 0)
                    // Git reports roots in its own spelling, e.g. C:/ on Windows.
                    .map(|preview| match &preview.source {
                        crate::images::Source::Blob(root, id) => {
                            crate::images::Source::Blob(root.canonicalize().unwrap(), id.clone())
                        }
                        source => source.clone(),
                    })
                    .collect();
                results.push((previews, expected.clone()));
            }
            results
        };
        for (previews, expected) in results {
            assert_eq!(
                previews, expected,
                "nested Before/After previews must use submodule blobs"
            );
        }
    }

    #[test]
    fn relative_diffs_preview_the_working_image_from_a_subdirectory() {
        let results = {
            let directory = TestDirectory::new();
            let _guard = CurrentDirGuard::enter(directory.path());
            git(&["init", "-q"]);
            git(&["config", "user.name", "Test"]);
            git(&["config", "user.email", "test@example.com"]);
            git(&["config", "commit.gpgsign", "false"]);
            fs::create_dir("nested").unwrap();
            let picture = |path: &str, value| {
                image::RgbaImage::from_pixel(2, 2, image::Rgba([value, 10, 20, 255]))
                    .save(path)
                    .unwrap();
            };
            picture("nested/picture.png", 1);
            git(&["add", "."]);
            git(&["commit", "-qm", "base"]);
            picture("nested/picture.png", 2);
            let expected = fs::read("nested/picture.png").unwrap();
            // A wrong repository-relative lookup can silently show another image.
            picture("picture.png", 3);
            env::set_current_dir(directory.path().join("nested")).unwrap();
            let mut results = Vec::new();
            for relative in ["false", "true"] {
                git(&["config", "diff.relative", relative]);
                for args in [vec!["--stat".into()], vec!["--stat".into(), "HEAD".into()]] {
                    let mut app = load_diff_app(&args).unwrap();
                    app.images.enabled = true;
                    app.images.root = directory.path().to_owned();
                    app.show_cursor = app.show_rows.iter().position(|r| r.summary).unwrap();
                    app.toggle_show_file();
                    let after =
                        app.show_rows
                            .iter()
                            .find_map(|row| match &row.preview.as_ref()?.source {
                                crate::images::Source::File(path, _, _) => fs::read(path).ok(),
                                _ => None,
                            });
                    results.push((relative, args, after, expected.clone()));
                }
            }
            results
        };
        // Keep regression assertions outside the cwd guard to avoid poisoning it.
        for (relative, args, after, expected) in results {
            assert_eq!(
                after,
                Some(expected),
                "diff.relative={relative}, {args:?}: After must show nested/picture.png"
            );
        }
    }

    #[test]
    fn diffs_preview_untracked_images_from_a_subdirectory() {
        let (after, expected) = {
            let directory = TestDirectory::new();
            let _guard = CurrentDirGuard::enter(directory.path());
            git(&["init", "-q"]);
            git(&["config", "user.name", "Test"]);
            git(&["config", "user.email", "test@example.com"]);
            git(&["config", "commit.gpgsign", "false"]);
            fs::write("tracked.txt", "tracked\n").unwrap();
            git(&["add", "."]);
            git(&["commit", "-qm", "base"]);
            let picture = |path: &str, value| {
                image::RgbaImage::from_pixel(2, 2, image::Rgba([value, 10, 20, 255]))
                    .save(path)
                    .unwrap();
            };
            fs::create_dir_all("nested/nested").unwrap();
            picture("nested/picture.png", 1);
            let expected = fs::read("nested/picture.png").unwrap();
            // A lookup relative to the current directory can silently show another image.
            picture("nested/nested/picture.png", 2);
            env::set_current_dir(directory.path().join("nested")).unwrap();
            let mut app = load_diff_app(&["--stat".into()]).unwrap();
            app.images.enabled = true;
            app.images.root = directory.path().to_owned();
            let plain = |row: &crate::app::ShowRow| crate::ansi::plain(&row.text);
            app.show_cursor = app
                .show_rows
                .iter()
                .position(|row| {
                    row.summary
                        && plain(row).contains("nested/picture.png")
                        && !plain(row).contains("nested/nested/")
                })
                .unwrap();
            let file = app.show_rows[app.show_cursor].file;
            app.toggle_show_file();
            let after = app
                .show_rows
                .iter()
                .filter(|row| row.file == file)
                .find_map(|row| match &row.preview.as_ref()?.source {
                    crate::images::Source::File(path, _, _) => fs::read(path).ok(),
                    _ => None,
                });
            (after, expected)
        };
        // Keep regression assertions outside the cwd guard to avoid poisoning it.
        assert_eq!(
            after,
            Some(expected),
            "After must show the untracked nested/picture.png"
        );
    }

    #[test]
    fn watch_refresh_preserves_expanded_submodule_patch_and_reading_line() {
        let (before, after, expanded, decorations, fingerprint_changed) = {
            let directory = TestDirectory::new();
            let _guard = CurrentDirGuard::enter(directory.path());
            git(&["init", "-q"]);
            git(&["init", "-q", "module"]);
            for root in [".", "module"] {
                git(&["-C", root, "config", "user.name", "Test"]);
                git(&["-C", root, "config", "user.email", "test@example.com"]);
                git(&["-C", root, "config", "commit.gpgsign", "false"]);
            }
            fs::write("module/file.txt", "before\n").unwrap();
            git(&["-C", "module", "add", "."]);
            git(&["-C", "module", "commit", "-qm", "before"]);
            fs::write(
                ".gitmodules",
                "[submodule \"module\"]\n\tpath = module\n\turl = ./unused-local-url\n",
            )
            .unwrap();
            git(&["add", ".gitmodules", "module"]);
            git(&["commit", "-qm", "base"]);
            git(&["submodule", "absorbgitdirs"]);
            fs::write("module/file.txt", "after\n").unwrap();
            git(&["-C", "module", "commit", "-qam", "after"]);
            git(&["add", "module"]);
            git(&["commit", "-qm", "update"]);
            let mut app = load_show_app(&[]).unwrap();
            app.watch = true;
            for path in ["module", "file.txt"] {
                app.show_cursor = app
                    .show_rows
                    .iter()
                    .position(|row| row.folded && row.text.contains(path))
                    .unwrap();
                app.toggle_show_file();
            }
            app.show_cursor = app
                .show_rows
                .iter()
                .position(|row| crate::ansi::plain(&row.text).contains("+after"))
                .unwrap();
            let before = crate::ansi::plain(&app.show_rows[app.show_cursor].text);
            let fingerprint = watch_fingerprint().unwrap();
            // Changing only decorations must not discard loaded child patches.
            git(&["tag", "review-tag"]);
            let fingerprint_changed = watch_fingerprint().unwrap() != fingerprint;
            app.replace_commits(load_watch_log().unwrap());
            let after = crate::ansi::plain(&app.show_rows[app.show_cursor].text);
            let expanded = app
                .show_rows
                .iter()
                .any(|row| row.summary && !row.folded && row.text.contains("file.txt"));
            let decorations = app.show_text.contains("review-tag");
            (before, after, expanded, decorations, fingerprint_changed)
        };
        assert!(fingerprint_changed, "the tag must trigger a watch refresh");
        assert!(decorations, "Show must display the new tag");
        assert!(expanded, "watch refresh must keep the nested file expanded");
        assert_eq!(
            after, before,
            "watch refresh must preserve the reading line"
        );
    }

    #[test]
    fn binary_summaries_and_previews_ignore_configured_diff_prefixes() {
        let results = {
            let directory = TestDirectory::new();
            let _guard = CurrentDirGuard::enter(directory.path());
            git(&["init", "-q"]);
            git(&["config", "user.name", "Test"]);
            git(&["config", "user.email", "test@example.com"]);
            git(&["config", "commit.gpgsign", "false"]);
            fs::create_dir("b").unwrap();
            let path = "b/picture space.png";
            fs::write(path, b"before\0image").unwrap();
            git(&["add", "."]);
            git(&["commit", "-qm", "base"]);
            fs::write(path, b"committed\0image").unwrap();
            git(&["commit", "-qam", "image"]);
            fs::write(path, b"staged\0image").unwrap();
            git(&["add", "."]);
            fs::write(path, b"worktree\0image").unwrap();
            let mut results = Vec::new();
            for (name, value) in [("diff.noprefix", "true"), ("diff.mnemonicPrefix", "true")] {
                git(&["config", name, value]);
                let apps = [
                    load_show_app(&["--stat".into()]).unwrap(),
                    load_diff_app(&["--stat".into()]).unwrap(),
                    load_diff_app(&["--stat".into(), "--cached".into()]).unwrap(),
                    load_diff_app(&["--stat".into(), "HEAD~..HEAD".into()]).unwrap(),
                ];
                for mut app in apps {
                    let summary = app.show_rows
                        [app.show_rows.iter().position(|r| r.summary).unwrap()]
                    .text
                    .clone();
                    app.images.enabled = true;
                    app.images.root = directory.path().to_owned();
                    app.show_cursor = app.show_rows.iter().position(|r| r.summary).unwrap();
                    app.toggle_show_file();
                    let previews = app.show_rows.iter().filter(|r| r.preview.is_some()).count();
                    results.push((name, summary, previews));
                }
                git(&["config", "--unset", name]);
            }
            results
        };
        // Assert outside the cwd guard so a failing regression cannot poison it.
        for (config, summary, previews) in results {
            assert_eq!(summary, "▶ b/picture space.png | binary", "{config}");
            assert_eq!(
                previews, 24,
                "{config}: both image previews must be available"
            );
        }
    }

    #[test]
    fn merge_resolution_has_expandable_file_summaries() {
        let mut app = {
            let directory = TestDirectory::new();
            let _guard = CurrentDirGuard::enter(directory.path());
            git(&["init", "-q"]);
            git(&["config", "user.name", "Test"]);
            git(&["config", "user.email", "test@example.com"]);
            git(&["config", "commit.gpgsign", "false"]);
            fs::write("file.txt", "base\n").unwrap();
            git(&["add", "."]);
            git(&["commit", "-qm", "base"]);
            git(&["checkout", "-qb", "side"]);
            fs::write("file.txt", "side\n").unwrap();
            git(&["commit", "-qam", "side"]);
            git(&["checkout", "-qb", "other", "HEAD~"]);
            fs::write("file.txt", "other\n").unwrap();
            git(&["commit", "-qam", "other"]);
            let merge = git_command(&["merge", "side"]).output().unwrap();
            assert_eq!(merge.status.code(), Some(1));
            fs::write("file.txt", "resolved\n").unwrap();
            git(&["add", "."]);
            git(&["commit", "-qm", "merge"]);
            load_show_app(&["--stat".into()]).unwrap()
        };
        let summary = app
            .show_rows
            .iter()
            .position(|row| row.summary)
            .expect("merge file summary");
        assert_eq!(app.show_rows[summary].text, "▶ file.txt | +1 −2");
        assert!(!app
            .show_rows
            .iter()
            .any(|row| row.text.contains("++resolved")));
        app.show_cursor = summary;
        app.toggle_show_file();
        assert!(app
            .show_rows
            .iter()
            .any(|row| crate::ansi::plain(&row.text) == "++resolved"));
        app.toggle_show_file();
        assert!(app.show_rows[app.show_cursor].folded);
    }

    #[test]
    fn watch_refresh_updates_show_decorations_and_cached_views() {
        use crate::app::Mode;
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "commit.gpgsign", "false"]);
        fs::write("file.txt", "before\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        let mut app = crate::app::App::new(load_watch_log().unwrap());
        app.watch = true;
        app.selected = 1;
        app.switch_mode();
        let cursor = app.show_rows.len() - 1;
        app.show_cursor = cursor;
        git(&["tag", "live-tag"]);
        app.replace_commits(load_watch_log().unwrap());
        assert!(
            app.show_text.contains("live-tag"),
            "Show must refresh newly added decorations"
        );
        assert_eq!(app.show_cursor, cursor);
        app.switch_mode();
        assert_eq!(app.mode, Mode::Log);
        git(&["tag", "-d", "live-tag"]);
        app.replace_commits(load_watch_log().unwrap());
        app.switch_mode();
        assert!(
            !app.show_text.contains("live-tag"),
            "Reopening Show must not reuse stale decorations"
        );
    }

    struct WatchReadingContext {
        cursor_text: String,
        offset: usize,
        screen_position: isize,
        expanded_files: Vec<String>,
    }

    // Return snapshots before making regression assertions, so an expected
    // failure does not poison the process-wide current-directory lock.
    fn working_tree_watch_refresh(
        kind: CommitKind,
        insert_lines: bool,
    ) -> (WatchReadingContext, WatchReadingContext) {
        use ratatui::{backend::TestBackend, Terminal};

        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        fs::write("deps.txt", "original\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        let mut contents = String::new();
        for i in 0..30 {
            writeln!(contents, "dependency-{i:02}").unwrap();
        }
        fs::write("deps.txt", contents).unwrap();
        if kind == CommitKind::Staged {
            git(&["add", "deps.txt"]);
        }

        let mut app = crate::app::App::new(working_tree_entries().unwrap());
        app.watch = true;
        app.selected = app
            .commits
            .iter()
            .position(|commit| commit.kind == kind)
            .unwrap();
        app.mode = crate::app::Mode::Show;
        app.show_stat = true;
        app.load_show();
        app.show_cursor = app.show_rows.iter().position(|row| row.folded).unwrap();
        app.toggle_show_file();
        let mut terminal = Terminal::new(TestBackend::new(100, 8)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.text.contains("dependency-15"))
            .unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        app.scroll_show(2);
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();

        let snapshot = |app: &crate::app::App| WatchReadingContext {
            cursor_text: app.show_rows[app.show_cursor].text.clone(),
            offset: app.show_offset,
            screen_position: app.show_row_starts[app.show_cursor] as isize
                - app.show_offset as isize,
            expanded_files: app
                .show_rows
                .iter()
                .filter(|row| row.text.contains("diff --git") && row.text.contains("deps.txt"))
                .map(|row| row.text.clone())
                .collect(),
        };
        let before = snapshot(&app);
        assert!(before.offset > 0);
        assert_eq!(before.expanded_files.len(), 1);
        let fingerprint = watch_fingerprint().unwrap();
        if insert_lines {
            let contents = fs::read_to_string("deps.txt").unwrap();
            fs::write(
                "deps.txt",
                format!("new-one\nnew-two\nnew-three\n{contents}"),
            )
            .unwrap();
            if kind == CommitKind::Staged {
                git(&["add", "deps.txt"]);
            }
        } else {
            // An unrelated ref change triggers refresh while the patch stays identical.
            git(&["branch", "unrelated"]);
        }
        assert_ne!(watch_fingerprint().unwrap(), fingerprint);
        app.replace_commits(working_tree_entries().unwrap());
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert_eq!(app.commits[app.selected].kind, kind);
        (before, snapshot(&app))
    }

    #[test]
    fn watch_refresh_preserves_unstaged_reading_position() {
        let (before, after) = working_tree_watch_refresh(CommitKind::Unstaged, false);
        assert_eq!(
            (after.cursor_text, after.offset),
            (before.cursor_text, before.offset),
            "refresh must preserve the unstaged cursor and viewport"
        );
    }

    #[test]
    fn watch_refresh_preserves_staged_reading_position() {
        let (before, after) = working_tree_watch_refresh(CommitKind::Staged, false);
        assert_eq!(
            (after.cursor_text, after.offset),
            (before.cursor_text, before.offset),
            "refresh must preserve the staged cursor and viewport"
        );
    }

    #[test]
    fn watch_refresh_preserves_unstaged_expanded_folds() {
        let (before, after) = working_tree_watch_refresh(CommitKind::Unstaged, false);
        assert_eq!(
            after.expanded_files, before.expanded_files,
            "refresh must keep the unstaged file expanded"
        );
    }

    #[test]
    fn watch_refresh_preserves_staged_expanded_folds() {
        let (before, after) = working_tree_watch_refresh(CommitKind::Staged, false);
        assert_eq!(
            after.expanded_files, before.expanded_files,
            "refresh must keep the staged file expanded"
        );
    }

    #[test]
    fn watch_refresh_follows_staged_line_after_insertions() {
        let (before, after) = working_tree_watch_refresh(CommitKind::Staged, true);
        assert_eq!(after.cursor_text, before.cursor_text);
        assert_eq!(after.screen_position, before.screen_position);
        assert_eq!(after.expanded_files, before.expanded_files);
        assert!(
            after.offset > before.offset,
            "the viewport must follow the displaced line"
        );
    }

    #[test]
    fn watch_refresh_follows_unstaged_line_after_insertions() {
        let (before, after) = working_tree_watch_refresh(CommitKind::Unstaged, true);
        assert_eq!(after.cursor_text, before.cursor_text);
        assert_eq!(after.screen_position, before.screen_position);
        assert_eq!(after.expanded_files, before.expanded_files);
        assert!(
            after.offset > before.offset,
            "the viewport must follow the displaced line"
        );
    }

    #[test]
    fn status_arrows_navigate_virtual_commit_and_lazy_history() {
        use crate::{
            app::{App, Mode},
            input,
        };
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        let shift = |code| Event::Key(KeyEvent::new(code, KeyModifiers::SHIFT));
        // Status watches the default Log, as `glog status` sets it up.
        let watched = |app: &mut App| {
            app.watch = true;
            app.set_watch_source(crate::app::WatchSource::log(Vec::new()), None);
        };
        let mut unborn = App::new(vec![working_tree_commit(&Default::default())]);
        watched(&mut unborn);
        unborn.pending_history = Some(Vec::new());
        unborn.open_status();
        input::handle(shift(KeyCode::Right), &mut unborn);
        assert_eq!(unborn.mode, Mode::Status);
        assert_eq!(unborn.selected, 0);
        for subject in ["first", "second"] {
            fs::write("tracked.txt", subject).unwrap();
            git(&["add", "."]);
            git(&["commit", "-qm", subject]);
        }
        for lazy in [true, false] {
            let mut app = App::new(if lazy {
                vec![working_tree_commit(&Default::default())]
            } else {
                load_watch_log().unwrap()
            });
            watched(&mut app);
            if lazy {
                app.pending_history = Some(Vec::new());
            }
            app.open_status();
            app.status_view.as_mut().unwrap().cursor = 1;
            input::handle(shift(KeyCode::Right), &mut app);
            assert_eq!(app.mode, Mode::Show);
            assert_eq!(app.commits[app.selected].subject, "second");
            assert!(app.show_text.contains("second"));
            input::handle(shift(KeyCode::Left), &mut app);
            assert_eq!(app.mode, Mode::Status);
            assert_eq!(app.selected, 0);
            assert_eq!(app.status_view.as_ref().unwrap().cursor, 1);
            input::handle(shift(KeyCode::Left), &mut app);
            assert_eq!(app.mode, Mode::Status);
            assert_eq!(app.selected, 0);
            input::handle(
                Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
                &mut app,
            );
            assert_eq!(app.mode, Mode::Status);
            assert_eq!(
                app.status_view.as_ref().unwrap().horizontal,
                0,
                "clean Status has no content to pan"
            );
        }
    }

    #[test]
    fn status_load_failure_still_opens_status_and_retries() {
        use crate::{
            app::{App, Mode},
            input,
        };
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use ratatui::{backend::TestBackend, Terminal};
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        fs::write("tracked.txt", "contents\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        let mut app = App::new(load_watch_log().unwrap());
        app.watch = true;
        app.selected = 1;
        app.mode = Mode::Show;
        app.load_show();
        assert!(app.show_text.contains("initial"));
        fs::write(".git/index", "corrupt").unwrap();
        input::handle(
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT)),
            &mut app,
        );
        assert_eq!(app.mode, Mode::Status);
        assert_eq!(app.selected, 0);
        let view = app.status_view.as_mut().unwrap();
        assert!(view.error.is_some());
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        let heading = |view: &mut crate::status::StatusView,
                       terminal: &mut Terminal<TestBackend>| {
            terminal
                .draw(|frame| view.draw(frame, frame.area()))
                .unwrap();
            let buffer = terminal.backend().buffer();
            (0..80).map(|x| buffer[(x, 0)].symbol()).collect::<String>()
        };
        assert!(heading(view, &mut terminal).contains("Working tree status unavailable"));
        fs::remove_file(".git/index").unwrap();
        git(&["reset", "-q"]);
        view.refresh().unwrap();
        assert_eq!(view.error, None);
        assert!(heading(view, &mut terminal).contains("Working tree clean"));
    }

    #[cfg(unix)]
    #[test]
    fn images_preserve_exact_repository_paths() {
        let directory = TestDirectory::new();
        for root in exact_repository_paths(directory.path()) {
            let (actual, expected) = {
                let _guard = CurrentDirGuard::enter(&root);
                succeed(&mut git_command(&["init", "-q"]));
                let setting = env::var_os("GLOG_IMAGES");
                env::set_var("GLOG_IMAGES", "kitty");
                let images = crate::images::Images::from_env();
                match setting {
                    Some(value) => env::set_var("GLOG_IMAGES", value),
                    None => env::remove_var("GLOG_IMAGES"),
                }
                (images.root, env::current_dir().unwrap())
            };
            assert_eq!(actual, expected, "image sources must use the exact root");
        }
    }

    #[cfg(unix)]
    #[test]
    fn submodules_preserve_exact_repository_paths() {
        let directory = TestDirectory::new();
        for root in exact_repository_paths(directory.path()) {
            let result = {
                let _guard = CurrentDirGuard::enter(&root);
                git(&["init", "-q"]);
                git(&["init", "-q", "module"]);
                fs::write("module/file.txt", "before\n").unwrap();
                git(&["-C", "module", "add", "."]);
                git(&["-C", "module", "commit", "-qm", "before"]);
                let old = git(&["-C", "module", "rev-parse", "HEAD"]);
                fs::write("module/file.txt", "after\n").unwrap();
                git(&["-C", "module", "commit", "-qam", "after"]);
                let new = git(&["-C", "module", "rev-parse", "HEAD"]);
                show_submodule(None, "module", &old, &new)
            };
            let (module, patch) = result.expect("submodule lookup must use the exact root");
            assert_eq!(
                module.directory(),
                root.join("module").canonicalize().unwrap()
            );
            let plain = crate::ansi::plain(&patch);
            assert!(plain.contains("-before"));
            assert!(plain.contains("+after"));
        }
    }

    #[cfg(unix)]
    fn exact_repository_paths(parent: &Path) -> Vec<PathBuf> {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let mut roots = Vec::new();
        for name in [b"repo\n\n".as_slice(), b"repo ", b"repo-\xff"] {
            let root = parent.join(OsStr::from_bytes(name));
            if let Err(error) = fs::create_dir(&root) {
                // The default macOS filesystem rejects non-UTF-8 names.
                #[cfg(target_os = "macos")]
                if error.raw_os_error() == Some(92) {
                    continue;
                }
                panic!("could not create repository fixture: {error}");
            }
            roots.push(root);
        }
        roots
    }

    #[cfg(unix)]
    #[test]
    fn status_preserves_repository_path_bytes_and_trailing_newlines() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let directory = TestDirectory::new();
        for name in [b"repo\n\n".as_slice(), b"repo-\xff".as_slice()] {
            let root = directory.path().join(OsStr::from_bytes(name));
            if let Err(error) = fs::create_dir(&root) {
                // The default macOS filesystem rejects non-UTF-8 names.
                #[cfg(target_os = "macos")]
                if error.raw_os_error() == Some(92) {
                    continue;
                }
                panic!("could not create repository fixture: {error}");
            }
            let _guard = CurrentDirGuard::enter(&root);
            succeed(&mut git_command(&["init", "-q"]));
            fs::write("new.txt", "contents\n").unwrap();
            let mut view = crate::status::StatusView::load()
                .expect("Status must preserve the repository's exact path");
            assert_eq!(view.summary().to_string(), "1 untracked file");
            fs::write("other.txt", "more contents\n").unwrap();
            view.refresh().unwrap();
            assert_eq!(view.summary().to_string(), "2 untracked files");
        }
    }

    #[test]
    fn status_loads_from_subdirectory_and_refreshes_expanded_patches() {
        use ratatui::{backend::TestBackend, Terminal};
        let directory = TestDirectory::new();
        let git = |args: &[&str]| {
            succeed(git_command(args).current_dir(directory.path()));
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        fs::write(directory.path().join("tracked.txt"), "original\n").unwrap();
        fs::write(directory.path().join("rename.txt"), "rename content\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        fs::create_dir(directory.path().join("nested")).unwrap();
        let _guard = CurrentDirGuard::enter(&directory.path().join("nested"));
        let mut view = crate::status::StatusView::load().unwrap();
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let render = |view: &mut crate::status::StatusView,
                      terminal: &mut Terminal<TestBackend>| {
            terminal
                .draw(|frame| view.draw(frame, frame.area()))
                .unwrap();
            (0..40)
                .map(|y| {
                    (0..120)
                        .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
        };
        assert!(render(&mut view, &mut terminal)[0].contains("Working tree clean"));
        git(&["mv", "rename.txt", "moved.txt"]);
        fs::write(directory.path().join("tracked.txt"), "staged-content\n").unwrap();
        git(&["add", "tracked.txt"]);
        fs::write(directory.path().join("tracked.txt"), "unstaged-content\n").unwrap();
        fs::write(directory.path().join("new file.txt"), "untracked-content\n").unwrap();
        view.refresh().unwrap();
        let rows = render(&mut view, &mut terminal);
        assert!(rows.iter().any(|row| row.contains("Staged (2)")));
        assert!(rows.iter().any(|row| row.contains("Unstaged (1)")));
        assert!(rows.iter().any(|row| row.contains("Untracked (1)")));
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("modified  tracked.txt"))
                .count(),
            2
        );
        view.cursor = rows
            .iter()
            .position(|row| row.contains("renamed  rename.txt → moved.txt"))
            .unwrap()
            - 1;
        // Regular patches, including renames, start expanded.
        assert!(render(&mut view, &mut terminal)
            .iter()
            .any(|row| row.contains("rename from rename.txt")));
        // Collapse the rename, then load and refresh an untracked file lazily.
        view.toggle();
        let rows = render(&mut view, &mut terminal);
        view.cursor = rows
            .iter()
            .position(|row| row.contains("new  new file.txt"))
            .unwrap()
            - 1;
        view.toggle();
        assert!(render(&mut view, &mut terminal)
            .iter()
            .any(|row| row.contains("+untracked-content")));
        fs::write(directory.path().join("new file.txt"), "updated-content\n").unwrap();
        view.refresh().unwrap();
        assert!(render(&mut view, &mut terminal)
            .iter()
            .any(|row| row.contains("+updated-content")));
        fs::remove_file(directory.path().join("new file.txt")).unwrap();
        view.refresh().unwrap();
        assert!(!render(&mut view, &mut terminal)
            .iter()
            .any(|row| row.contains("new file.txt")));
    }

    #[test]
    fn log_grep_can_search_for_a_display_option() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["commit", "--allow-empty", "-qm", "Document --oneline usage"]);
        let (_, _, args) =
            crate::log_format::parse_args(&["--grep".into(), "--oneline".into()]).unwrap();
        let commits = load_log(&args).unwrap();
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].subject, "Document --oneline usage");
    }

    #[test]
    fn ordinary_log_excludes_working_tree_entries_with_display_options() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        fs::write("tracked.txt", "original\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "first"]);
        fs::write("tracked.txt", "staged\n").unwrap();
        git(&["add", "."]);
        fs::write("tracked.txt", "unstaged\n").unwrap();

        for options in [
            vec![],
            vec!["--date=short"],
            vec!["--date", "short"],
            vec!["--relative-date"],
            vec!["--date=relative", "--date=short"],
        ] {
            let mut args = vec!["--format=%h %ad %s".to_owned()];
            args.extend(options.iter().map(|arg| (*arg).to_owned()));
            let (_, _, args) = crate::log_format::parse_args(&args).unwrap();
            let commits = load_log(&args).unwrap();
            assert_eq!(
                commits.iter().map(|commit| commit.kind).collect::<Vec<_>>(),
                [CommitKind::Revision],
                "{options:?} must only change date display"
            );
            if options.last() == Some(&"short") || options.last() == Some(&"--date=short") {
                assert_eq!(commits[0].author_date.len(), 10);
            }
            for restriction in [
                vec!["HEAD"],
                vec!["-1"],
                vec!["--", "tracked.txt"],
                vec!["--", "--date=short"],
            ] {
                let mut restricted = args.clone();
                restricted.extend(restriction.into_iter().map(str::to_owned));
                assert!(load_log(&restricted)
                    .unwrap()
                    .iter()
                    .all(|commit| commit.kind == CommitKind::Revision));
            }
        }
        // Git log can read history even when the index cannot be inspected.
        fs::write(".git/index", "invalid index").unwrap();
        assert_eq!(load_log(&[]).unwrap().len(), 1);
        assert!(load_watch_log().is_err());
    }

    #[test]
    fn show_pathspecs_filter_staged_unstaged_and_untracked_patches() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        for dir in ["wanted", "unrelated"] {
            fs::create_dir(dir).unwrap();
            fs::write(format!("{dir}/tracked.txt"), "original\n").unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-qm", "first"]);
        for dir in ["wanted", "unrelated"] {
            fs::write(format!("{dir}/tracked.txt"), "staged\n").unwrap();
        }
        git(&["add", "."]);
        for dir in ["wanted", "unrelated"] {
            fs::write(format!("{dir}/tracked.txt"), "unstaged\n").unwrap();
            fs::write(format!("{dir}/new.txt"), "untracked\n").unwrap();
        }

        for paths in [vec!["wanted/"], vec![".", ":(exclude)unrelated/"]] {
            let mut args = vec!["--".to_owned()];
            args.extend(paths.into_iter().map(str::to_owned));
            let mut app = load_show_app(&args).unwrap();
            assert!(app.show_text.contains("wanted/tracked.txt"));
            assert!(!app.show_text.contains("unrelated/"));
            app.switch_mode();
            assert!(app
                .commits
                .iter()
                .all(|commit| commit.kind == CommitKind::Revision));
            let mut patches = Vec::new();
            // Path filtering remains available to the patch loader, independently
            // of which entries the ordinary Log exposes.
            for kind in [CommitKind::Staged, CommitKind::Unstaged] {
                let entry = working_tree_entries()
                    .unwrap()
                    .into_iter()
                    .find(|entry| entry.kind == kind)
                    .unwrap();
                app.show_text = show(&entry, &app.show_paths).unwrap();
                assert!(app.show_text.contains("wanted/tracked.txt"));
                if kind == CommitKind::Unstaged {
                    assert!(app.show_text.contains("wanted/new.txt"));
                    assert!(app.show_text.contains("glog-lazy-untracked:"));
                }
                patches.push((kind, app.show_text.clone()));
            }
            for (kind, patch) in patches {
                assert!(
                    !patch.contains("unrelated/"),
                    "{kind:?} ignored pathspecs: {patch}"
                );
            }
        }
    }

    #[test]
    fn untracked_nested_repositories_report_why_they_have_no_patch() {
        let directory = TestDirectory::new();
        for repository in [directory.path().to_owned(), directory.path().join("nested")] {
            succeed(git_command(&["init", "-q"]).arg(&repository));
        }
        fs::write(directory.path().join("nested/file.txt"), "nested\n").unwrap();

        let error = show_untracked_in(directory.path(), Path::new("nested/")).unwrap_err();
        assert!(error.contains("nested/"), "{error}");
        assert!(error.contains("repository"), "{error}");
    }

    #[test]
    fn unstaged_patches_label_untracked_files_relative_to_the_repository() {
        let directory = TestDirectory::new();
        let git = |args: &[&str]| {
            succeed(git_command(args).current_dir(directory.path()));
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        fs::write(directory.path().join("a.lock"), "original\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        fs::write(directory.path().join("a.lock"), "modified\n").unwrap();
        fs::create_dir(directory.path().join("nested")).unwrap();
        fs::write(directory.path().join("nested/a.lock"), "nested\n").unwrap();
        fs::write(directory.path().join("outside.txt"), "outside\n").unwrap();
        let _guard = CurrentDirGuard::enter(&directory.path().join("nested"));

        let entry = working_tree_entries()
            .unwrap()
            .into_iter()
            .find(|entry| entry.kind == CommitKind::Unstaged)
            .unwrap();
        let text = show(&entry, &[]).unwrap();
        let files = crate::diff::file_sections(&text);
        let paths: Vec<_> = files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths, ["a.lock", "nested/a.lock", "outside.txt"]);
        for (file, path) in files
            .iter()
            .filter_map(|file| Some((file, file.lazy_untracked_path.as_deref()?)))
        {
            assert!(show_untracked(&raw_path(path))
                .unwrap()
                .contains(&format!("b/{}", file.path)));
        }
    }

    #[test]
    fn show_paths_filter_history_and_do_not_skip_the_first_matching_commit() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        fs::create_dir("nested").unwrap();
        for path in ["nested/a.rs", "nested/b.txt", "other.txt"] {
            fs::write(path, format!("original {path}\n")).unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        fs::write("nested/a.rs", "changed\n").unwrap();
        git(&["commit", "-qam", "matching"]);
        fs::write("other.txt", "unrelated\n").unwrap();
        git(&["commit", "-qam", "unrelated"]);
        std::env::set_current_dir("nested").unwrap();

        for revision in [None, Some("HEAD"), Some("HEAD~1")] {
            for paths in [vec![":(glob)*.rs"], vec![".", ":(exclude)b.txt"]] {
                let mut args: Vec<String> = revision.into_iter().map(str::to_owned).collect();
                args.push("--".to_owned());
                args.extend(paths.into_iter().map(str::to_owned));
                let mut app = load_show_app(&args).unwrap();
                if revision != Some("HEAD~1") {
                    assert_eq!(app.commits[0].subject, "unrelated");
                    assert!(app.show_text.contains("No changes matched"));
                    // Nothing is newer than the starting commit.
                    assert!(!app.move_selection(-1));
                    assert_eq!(app.commits[app.selected].subject, "unrelated");
                    // Going directly to the next commit must land on the
                    // newest matching change, not skip it after loading Log.
                    assert!(app.move_selection(1));
                    assert_eq!(app.commits[app.selected].subject, "matching");
                    // The unmatched starting commit is not part of the history.
                    assert!(!app.move_selection(-1));
                }
                app.switch_mode();
                assert_eq!(app.mode, crate::app::Mode::Log);
                assert_eq!(
                    app.commits
                        .iter()
                        .map(|commit| commit.subject.as_str())
                        .collect::<Vec<_>>(),
                    ["matching", "base"]
                );
                app.switch_mode();
                assert!(app.move_selection(1));
                app.load_show();
                assert_eq!(app.commits[app.selected].subject, "base");
                let files = crate::diff::file_sections(&app.show_text);
                assert_eq!(files.len(), 1);
                assert_eq!(files[0].path, "nested/a.rs");
            }
        }

        let mut missing = load_show_app(&["--".into(), "missing".into()]).unwrap();
        assert_eq!(missing.commits[0].subject, "unrelated");
        assert!(missing.show_text.contains("No changes matched"));
        missing.switch_mode();
        assert!(missing.commits.is_empty());
        assert!(!missing.move_selection(1));
        missing.switch_mode();
    }

    #[test]
    fn show_opens_exact_commit_and_loads_history_on_navigation() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        fs::write("first.txt", "first\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "first"]);
        git(&["tag", "-a", "first-tag", "-m", "tag"]);
        fs::write("second.txt", "second\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "second"]);
        fs::write("first.txt", "staged\n").unwrap();
        git(&["add", "first.txt"]);
        fs::write("dirty.txt", "dirty\n").unwrap();

        let mut app = load_show_app(&[]).unwrap();
        assert_eq!(app.mode, crate::app::Mode::Show);
        let title_repository = std::path::Path::new("/work/repo");
        assert_eq!(app.terminal_title(title_repository), "Log (repo)");
        assert_eq!(app.commits.len(), 1);
        assert_eq!(app.commits[0].subject, "second");
        assert!(app.show_text.contains("second.txt"));
        assert!(app.pending_history.is_some());
        app.switch_mode();
        assert!(app
            .commits
            .iter()
            .all(|commit| commit.kind == CommitKind::Revision));
        assert_eq!(app.selected, 0);
        assert_eq!(app.commits[app.selected].subject, "second");
        app.switch_mode();
        assert!(app.move_selection(1));
        assert_eq!(app.commits[app.selected].subject, "first");
        assert!(app.pending_history.is_none());

        // A path absent from the selected commit must not select an ancestor.
        let mut app = load_show_app(&["HEAD".into(), "--".into(), "first.txt".into()]).unwrap();
        assert_eq!(app.terminal_title(title_repository), "Log HEAD (repo)");
        assert_eq!(app.commits[0].subject, "second");
        assert!(!app.show_text.contains("second.txt"));
        app.switch_mode();
        assert_eq!(app.mode, crate::app::Mode::Log);
        assert_eq!(app.terminal_title(title_repository), "Log HEAD (repo)");
        assert_eq!(app.commits.len(), 1);
        assert_eq!(app.selected, 0);
        assert_eq!(app.commits[0].subject, "first");

        for args in [
            vec!["--stat"],
            vec!["--stat", "HEAD"],
            vec!["HEAD", "--stat"],
            vec!["--stat", "HEAD", "--", "second.txt"],
        ] {
            let mut summary =
                load_show_app(&args.into_iter().map(str::to_owned).collect::<Vec<_>>()).unwrap();
            assert!(summary.show_stat);
            assert!(summary
                .show_rows
                .iter()
                .any(|row| row.summary && row.folded && row.text.contains("second.txt")));
            assert!(!summary
                .show_rows
                .iter()
                .any(|row| row.text.contains("diff --git")));
            summary.show_cursor = summary
                .show_rows
                .iter()
                .position(|row| row.summary)
                .unwrap();
            summary.toggle_show_file();
            assert!(summary
                .show_rows
                .iter()
                .any(|row| row.summary && !row.folded));
            assert!(summary
                .show_rows
                .iter()
                .any(|row| row.text.contains("diff --git")));
        }
        // Options after -- are pathspecs, even when named like presentation flags.
        let summary_path = load_show_app(&["--".into(), "--stat".into()]).unwrap();
        assert!(!summary_path.show_stat);
        assert!(!summary_path.show_rows.iter().any(|row| row.summary));

        let mut app = load_show_app(&["first-tag".into()]).unwrap();
        assert_eq!(app.commits[0].subject, "first");
        assert_eq!(app.terminal_title(title_repository), "Log first-tag (repo)");
        app.switch_mode();
        assert_eq!(app.terminal_title(title_repository), "Log first-tag (repo)");
        for args in [
            vec!["missing"],
            vec!["HEAD", "HEAD~1"],
            vec!["HEAD~1..HEAD"],
            vec!["--watch"],
        ] {
            assert!(
                load_show_app(&args.into_iter().map(str::to_owned).collect::<Vec<_>>()).is_err()
            );
        }
    }

    #[test]
    fn search_selects_unloaded_untracked_files_without_revealing_placeholders() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "commit.gpgsign", "false"]);
        fs::write("tracked.txt", "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "first"]);
        fs::write("tracked.txt", "two\n").unwrap();
        fs::write("new.txt", "untracked\n").unwrap();
        for args in [vec![], vec!["--stat".to_owned()]] {
            let mut app = load_diff_app(&args).unwrap();
            // "7874" appears only in the hex-encoded placeholder path.
            app.search = Some("7874".into());
            app.next_match(false);
            assert!(
                !app.show_rows
                    .iter()
                    .any(|row| row.text.contains("glog-lazy-untracked:")),
                "{args:?}"
            );
            app.search = Some("new.txt".into());
            app.next_match(false);
            let row = &app.show_rows[app.show_cursor];
            assert!(row.folded, "{args:?}: {}", row.text);
            assert!(row.text.contains("new.txt"), "{args:?}: {}", row.text);
            assert!(
                !app.show_rows
                    .iter()
                    .any(|row| row.text.contains("glog-lazy-untracked:")),
                "{args:?}"
            );
        }
    }
    #[test]
    fn diff_titles_describe_the_comparison_and_restore_after_following_a_reference() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        fs::write("tracked.txt", "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "first"]);
        fs::write("tracked.txt", "two\n").unwrap();
        git(&["commit", "-qam", "second"]);
        fs::write("tracked.txt", "three\n").unwrap();
        git(&["add", "."]);
        fs::write("tracked.txt", "four\n").unwrap();
        let root = std::path::Path::new("/work/repo");
        for (args, expected) in [
            (vec!["HEAD~", "HEAD"], "Diff HEAD~ HEAD (repo)"),
            (vec![], "Diff (repo)"),
            (vec!["--cached"], "Diff --cached (repo)"),
            (
                vec!["--stat", "HEAD~", "HEAD", "--", "tracked.txt"],
                "Diff --stat HEAD~ HEAD -- tracked.txt (repo)",
            ),
        ] {
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            let mut app = load_diff_app(&args).unwrap();
            assert_eq!(app.terminal_title(root), expected);
            app.bottom();
            assert_eq!(app.terminal_title(root), expected);
            app.follow_reference("HEAD");
            assert_eq!(app.terminal_title(root), "Log HEAD (repo)");
            app.reference_back();
            assert_eq!(app.terminal_title(root), expected);
        }
    }

    #[test]
    fn diff_opens_requested_changes_standalone() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        let cached = ["--cached".to_owned()];
        assert!(load_diff_app(&[]).unwrap().commits.is_empty());
        assert!(load_diff_app(&cached).unwrap().commits.is_empty());
        fs::write("new.txt", "untracked\n").unwrap();
        assert!(load_log(&[]).unwrap().is_empty());
        assert_eq!(load_watch_log().unwrap()[0].kind, CommitKind::WorkingTree);
        let app = load_diff_app(&[]).unwrap();
        assert_eq!(app.mode, crate::app::Mode::Show);
        assert_eq!(app.commits[0].kind, CommitKind::Unstaged);
        assert!(app.show_text.contains("glog-lazy-untracked:"));
        git(&["add", "new.txt"]);
        assert!(load_diff_app(&[]).unwrap().commits.is_empty());
        assert_eq!(
            load_diff_app(&cached).unwrap().commits[0].kind,
            CommitKind::Staged
        );
        git(&["commit", "-qm", "first"]);
        assert!(load_diff_app(&[]).unwrap().commits.is_empty());
        assert!(load_diff_app(&cached).unwrap().commits.is_empty());
        fs::write("new.txt", "staged-content\n").unwrap();
        git(&["add", "new.txt"]);
        fs::write("new.txt", "unstaged-content\n").unwrap();
        for (args, kind, content) in [
            (&[][..], CommitKind::Unstaged, "unstaged-content"),
            (&cached[..], CommitKind::Staged, "staged-content"),
        ] {
            let mut app = load_diff_app(args).unwrap();
            assert_eq!(app.mode, crate::app::Mode::Show);
            assert_eq!(app.commits.len(), 1);
            assert_eq!(app.commits[0].kind, kind);
            assert!(crate::ansi::plain(&app.show_text).contains(content));
            // Direct diffs are standalone, like explicit comparisons.
            assert!(!app.has_log_view());
            assert!(app.pending_history.is_none());
            let original = app.show_text.clone();
            app.switch_mode();
            assert_eq!(app.mode, crate::app::Mode::Show);
            assert_eq!(app.show_text, original);
            for direction in [-1, 1] {
                assert!(!app.move_selection(direction));
                assert_eq!(app.commits.len(), 1);
                assert_eq!(app.commits[0].kind, kind);
            }
        }
        for (args, kind) in [
            (vec!["--stat"], CommitKind::Unstaged),
            (vec!["--stat", "--cached"], CommitKind::Staged),
            (vec!["--cached", "--stat"], CommitKind::Staged),
        ] {
            let summary =
                load_diff_app(&args.into_iter().map(str::to_owned).collect::<Vec<_>>()).unwrap();
            assert!(summary.show_stat);
            assert_eq!(summary.commits[0].kind, kind);
            assert!(summary
                .show_rows
                .iter()
                .any(|row| row.summary && row.folded));
            assert!(!summary
                .show_rows
                .iter()
                .any(|row| row.text.contains("diff --git")));
        }
        assert!(load_diff_app(&["HEAD".into()]).is_ok());
        assert!(load_diff_app(&["--watch".into()]).is_err());
    }

    #[test]
    fn single_commit_diff_previews_recorded_images_after_worktree_edits() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        let save_image = |color| {
            image::RgbaImage::from_pixel(2, 2, image::Rgba(color))
                .save("picture.png")
                .unwrap();
        };
        save_image([255, 0, 0, 255]);
        git(&["add", "."]);
        git(&["commit", "-qm", "red"]);
        let before = git(&["rev-parse", "HEAD:picture.png"]);
        save_image([0, 0, 255, 255]);
        git(&["commit", "-qam", "blue"]);
        let after = git(&["rev-parse", "HEAD:picture.png"]);
        save_image([0, 255, 0, 255]);

        for revision in ["HEAD^!", "HEAD^-", "HEAD^..HEAD"] {
            let mut app = load_diff_app(&[revision.into()]).unwrap();
            app.images.enabled = true;
            app.images.root = directory.path().to_owned();
            app.show_rows.clear();
            app.ensure_show_rows();
            let sources: Vec<_> = app
                .show_rows
                .iter()
                .filter_map(|row| row.preview.as_ref())
                .filter(|preview| preview.row == 0)
                .map(|preview| preview.source.clone())
                .collect();
            assert_eq!(sources, vec![
                crate::images::Source::Blob(directory.path().to_owned(), before.clone()),
                crate::images::Source::Blob(directory.path().to_owned(), after.clone()),
            ], "{revision} must preview the committed red and blue images, not the green working file");
        }
    }

    #[test]
    fn diff_compares_revisions_paths_and_image_sources() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        let open = |args: &[&str]| {
            load_diff_app(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>()).unwrap()
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        fs::write("note.txt", "base\n").unwrap();
        fs::write("picture.png", b"base\0image").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        git(&["tag", "base"]);
        git(&["checkout", "-qb", "left"]);
        fs::write("note.txt", "left\n").unwrap();
        fs::write("picture.png", b"left\0image").unwrap();
        git(&["commit", "-qam", "left"]);
        git(&["checkout", "-qb", "right", "base"]);
        fs::write("note.txt", "right\n").unwrap();
        fs::write("picture.png", b"right\0image").unwrap();
        fs::write("--stat", "flag-named path\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "right"]);
        fs::write("note.txt", "index\n").unwrap();
        fs::write("picture.png", b"index\0image").unwrap();
        git(&["add", "."]);
        fs::write("note.txt", "worktree\n").unwrap();
        fs::write("picture.png", b"worktree\0image").unwrap();
        fs::write("untracked.txt", "untracked\n").unwrap();

        for (args, before, after, worktree) in [
            (vec!["left.."], "left", "right", false),
            (vec!["..left"], "right", "left", false),
            (vec!["left..right"], "left", "right", false),
            (vec!["left", "right"], "left", "right", false),
            (vec!["left...right"], "base", "right", false),
            (vec!["left..."], "base", "right", false),
            (vec!["...left"], "base", "left", false),
            (vec!["left^!"], "base", "left", false),
            (vec!["right^-"], "base", "right", false),
            (vec!["right^@"], "base", "worktree", true),
            (vec!["base^!"], "base", "worktree", true),
            (vec!["base^@"], "index", "worktree", true),
            (vec!["left"], "left", "worktree", true),
            (vec!["--cached", "left"], "left", "index", false),
        ] {
            let mut app = open(&args);
            let patch = crate::ansi::plain(&app.show_text);
            assert!(patch.contains(&format!("-{before}\n")), "{args:?}: {patch}");
            assert!(patch.contains(&format!("+{after}\n")), "{args:?}: {patch}");
            assert!(!patch.contains("untracked.txt"));
            assert_eq!(app.commits[0].kind, CommitKind::Comparison { worktree });
            // Enabling previews must select historical blobs for commit/index
            // comparisons and the current file only for worktree comparisons.
            app.images.enabled = true;
            app.images.root = directory.path().to_owned();
            app.show_rows.clear();
            app.ensure_show_rows();
            let previews: Vec<_> = app
                .show_rows
                .iter()
                .filter_map(|row| row.preview.as_ref())
                .collect();
            assert!(!previews.is_empty());
            assert_eq!(
                previews
                    .iter()
                    .any(|preview| matches!(preview.source, crate::images::Source::File(..))),
                worktree
            );
            assert!(!app.has_log_view());
            assert!(app.pending_history.is_none());
            let original = app.show_text.clone();
            app.switch_mode();
            assert_eq!(app.mode, crate::app::Mode::Show);
            assert_eq!(app.show_text, original);
        }
        let mut summary = open(&["left..right", "--stat", "--", "note.txt"]);
        assert!(summary.show_stat);
        assert!(!summary.show_text.contains("picture.png"));
        assert!(summary
            .show_rows
            .iter()
            .any(|row| row.summary && row.folded));
        summary.show_cursor = summary
            .show_rows
            .iter()
            .position(|row| row.summary)
            .unwrap();
        summary.toggle_show_file();
        assert!(summary
            .show_rows
            .iter()
            .any(|row| crate::ansi::plain(&row.text).contains("+right")));
        let named_flag = open(&["base..right", "--", "--stat"]);
        assert!(!named_flag.show_stat);
        assert!(named_flag.show_text.contains("flag-named path"));
        assert!(open(&["left..left"]).commits.is_empty());
        assert!(open(&["left..right", "--", "missing.txt"])
            .commits
            .is_empty());
        assert!(open(&["--", "missing.txt"]).commits.is_empty());
        assert!(open(&["--", "untracked.txt"])
            .show_text
            .contains("glog-lazy-untracked:"));
        assert!(
            crate::ansi::plain(&open(&["--cached", "--", "note.txt"]).show_text).contains("+index")
        );
        assert!(!open(&["--cached", "--", "note.txt"])
            .show_text
            .contains("picture.png"));
        // Like git diff, paths may follow revisions without a separator.
        for (args, before, after) in [
            (vec!["note.txt"], "index", "worktree"),
            (vec!["--cached", "note.txt"], "right", "index"),
            (vec!["left", "right", "note.txt"], "left", "right"),
        ] {
            let patch = crate::ansi::plain(&open(&args).show_text);
            assert!(patch.contains(&format!("-{before}\n")), "{args:?}: {patch}");
            assert!(patch.contains(&format!("+{after}\n")), "{args:?}: {patch}");
            assert!(!patch.contains("picture.png"), "{args:?}: {patch}");
        }
        let summary = open(&["left..right", "--stat", "note.txt"]);
        assert!(summary.show_stat);
        assert!(!summary.show_text.contains("picture.png"));
        assert_eq!(
            open(&["left", "right", "note.txt"]).commits[0].subject,
            "Diff left right"
        );
        let mut navigation = open(&["left..right"]);
        assert!(!navigation.move_selection(1));
        assert!(!navigation.move_selection(-1));
        assert_eq!(
            navigation.commits[navigation.selected].subject,
            "Diff left..right"
        );
        for args in [
            vec!["missing"],
            vec!["--watch"],
            vec!["left", "right", "base"],
            vec!["--cached", "left", "right"],
            vec!["left..right", "note.txt", "--stat"],
            vec!["left..right", "missing.txt"],
        ] {
            assert!(
                load_diff_app(&args.into_iter().map(str::to_owned).collect::<Vec<_>>()).is_err()
            );
        }
    }

    #[test]
    fn merge_range_compares_as_a_combined_diff() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        fs::write("note.txt", "base\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        git(&["checkout", "-qb", "side"]);
        fs::write("side.txt", "side\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "side"]);
        git(&["checkout", "-q", "-"]);
        fs::write("main.txt", "main\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "main"]);
        git(&["merge", "-q", "--no-edit", "side"]);
        // Git diffs a merge's M^! against each parent, so neither parent
        // alone is the old side.
        assert_eq!(comparison_sides(&["HEAD^!".to_owned()], None), Ok(None));
    }

    #[test]
    fn cached_comparison_without_revisions_reads_head_as_loaded() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        let git = |args: &[&str]| {
            let output = succeed(&mut git_command(args));
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        fs::write("note.txt", "base\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        let head = git(&["rev-parse", "HEAD"]);
        // A root commit's HEAD^@ resolves to nothing, leaving HEAD as the old
        // side, which must not move with later commits.
        let options = ["--cached".to_owned(), "HEAD^@".to_owned()];
        assert_eq!(
            comparison_sides(&options, None),
            Ok(Some((Some(Version::Revision(head)), Version::Index)))
        );
    }

    #[test]
    fn loads_format_metadata_with_git_date_options() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        succeed(&mut git_command(&["init", "-q"]));
        succeed(
            git_command(&["commit", "--allow-empty", "-qm", "A subject"])
                .env("GIT_AUTHOR_NAME", "Alice")
                .env("GIT_AUTHOR_EMAIL", "alice@example.com")
                .env("GIT_COMMITTER_NAME", "Alice")
                .env("GIT_COMMITTER_EMAIL", "alice@example.com")
                .env("GIT_AUTHOR_DATE", "2001-09-14T12:00:00+03:00")
                .env("GIT_COMMITTER_DATE", "2001-09-14T12:00:00+03:00"),
        );
        // When no setting is inherited, verify the fallback in two timezones
        // without changing the test process's environment.
        let read_date = |args: &[String], timezone: &str| {
            let output = log_command(args, None, None)
                .unwrap()
                .env("TZ", timezone)
                .output()
                .unwrap();
            assert!(output.status.success());
            parse_log(&String::from_utf8_lossy(&output.stdout)).unwrap()[0]
                .author_date
                .clone()
        };
        let configured_date = git_command(&["config", "--get", "log.date"])
            .output()
            .unwrap();
        if configured_date.status.code() == Some(1) {
            assert_eq!(read_date(&[], "UTC0"), "2001-09-14 09:00");
            assert_eq!(read_date(&[], "EST5"), "2001-09-14 04:00");
        }
        succeed(&mut git_command(&["config", "log.date", "format:%Y/%m/%d"]));
        assert_eq!(read_date(&[], "UTC0"), "2001/09/14");
        assert_eq!(
            read_date(&["--date".into(), "short".into()], "UTC0"),
            "2001-09-14"
        );
        assert!(read_date(&["--relative-date".into()], "UTC0").contains("ago"));
        let (format, _, args) = crate::log_format::parse_args(&[
            "--pretty=format:%h %ad (%an) %s".into(),
            "--date=short".into(),
        ])
        .unwrap();
        let commits = load_log(&args).unwrap();
        let commit = &commits[0];
        assert_eq!(commit.author, "Alice");
        assert_eq!(commit.author_email, "alice@example.com");
        assert_eq!(commit.author_date, "2001-09-14");
        assert_eq!(
            format.text(commit),
            format!("{} 2001-09-14 (Alice) A subject", commit.short_hash)
        );
        assert_eq!(
            load_log(&["--date=format:%Y".into()]).unwrap()[0].author_date,
            "2001"
        );
    }

    #[test]
    fn multiline_dates_report_an_error_instead_of_hiding_commits() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["commit", "--allow-empty", "-qm", "Visible commit"]);

        for date in ["format:%Y%n%m", "format:%Y\n%m", "format:%Y\r%m"] {
            let error = load_log(&[format!("--date={date}")]).unwrap_err();
            assert!(error.contains("one line"), "{error}");
            succeed(&mut git_command(&["config", "log.date", date]));
            for options in [vec![], vec!["--oneline".into()]] {
                let (_, _, args) = crate::log_format::parse_args(&options).unwrap();
                let error = load_log(&args).unwrap_err();
                assert!(error.contains("one line"), "{error}");
            }
            let error = load_show_app(&[])
                .err()
                .expect("Show must reject multiline dates");
            assert!(error.contains("one line"), "{error}");

            // A valid explicit option still overrides the invalid configuration.
            let commits = load_log(&["--date=short".into()]).unwrap();
            assert_eq!(commits.len(), 1);
            assert_eq!(commits[0].subject, "Visible commit");
        }
    }

    #[test]
    fn codex_noreply_address_is_recognized_and_deduplicated() {
        for trailers in [
            vec!["Codex <noreply@openai.com>"],
            vec!["Codex <NOREPLY@OPENAI.COM>", "Codex <codex@openai.com>"],
        ] {
            assert_eq!(
                Collaborators::parse(&trailers.join(&COAUTHOR.to_string()), "yairchu@gmail.com"),
                Collaborators {
                    codex: true,
                    claude: false,
                    gemini: false,
                    copilot: false,
                    others: 0,
                    agent_trailers: trailers.into_iter().map(str::to_owned).collect(),
                }
            );
        }
    }

    #[test]
    fn copilot_autofix_coauthor_uses_an_agent_badge_in_log_and_show() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        let trailer = "Copilot Autofix powered by AI <175728472+Copilot@users.noreply.github.com>";
        git(&["init", "-q"]);
        git(&[
            "commit",
            "--allow-empty",
            "-qm",
            &format!("Update label for C++ ADAA settings in adaa.py\n\nCo-authored-by: {trailer}"),
        ]);
        let commit = load_log(&[]).unwrap().remove(0);
        assert_eq!(commit.collaborators.others, 0);
        assert_eq!(
            crate::log_format::coauthor_badge(&commit.collaborators)[1].content,
            "🤖"
        );
        assert!(crate::ansi::plain(&show(&commit, &[]).unwrap())
            .contains(&format!("    Co-authored-by: 🤖 {trailer}")));

        let repeated = [
            trailer,
            "Copilot <175728472+COPILOT@USERS.NOREPLY.GITHUB.COM>",
        ];
        let collaborators =
            Collaborators::parse(&repeated.join(&COAUTHOR.to_string()), "human@example.com");
        assert_eq!(
            crate::log_format::coauthor_badge(&collaborators)[1].content,
            "🤖"
        );
        let unrelated = Collaborators::parse("Copilot <human@example.com>", "author@example.com");
        assert_eq!(unrelated.others, 1);
        assert!(unrelated.agent_trailers.is_empty());
    }

    #[test]
    fn gemini_coauthors_use_exact_emails_and_share_one_agent_badge() {
        let recognized = [
            "Gemini CLI <GEMINI-CLI@GOOGLE.COM>",
            "gemini-code-assist[bot] <176961590+gemini-code-assist[bot]@users.noreply.github.com>",
        ];
        for trailer in recognized {
            let collaborators = Collaborators::parse(trailer, "human@example.com");
            assert!(collaborators.gemini);
            assert_eq!(collaborators.others, 0);
            assert_eq!(
                crate::log_format::coauthor_badge(&collaborators)[1].content,
                "✦"
            );
        }
        let trailers = [
            recognized[0],
            recognized[0],
            recognized[1],
            "Gemini <person@google.com>",
            "Gemini <human@example.com>",
        ];
        let collaborators =
            Collaborators::parse(&trailers.join(&COAUTHOR.to_string()), "author@example.com");
        assert!(collaborators.gemini);
        assert_eq!(
            collaborators.others, 2,
            "names and company domains alone are not agent identities"
        );
        assert_eq!(
            crate::log_format::coauthor_badge(&collaborators)[1].content,
            "3"
        );
        assert_eq!(
            collaborators.agent_trailers,
            [recognized[0], recognized[0], recognized[1]]
        );
    }

    #[test]
    fn show_marks_gemini_trailers_in_blue_without_marking_quoted_credits() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        let message = "Gemini assistance\n\nQuoted credit:\nCo-authored-by: Gemini CLI <gemini-cli@google.com>\n\nActual credits:\n\nCo-authored-by: Gemini CLI <gemini-cli@google.com>\nCo-authored-by: Gemini Code Assist <176961590+gemini-code-assist[bot]@users.noreply.github.com>";
        git(&["init", "-q"]);
        git(&["commit", "--allow-empty", "-qm", message]);
        let commit = load_log(&[]).unwrap().remove(0);
        assert!(commit.collaborators.gemini);
        let text = show(&commit, &[]).unwrap();
        let plain = crate::ansi::plain(&text);
        assert!(plain.contains("    Co-authored-by: Gemini CLI <gemini-cli@google.com>"));
        assert!(plain.contains("    Co-authored-by: ✦ Gemini CLI <gemini-cli@google.com>"));
        assert!(plain.contains("    Co-authored-by: ✦ Gemini Code Assist <176961590+gemini-code-assist[bot]@users.noreply.github.com>"));
        assert_eq!(text.matches("\x1b[38;2;66;133;244m✦\x1b[m").count(), 2);
    }

    #[test]
    fn collaborator_identities_are_deduplicated_and_match_exact_emails() {
        let trailers = [
            "Codex <CODEX@OPENAI.COM>",
            "Codex <codex@openai.com>",
            "Claude Opus <noreply@anthropic.com>",
            "Claude Code <noreply@anthropic.com>",
            "Alice <ALICE@example.com>",
            "Bob <bob@example.com>",
            "Bob again <BOB@example.com>",
            "Codex <human@example.com>",
            "not an identity",
            "Missing close <missing@example.com",
        ]
        .join(&COAUTHOR.to_string());
        assert_eq!(
            Collaborators::parse(&trailers, "alice@example.com"),
            Collaborators {
                codex: true,
                claude: true,
                gemini: false,
                copilot: false,
                others: 2,
                agent_trailers: [
                    "Codex <CODEX@OPENAI.COM>",
                    "Codex <codex@openai.com>",
                    "Claude Opus <noreply@anthropic.com>",
                    "Claude Code <noreply@anthropic.com>",
                ]
                .map(str::to_owned)
                .into(),
            }
        );
        assert_eq!(
            Collaborators::parse("", "alice@example.com"),
            Collaborators::default()
        );
    }

    #[test]
    fn loads_coauthor_trailers_without_turning_message_text_into_graph_rows() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        succeed(&mut git_command(&["init", "-q"]));
        for message in [
            "Mentions only\n\nThis discusses Codex and Claude Code without crediting either.",
            "Collaborative change\n\nCo-authored-by: Codex <codex@openai.com>\nco-authored-by: Claude Code <noreply@anthropic.com>\nCo-authored-by: Bob <bob@example.com>\nCo-authored-by: Bob again <BOB@example.com>\nCo-authored-by: Alice <alice@example.com>\nReviewed-by: Other <other@example.com>",
        ] {
            succeed(
                git_command(&["commit", "--allow-empty", "-qm", message])
                    .env("GIT_AUTHOR_NAME", "Alice")
                    .env("GIT_AUTHOR_EMAIL", "alice@example.com")
                    .env("GIT_COMMITTER_NAME", "Alice")
                    .env("GIT_COMMITTER_EMAIL", "alice@example.com"),
            );
        }
        let commits = load_log(&[]).unwrap();
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].subject, "Collaborative change");
        assert_eq!(
            commits[0].collaborators,
            Collaborators {
                codex: true,
                claude: true,
                gemini: false,
                copilot: false,
                others: 1,
                agent_trailers: [
                    "Codex <codex@openai.com>",
                    "Claude Code <noreply@anthropic.com>",
                ]
                .map(str::to_owned)
                .into(),
            }
        );
        assert_eq!(commits[1].collaborators, Collaborators::default());
        assert!(commits.iter().all(|commit| commit.graph.len() == 1));
    }

    #[test]
    fn loads_log_for_a_path_without_a_separator() {
        let directory = TestDirectory::new();
        let _guard = CurrentDirGuard::enter(directory.path());
        succeed(&mut git_command(&["init", "-q"]));
        for name in ["a.txt", "b.txt"] {
            std::fs::write(name, name).unwrap();
            succeed(&mut git_command(&["add", name]));
            succeed(
                git_command(&["commit", "-qm", name])
                    .env("GIT_AUTHOR_NAME", "Alice")
                    .env("GIT_AUTHOR_EMAIL", "alice@example.com")
                    .env("GIT_COMMITTER_NAME", "Alice")
                    .env("GIT_COMMITTER_EMAIL", "alice@example.com"),
            );
        }
        let commits = load_log(&["a.txt".into()]).unwrap();
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].subject, "a.txt");
    }

    #[test]
    fn parses_full_identity_and_graph_lines() {
        let input = "|\\\n* \u{1e}abcdef\u{1f}abcdef0\u{1f}HEAD -> main\u{1f}Alice\u{1f}alice@example.com\u{1f}2026-09-14\u{1f}\u{1f}123456\u{1f}>HEAD\u{1f}hello\n| * \u{1e}123456\u{1f}1234567\u{1f}\u{1f}Bob\u{1f}bob@example.com\u{1f}2026-09-13\u{1f}\u{1f}\u{1f}>HEAD\u{1f}world\n";
        let commits = parse_log(input).unwrap();
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].hash, "abcdef");
        assert_eq!(commits[0].graph, ["|\\", "* "]);
        assert_eq!(commits[1].subject, "world");
    }

    #[test]
    fn parses_empty_output() {
        assert!(parse_log("").unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn pipes_input_larger_than_the_pipe_buffers() {
        let input = b"x\n".repeat(512 * 1024);
        let input_len = input.len();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(pipe_through(&mut Command::new("cat"), &input));
        });
        let output = receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("pipe_through deadlocked");
        assert_eq!(output.unwrap().len(), input_len);
    }

    #[test]
    fn formats_untracked_binary_without_running_git_diff() {
        let repository = TestDirectory::new();
        fs::write(repository.path().join("generated.bin"), b"header\0payload").unwrap();
        let _current_dir = CurrentDirGuard::enter(repository.path());
        let mut output = Vec::new();

        assert!(untracked_regular_file_diff(
            std::path::Path::new("generated.bin"),
            std::path::Path::new("generated.bin"),
            &mut output
        )
        .unwrap());
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("diff --git a/generated.bin b/generated.bin"));
        assert!(output.contains("new file mode 100644"));
        assert!(output.contains("Binary files /dev/null and b/generated.bin differ"));
    }

    #[test]
    fn enabling_watch_preserves_log_revisions_paths_and_selection() {
        use crate::app::{App, WatchSource};
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        fs::write("source", "base\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        let args = vec!["main".into(), "--".into(), "source".into()];
        let mut app = App::new(load_log(&args).unwrap());
        app.watch_source = Some(WatchSource::log(args));
        crate::input::handle(
            Event::Key(KeyEvent::new(KeyCode::Char('W'), KeyModifiers::SHIFT)),
            &mut app,
        );
        assert!(app.watch);
        assert!(app.poll_watch());
        assert_eq!(app.commits[app.selected].hash, base);
        assert_eq!(app.commits.len(), 1);
        fs::write("other", "unrelated\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "other file"]);
        assert!(app.poll_watch());
        assert_eq!(app.commits.len(), 1);
        fs::write("source", "updated\n").unwrap();
        git(&["commit", "-qam", "source update"]);
        assert!(app.poll_watch());
        assert_eq!(app.commits.len(), 2);
        assert_eq!(app.commits[app.selected].hash, base);
        git(&["checkout", "-qb", "other-branch"]);
        fs::write("source", "other branch\n").unwrap();
        git(&["commit", "-qam", "other branch update"]);
        assert!(app.poll_watch());
        assert_eq!(app.commits.len(), 2);
        assert!(app
            .commits
            .iter()
            .all(|commit| commit.subject != "other branch update"));

        // Default HEAD sessions acquire the Working tree row when W is enabled,
        // keeping the selected historical commit and allowing W to freeze it.
        let mut default = App::new(load_log(&[]).unwrap());
        let selected = default.commits[0].hash.clone();
        default.watch_source = Some(WatchSource::log(Vec::new()));
        default.toggle_watch();
        assert!(default.poll_watch());
        assert_eq!(default.commits[0].kind, CommitKind::WorkingTree);
        assert_eq!(default.commits[default.selected].hash, selected);
        default.toggle_watch();
        assert!(!default.poll_watch());
    }

    #[test]
    fn watch_reports_a_persistent_refresh_failure_once() {
        use crate::app::{App, WatchSource};

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "root"]);
        let mut app = App::new(load_watch_log().unwrap());
        app.watch_source = Some(WatchSource::log(Vec::new()));
        app.toggle_watch();
        assert!(app.poll_watch());
        fs::remove_dir_all(".git").unwrap();
        assert!(app.poll_watch());
        assert!(app
            .status
            .as_deref()
            .unwrap()
            .starts_with("Watch refresh failed"));
        app.status = None;
        assert!(!app.poll_watch());
        assert_eq!(app.status, None);
    }

    #[test]
    fn watch_retries_a_failed_load_while_the_refs_are_unchanged() {
        use crate::app::{App, WatchSource};
        use std::time::{Duration, Instant};

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "root"]);
        let root = git(&["rev-parse", "HEAD"]);
        let mut app = App::new(load_log(&[]).unwrap());
        app.set_watch_source(WatchSource::log(vec!["main".into()]), None);
        app.toggle_watch();
        assert!(app.poll_watch());
        git(&["commit", "-q", "--allow-empty", "-m", "child"]);
        // Loading fails, as while another Git command repacks objects.
        let object = format!(".git/objects/{}/{}", &root[..2], &root[2..]);
        fs::rename(&object, "object-elsewhere").unwrap();
        assert!(app.poll_watch());
        assert!(app.status.is_some());
        fs::rename("object-elsewhere", &object).unwrap();
        assert!(!app.poll_watch());
        assert!(app.poll_watch_at(Instant::now() + Duration::from_secs(60)));
        assert_eq!(app.status, None);
        assert_eq!(app.commits.len(), 2);
    }

    #[test]
    fn watched_logs_of_head_without_paths_show_the_working_tree() {
        use crate::app::WatchSource;

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "root"]);
        let shows = |args: &[&str]| {
            let source = WatchSource::log(args.iter().map(|&arg| arg.into()).collect());
            let commits = source.load(None).unwrap();
            commits
                .first()
                .is_some_and(|commit| commit.kind == CommitKind::WorkingTree)
        };
        for args in [
            &[][..],
            &["--date=short"],
            &["-n", "5"],
            &["--author", "nobody"],
            &["--graph"],
        ] {
            assert!(shows(args), "{args:?}");
        }
        // The working tree's changes may lie outside the paths.
        for args in [
            &["main"][..],
            &["--all"],
            &["--graph", "main"],
            &["--", "src"],
            &["main", "--", "src"],
        ] {
            assert!(!shows(args), "{args:?}");
        }
    }

    #[test]
    fn subjects_leave_out_the_graph_that_git_draws_before_a_patch() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "base"]);
        git(&["checkout", "-qb", "side"]);
        fs::write("side.txt", "side\n").unwrap();
        git(&["add", "side.txt"]);
        git(&["commit", "-qm", "side"]);
        git(&["checkout", "-q", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "main"]);
        git(&["merge", "-q", "-m", "merge", "side"]);
        let commits = load_log(&["-p".into()]).unwrap();
        let mut subjects: Vec<_> = commits.iter().map(|c| c.subject.as_str()).collect();
        subjects.sort_unstable();
        assert_eq!(subjects, ["base", "main", "merge", "side"]);
    }

    #[test]
    fn working_tree_probe_does_not_walk_history() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "root"]);
        let root = git(&["rev-parse", "HEAD"]);
        git(&["commit", "-q", "--allow-empty", "-m", "child"]);
        // Walking now fails, so only a probe that lists no commits succeeds.
        fs::remove_file(format!(".git/objects/{}/{}", &root[..2], &root[2..])).unwrap();
        for args in [
            &["-n", "5"][..],
            &["--max-count=5", "--", "src"],
            &["--grep", "--end-of-options", "-n", "5"],
        ] {
            let args: Vec<String> = args.iter().map(|&arg| arg.into()).collect();
            assert!(log_probe(&[], &[], &args), "{args:?}");
        }
    }

    #[test]
    fn watch_reports_a_failure_to_read_the_starting_state() {
        use crate::app::{App, WatchSource};

        let mut app = App::new(Vec::new());
        app.watch = true;
        app.set_watch_source(WatchSource::log(Vec::new()), Some(Err("broken".into())));
        assert_eq!(app.status.as_deref(), Some("Watch refresh failed: broken"));
    }

    #[test]
    fn reverse_does_not_consume_arguments_after_end_of_options() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        for subject in ["older --end-of-options", "newer --end-of-options"] {
            git(&["commit", "-q", "--allow-empty", "-m", subject]);
        }

        let invalid = ["--end-of-options", "--reverse"].map(str::to_owned);
        assert!(
            load_log(&invalid).is_err(),
            "Git must see the trailing --reverse"
        );

        for valid in [
            &["--reverse", "--end-of-options", "HEAD"][..],
            &["--grep", "--end-of-options", "--reverse"],
        ] {
            let args: Vec<_> = valid.iter().map(|arg| (*arg).to_owned()).collect();
            let commits = load_log(&args).unwrap();
            let subjects: Vec<_> = commits
                .iter()
                .map(|commit| commit.subject.as_str())
                .collect();
            assert_eq!(
                subjects,
                ["older --end-of-options", "newer --end-of-options"],
                "{valid:?}"
            );
        }
    }

    #[test]
    fn reversed_watch_lists_the_working_tree_after_the_newest_commit() {
        let repository = TestDirectory::new();
        let git = |args: &[&str]| {
            succeed(git_command(args).current_dir(repository.path()));
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["commit", "-q", "--allow-empty", "-m", "older"]);
        git(&["commit", "-q", "--allow-empty", "-m", "newer"]);
        let _current_dir = CurrentDirGuard::enter(repository.path());
        let worktree = Worktree::current().unwrap();
        let reversed = ["--reverse".to_owned()];
        let loaded = load_log_with_working_tree(&reversed, &worktree, &Cancel::default()).unwrap();
        let subjects: Vec<_> = loaded.commits.iter().map(|c| c.subject.as_str()).collect();
        assert_eq!(subjects, ["older", "newer", "Working tree · Clean"]);
    }

    #[test]
    fn loads_log_and_show_from_a_repository() {
        let repository = TestDirectory::new();
        let git = |args: &[&str]| {
            succeed(git_command(args).current_dir(repository.path()));
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        fs::write(repository.path().join("note.txt"), "hello\n").unwrap();
        git(&["add", "note.txt"]);
        git(&["commit", "-qm", "first subject"]);

        let _current_dir = CurrentDirGuard::enter(repository.path());
        let commits = load_log(&[]).unwrap();
        let shown = show(&commits[0], &[]).unwrap();
        let clean_item = load_watch_log().unwrap().remove(0);
        assert_eq!(clean_item.kind, CommitKind::WorkingTree);
        assert_eq!(clean_item.subject, "Working tree · Clean");
        let clean_fingerprint = watch_fingerprint().unwrap();

        git(&["branch", "watch-test"]);
        let ref_fingerprint = watch_fingerprint().unwrap();
        assert_ne!(clean_fingerprint, ref_fingerprint);

        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].subject, "first subject");
        assert_eq!(commits[0].hash.len(), 40);
        assert!(shown.contains("note.txt"));
        assert!(shown.contains("hello"));

        fs::write(repository.path().join("note.txt"), "staged\n").unwrap();
        git(&["add", "note.txt"]);
        fs::write(repository.path().join("note.txt"), "unstaged\n").unwrap();
        fs::write(repository.path().join("new.txt"), "untracked\n").unwrap();

        let dirty_fingerprint = watch_fingerprint().unwrap();
        assert_ne!(ref_fingerprint, dirty_fingerprint);
        fs::write(repository.path().join("new.txt"), "UNTRACKED LONGER\n").unwrap();
        assert_ne!(dirty_fingerprint, watch_fingerprint().unwrap());
        let ordinary = load_log(&[]).unwrap();
        assert_eq!(ordinary.len(), 1);
        assert_eq!(ordinary[0].kind, CommitKind::Revision);
        let watched = load_watch_log().unwrap();
        assert_eq!(watched.len(), 2);
        assert_eq!(watched[0].kind, CommitKind::WorkingTree);
        assert_eq!(
            watched[0].subject,
            "Working tree · 1 changed file · 1 untracked file"
        );
        assert_eq!(watched[0].hash, clean_item.hash);
        let mut watched_app = crate::app::App::new(watched.clone());
        watched_app.watch = true;
        watched_app.switch_mode();
        assert_eq!(watched_app.mode, crate::app::Mode::Status);
        watched_app.switch_mode();
        assert_eq!(watched_app.mode, crate::app::Mode::Log);
        assert_eq!(watched_app.selected, 0);
        watched_app.replace_commits(vec![clean_item.clone(), watched[1].clone()]);
        assert_eq!(
            watched_app.commits[watched_app.selected].hash,
            clean_item.hash
        );
        assert_eq!(watched[1].kind, CommitKind::Revision);
        let commits = working_tree_entries().unwrap();
        assert_eq!(commits[0].kind, CommitKind::Unstaged);
        assert_eq!(commits[1].kind, CommitKind::Staged);
        assert!(show(&commits[0], &[])
            .unwrap()
            .contains("glog-lazy-untracked:"));
        assert!(show_untracked(std::path::Path::new("new.txt"))
            .unwrap()
            .contains("UNTRACKED LONGER"));
        assert!(show(&commits[1], &[]).unwrap().contains("staged"));

        let mut app = crate::app::App::new(commits.clone());
        app.mode = crate::app::Mode::Show;
        app.load_show();
        assert!(!app.show_text.contains("UNTRACKED"));
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.folded && row.text.contains("new.txt"))
            .unwrap();
        app.toggle_show_file();
        assert!(app.show_text.contains("UNTRACKED"));

        let explicit = load_log(&["HEAD".to_owned()]).unwrap();
        assert_eq!(explicit.len(), 1);
        assert_eq!(explicit[0].kind, CommitKind::Revision);
    }
}
