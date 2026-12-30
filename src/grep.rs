//! Structured text matches, grouped by source, folder, and file.
use crate::{
    ansi,
    app::{App, History, Mode, WatchSource},
    git,
    github_search::Location,
    keys::{self, Keymap},
    pager::PagerView,
    print::{self, ColorWhen},
};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::Paragraph,
    Frame,
};
use std::{
    collections::{hash_map::DefaultHasher, BTreeMap, BTreeSet, HashMap, HashSet},
    hash::{Hash, Hasher},
    sync::mpsc,
};

#[derive(Clone, Debug)]
enum Source {
    Worktree,
    Index,
    Revision { label: String, hash: String },
    Github(String),
}
impl Source {
    fn label(&self) -> &str {
        match self {
            Self::Worktree => "",
            Self::Index => "Index",
            Self::Revision { label, .. } => label,
            Self::Github(label) => label,
        }
    }
}
#[derive(Debug)]
pub(crate) struct Hit {
    location: Location,
    text: Line<'static>,
}

impl Hit {
    pub(crate) fn new(location: Location, text: &str) -> Self {
        Self {
            location,
            text: ansi::parse_line(text),
        }
    }

    fn highlight(&mut self, colored: &str) {
        let mut line = ansi::parse_line(colored);
        // Drop the diff's leading context space.
        if let Some(first) = line.spans.first_mut() {
            if let Some(source) = first.content.strip_prefix(' ') {
                first.content = source.to_owned().into();
            }
        }
        if line.to_string() != self.text.to_string().trim_end_matches('\r') {
            return;
        }
        let mut start = 0;
        let emphasis = self.text.spans.iter().filter_map(|span| {
            let range = start..start + span.content.len();
            start = range.end;
            (span.style != Style::default()).then_some((range, span.style))
        });
        self.text = ansi::style_ranges(line, emphasis);
    }
}

#[derive(Debug)]
enum FileTarget {
    Local(crate::editor::Source),
    Github(crate::github_search::File),
}
#[derive(Debug)]
struct File {
    source: usize,
    path: Vec<u8>,
    extension: Vec<u8>,
    target: FileTarget,
    hits: Vec<Hit>,
    number_width: usize,
}
#[derive(Clone, Debug)]
enum Kind {
    Source(usize),
    Directory(String),
    File(usize),
    Match { file: usize, hit: usize },
}
#[derive(Debug)]
struct Node {
    kind: Kind,
    parent: Option<usize>,
    children: Vec<usize>,
}
#[derive(Clone, Copy, Debug)]
struct Row {
    node: usize,
    depth: usize,
}
#[derive(Clone, Debug)]
pub enum Action {
    Fold,
    FoldAll,
    HideExtension,
    Reset,
    Extension(Vec<u8>),
}

pub struct View {
    pub(crate) file_list: bool,
    /// The label of the button that shows all extensions.
    pub(crate) clear_button: String,
    repository: Option<git::Repository>,
    sources: Vec<Source>,
    files: Vec<File>,
    nodes: Vec<Node>,
    roots: Vec<usize>,
    rows: Vec<Row>,
    counts: Vec<(usize, usize)>, // visible files and matches beneath each node
    collapsed: HashSet<usize>,
    /// Set by folding all, so groups that streamed results make foldable
    /// arrive folded like the rest.
    fold_all: bool,
    hidden: BTreeSet<Vec<u8>>,
    /// Files per extension, for the filter controls.
    extensions: BTreeMap<Vec<u8>, usize>,
    pub cursor: usize,
    pub offset: usize,
    pub height: usize,
    pub horizontal: usize,
    path_cursor: crate::path_groups::Cursor,
    path_pan: usize,
    reveal_path: bool,
    origin: u16,
    buttons: Vec<(Rect, Action)>,
    fold_buttons: Vec<(Rect, usize)>,
    /// Tree nodes of each source and directory, for adding files.
    directories: BTreeMap<(usize, Vec<u8>), usize>,
    /// Each file's index and header node, by source and path.
    file_nodes: HashMap<(usize, Vec<u8>), (usize, usize)>,
    pub(crate) color: bool,
    /// Files whose syntax colors were requested.
    highlighted: usize,
    highlighting: Option<Highlighting>,
    search: Option<Search>,
}

/// The spans of a row's line that show its path.
struct PathLayout {
    marker: usize,
    /// Each component's span and node.
    components: Vec<(usize, usize)>,
}

/// Where each span of a line starts, and where the last ends, in display
/// columns and in bytes.
fn span_offsets(line: &Line) -> Vec<(usize, usize)> {
    let mut offsets = vec![(0, 0)];
    for span in &line.spans {
        let &(columns, bytes) = offsets.last().unwrap();
        offsets.push((columns + span.width(), bytes + span.content.len()));
    }
    offsets
}

struct Arguments {
    git: Vec<String>,
    sources: Vec<Source>,
    color: bool,
    query: Option<String>,
}

enum PatternOption {
    Expression,
    File,
}

/// The options before the pattern or revisions.
struct Options {
    git: Vec<String>,
    /// How many arguments they take up.
    len: usize,
    cached: bool,
    has_pattern: bool,
    restricted: bool,
    query: Option<String>,
    fixed: Option<bool>,
    color: ColorWhen,
}

/// The color setting among the arguments, which can also name patterns.
pub fn color_option(args: &[String]) -> Result<ColorWhen, String> {
    Ok(options(args)?.color)
}

fn options(args: &[String]) -> Result<Options, String> {
    let mut output = Vec::new();
    let mut cached = false;
    let mut has_pattern = false;
    let mut restricted = false;
    let mut query = None;
    let mut fixed = None;
    let mut color = ColorWhen::Unspecified;
    let mut index = 0;
    // Like Git, stop reading options at the first non-option argument.
    while let Some(arg) = args.get(index) {
        let mut takes_value = false;
        let mut pattern = None;
        let mut attached_value = None;
        if arg.starts_with("--") && arg != "--" {
            let name = arg.split_once('=').map_or(arg.as_str(), |(name, _)| name);
            match name {
                "--max-depth" | "--max-count" | "--threads" => takes_value = !arg.contains('='),
                "--cached" => cached = true,
                "--untracked" | "--exclude-standard" | "--no-exclude-standard" |
                "--recursive" | "--no-recursive" | "--all-match" | "--and" | "--or" |
                "--line-number" | "--null" | "--full-name" => {}
                "--not" | "--word-regexp" | "--invert-match" | "--ignore-case" => restricted = true,
                "--extended-regexp" | "--perl-regexp" | "--basic-regexp" => fixed = Some(false),
                "--fixed-strings" => fixed = Some(true),
                "--color" | "--no-color" => {
                    color = ColorWhen::from_arg(arg)
                        .ok_or_else(|| format!("unsupported grep option {arg:?}"))??;
                }
                _ => return Err(format!("unsupported grep option {arg:?}; use matching options such as -i, -w, -F, -e, --cached, or --untracked; glog supplies the results layout")),
            }
        } else if arg.starts_with('-') && arg != "-" && arg != "--" {
            for (offset, flag) in arg[1..].char_indices() {
                match flag {
                    'e' | 'f' | 'm' => {
                        pattern = match flag {
                            'e' => Some(PatternOption::Expression),
                            'f' => Some(PatternOption::File),
                            _ => None,
                        };
                        let suffix = &arg[1 + offset + flag.len_utf8()..];
                        takes_value = suffix.is_empty();
                        attached_value = (!takes_value).then_some(suffix);
                        break;
                    }
                    'E' | 'P' | 'G' => fixed = Some(false),
                    'F' => fixed = Some(true),
                    'i' | 'w' | 'v' => restricted = true,
                    'I' | 'n' | 'H' | 'z' | 'r' => {}
                    _ => return Err(format!("unsupported grep option {arg:?}; glog displays matching lines in a file tree")),
                }
            }
        } else if arg != "(" && arg != ")" {
            // "(" and ")" group Git's compound pattern expressions.
            break;
        }
        output.push(arg.clone());
        index += 1;
        let value = if takes_value {
            let value = args
                .get(index)
                .ok_or_else(|| format!("{arg} requires a value"))?;
            output.push(value.clone());
            index += 1;
            Some(value.as_str())
        } else {
            attached_value
        };
        if let Some(pattern) = pattern {
            // The pager accepts a single text query. Git alone interprets
            // compound expressions and pattern files.
            query = match pattern {
                PatternOption::Expression if !has_pattern => value.map(str::to_owned),
                _ => None,
            };
            has_pattern = true;
        }
    }
    Ok(Options {
        git: output,
        len: index,
        cached,
        has_pattern,
        restricted,
        query,
        fixed,
        color,
    })
}

/// Keep matching options and patterns intact, but reserve the output layout
/// for the tree. Pin commit revisions before grep so later ref moves cannot
/// make a result open a different version of its file.
fn arguments(args: &[String]) -> Result<Arguments, String> {
    let Options {
        git: mut output,
        len,
        cached,
        has_pattern,
        restricted,
        mut query,
        fixed,
        color,
    } = options(args)?;
    let mut sources = vec![match cached {
        true => Source::Index,
        false => Source::Worktree,
    }];
    let mut rest = &args[len..];
    if !has_pattern {
        // Before the positional pattern, -- only ends options.
        if let Some((separator, after)) = rest.split_first().filter(|(arg, _)| *arg == "--") {
            output.push(separator.clone());
            rest = after;
        }
        if let Some((pattern, after)) = rest.split_first() {
            output.push(pattern.clone());
            query = Some(pattern.clone());
            rest = after;
        }
    }
    // Like Git, the first argument naming no object starts the pathspecs,
    // even where a later path shares a ref's name.
    let revisions = rest.iter().take_while(|arg| *arg != "--");
    let separated = rest.iter().any(|arg| arg == "--");
    let objects = git::resolve_objects(revisions.map(String::as_str), None);
    for (position, arg) in rest.iter().enumerate() {
        let object = objects.get(arg.as_str());
        // Pass names Git rejects as ambiguous, whether between objects or,
        // without a --, with a path, through for Git to report.
        let kind = object
            .and_then(|object| object.kind.as_deref())
            .filter(|_| separated || !names_path(arg));
        let Some(kind) = kind else {
            output.extend(rest[position..].iter().cloned());
            break;
        };
        let Some(hash) = object.and_then(|object| object.commit.as_ref()) else {
            return Err(format!(
                "grep file navigation requires commit revisions, but {arg:?} names a {kind}"
            ));
        };
        // Git would repeat a commit's matches with the same prefix, so
        // revisions naming one commit share its source.
        let existing = sources.iter_mut().find_map(|source| match source {
            Source::Revision { label, hash: found } if found == hash => Some(label),
            _ => None,
        });
        if let Some(label) = existing {
            label.push_str(", ");
            label.push_str(arg);
        } else {
            output.push(hash.clone());
            sources.push(Source::Revision {
                label: arg.clone(),
                hash: hash.clone(),
            });
        }
    }
    Ok(Arguments {
        git: output,
        sources,
        color: color.or(print::session_color()).colors_view(),
        // Regexes can depend on source boundaries, and Git's case folding
        // depends on its locale. Both can diverge from pager searches.
        query: query.filter(|pattern| {
            !restricted
                && !pattern.is_empty()
                && !pattern.contains('\n')
                && (!pattern.contains(GIT_REGEX_SPECIAL) || fixed.unwrap_or_else(configured_fixed))
        }),
    })
}

/// Characters that can be special outside brackets in any of Git's basic,
/// extended or Perl regex syntaxes. Others, such as `-` or `#`, match
/// themselves in all of them.
const GIT_REGEX_SPECIAL: &[char] = &[
    '.', '[', ']', '\\', '*', '^', '$', '+', '?', '(', ')', '{', '}', '|',
];

fn configured_fixed() -> bool {
    git::read_command()
        .args(["config", "--get", "grep.patternType"])
        .output()
        .is_ok_and(|output| output.status.success() && output.stdout.trim_ascii() == b"fixed")
}

/// Whether `arg` names an existing path as Git checks it before calling a
/// revision ambiguous: `:/` names a path from the top level, `:!` and `:^`
/// a path to exclude, and either alone names every path.
fn names_path(arg: &str) -> bool {
    let path = if let Some(path) = arg.strip_prefix(":/") {
        match git::repository_root() {
            Ok(root) => root.join(path),
            Err(_) => return false,
        }
    } else {
        match arg.strip_prefix(":!").or_else(|| arg.strip_prefix(":^")) {
            Some("") => return true,
            Some(path) => path.into(),
            None => arg.into(),
        }
    };
    std::fs::symlink_metadata(path).is_ok()
}

pub fn load_app(args: &[String], cancel: &git::Cancel) -> Result<App, String> {
    let repository = git::Repository::main()?;
    let mut args = arguments(args)?;
    let query = args.query.take().map(|pattern| {
        crate::search::Query::text(pattern, crate::search::Case::Sensitive).for_grep()
    });
    let mut command = git::read_command();
    // The worker spawns Git; pin the directory glog was launched from, which
    // pathspecs are relative to.
    if let Ok(directory) = std::env::current_dir() {
        command.current_dir(directory);
    }
    let mut view = search(repository, args, command);
    // Wait for the first files, so that no matches and errors are reported
    // as before; the rest stream in while the view is shown.
    view.wait_for_files(cancel)?;
    Ok(grep_app(view, query))
}

pub(crate) struct LoadedQuote {
    view: View,
    phrase: String,
    context: String,
}

impl LoadedQuote {
    pub fn into_app(self) -> App {
        let mut app = grep_app(
            self.view,
            // Quotes match their exact text.
            Some(crate::search::Query::text(
                self.phrase,
                crate::search::Case::Sensitive,
            )),
        );
        app.context = self.context.into();
        app
    }
}

pub(crate) fn load_quote(
    repository: git::Repository,
    phrase: &str,
    revision: &str,
    cancel: &git::Cancel,
) -> Result<LoadedQuote, String> {
    let search = |revisions: &[String]| {
        let mut git = vec!["-F".into(), "-e".into(), phrase.into()];
        git.extend_from_slice(revisions);
        git.push("--".into());
        let sources = revisions
            .iter()
            .map(|hash| Source::Revision {
                label: hash.clone(),
                hash: hash.clone(),
            })
            .collect();
        let view = load(
            repository.clone(),
            Arguments {
                git,
                sources,
                color: false,
                query: None,
            },
            git::read_command_at(Some(&repository)),
            cancel,
        )?;
        Ok::<_, String>(LoadedQuote {
            view,
            phrase: phrase.into(),
            context: format!("grep {} · \"{phrase}\"", revisions.join(", ")),
        })
    };
    let result = search(&[revision.into()])?;
    if result.view.match_count() == 0 {
        // A filtered log can rewrite its graph parents to older visible commits.
        let output = git::output_cancellable(
            git::read_command_at(Some(&repository)).args([
                "rev-list",
                "--parents",
                "-n",
                "1",
                revision,
                "--",
            ]),
            cancel,
        )
        .map_err(|error| format!("could not read commit parents: {error}"))?;
        if !output.status.success() {
            return Err(git::stderr_message(
                "could not read commit parents",
                &output.stderr,
            ));
        }
        let parents: Vec<_> = String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .skip(1)
            .map(str::to_owned)
            .collect();
        if !parents.is_empty() {
            return search(&parents);
        }
    }
    Ok(result)
}

fn load(
    repository: git::Repository,
    args: Arguments,
    command: std::process::Command,
    cancel: &git::Cancel,
) -> Result<View, String> {
    let mut view = search(repository, args, command);
    // Build the tree once, rather than after each batch of files.
    let mut files = Vec::new();
    loop {
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        let (more, done) = view.receive(std::time::Duration::from_millis(50));
        files.extend(more);
        if let Some(result) = done {
            result?;
            break;
        }
    }
    view.extend(files);
    Ok(view)
}

/// Run Git grep in the background, adding each file to the view once all of
/// its matches have arrived.
fn search(
    repository: git::Repository,
    args: Arguments,
    mut command: std::process::Command,
) -> View {
    command
        .args([
            "-c",
            "color.grep.filename=",
            "-c",
            "color.grep.linenumber=",
            "-c",
            "color.grep.separator=",
        ])
        .args([
            "--no-pager",
            "grep",
            "-I",
            "--null",
            "--line-number",
            "--full-name",
            "--no-column",
            "--no-heading",
            "--no-break",
            "--no-recurse-submodules",
            "--color=always",
        ])
        .args(&args.git);
    let (sender, updates) = mpsc::channel();
    let cancel = git::Cancel::default();
    let worker_cancel = cancel.clone();
    let mut parser = Parser::new(repository.clone(), args.sources.clone());
    std::thread::spawn(move || {
        // `Err(None)` means the view stopped listening.
        let mut parsed: Result<(), Option<String>> = Ok(());
        let send = |files: Vec<File>| {
            if files.is_empty() || sender.send(Update::Files(files)).is_ok() {
                Ok(())
            } else {
                Err(None)
            }
        };
        let output = git::read_output_cancellable(&mut command, &worker_cancel, |stdout, _| {
            use std::io::BufRead;
            let mut reader = std::io::BufReader::new(stdout);
            parsed = (|| {
                loop {
                    let chunk = reader
                        .fill_buf()
                        .map_err(|e| Some(format!("could not read git grep: {e}")))?;
                    if chunk.is_empty() {
                        break;
                    }
                    let files = parser.feed(chunk).map_err(Some)?;
                    let length = chunk.len();
                    reader.consume(length);
                    send(files)?;
                }
                send(parser.finish().map_err(Some)?)
            })();
            if parsed.is_err() {
                // Stop Git so waiting for it cannot block on a full pipe.
                worker_cancel.cancel();
            }
            Ok(0)
        });
        let result = match (parsed, output) {
            (Err(None), _) => return,
            (Err(Some(error)), _) => Err(error),
            (Ok(()), Err(error)) => Err(format!("could not run git grep: {error}")),
            (Ok(()), Ok(output)) if !matches!(output.status.code(), Some(0 | 1)) => {
                Err(git::stderr_message("git grep failed", &output.stderr))
            }
            (Ok(()), Ok(_)) => Ok(()),
        };
        let _ = sender.send(Update::Done(result));
    });
    let mut view = View::from_files(Some(repository), args.sources, Vec::new());
    view.color = args.color;
    view.search = Some(Search { updates, cancel });
    view
}

enum Update {
    Files(Vec<File>),
    Done(Result<(), String>),
}

/// A running Git grep, stopped when the view no longer needs it.
struct Search {
    updates: mpsc::Receiver<Update>,
    cancel: git::Cancel,
}

impl Drop for Search {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Group Git grep's NUL-delimited records into files, releasing each file
/// once a record for another file shows that all of its matches arrived.
struct Parser {
    repository: git::Repository,
    sources: Vec<Source>,
    index_blobs: Option<Result<HashMap<Vec<u8>, String>, String>>,
    records: Records,
    current: Option<File>,
}

impl Parser {
    fn new(repository: git::Repository, sources: Vec<Source>) -> Self {
        Self {
            repository,
            sources,
            index_blobs: None,
            records: Records::default(),
            current: None,
        }
    }

    fn feed(&mut self, input: &[u8]) -> Result<Vec<File>, String> {
        let mut records = std::mem::take(&mut self.records);
        records.buffer.extend_from_slice(input);
        let mut files = Vec::new();
        while let Some([name, number, text]) = records.next() {
            let buffer = &records.buffer;
            self.record(&buffer[name], &buffer[number], &buffer[text], &mut files)?;
        }
        records.consume();
        self.records = records;
        Ok(files)
    }

    fn finish(mut self) -> Result<Vec<File>, String> {
        if !self.records.buffer.is_empty() {
            return Err("Malformed Git grep output".into());
        }
        Ok(self.current.take().into_iter().collect())
    }

    fn record(
        &mut self,
        name: &[u8],
        number: &[u8],
        text: &[u8],
        files: &mut Vec<File>,
    ) -> Result<(), String> {
        let line = std::str::from_utf8(number)
            .ok()
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .ok_or("Malformed Git grep line number")?;
        let mut source = 0;
        let mut path = name;
        for (index, candidate) in self.sources.iter().enumerate() {
            if let Source::Revision { hash, .. } = candidate {
                if let Some(rest) = name
                    .strip_prefix(hash.as_bytes())
                    .and_then(|rest| rest.strip_prefix(b":"))
                {
                    source = index;
                    path = rest;
                    break;
                }
            }
        }
        if !self
            .current
            .as_ref()
            .is_some_and(|file| file.source == source && file.path == path)
        {
            let target = FileTarget::Local(match &self.sources[source] {
                Source::Worktree => crate::editor::Source::Worktree,
                Source::Index => crate::editor::Source::Index(
                    self.index_blobs
                        .get_or_insert_with(|| index_blobs(&self.repository))
                        .as_ref()
                        .map_err(Clone::clone)
                        .and_then(|blobs| {
                            blobs.get(path).cloned().ok_or_else(|| {
                                "Could not resolve the matched file in the index".into()
                            })
                        }),
                ),
                Source::Revision { hash, .. } => crate::editor::Source::Revision(hash.clone()),
                Source::Github(_) => unreachable!("Git grep only has local sources"),
            });
            files.extend(self.current.replace(File {
                source,
                path: path.to_vec(),
                extension: extension(path),
                target,
                hits: Vec::new(),
                number_width: 1,
            }));
        }
        let file = self.current.as_mut().unwrap();
        file.number_width = file.number_width.max(line.to_string().len());
        file.hits.push(Hit::new(
            Location::Line(line),
            &String::from_utf8_lossy(text),
        ));
        Ok(())
    }
}

/// The pathspec matching the whole repository from any of its directories.
pub(crate) const EVERY_FILE: &str = ":/";

/// Whether these pathspecs list the whole repository.
fn lists_every_file(paths: &[String], repository: &git::Repository) -> bool {
    match paths {
        [] => std::env::current_dir().is_ok_and(|current| current == repository.directory()),
        [path] => path == EVERY_FILE,
        _ => false,
    }
}

pub(crate) fn load_files(args: &[String], cancel: &git::Cancel) -> Result<App, String> {
    let (mut paths, rest) = match args.iter().position(|arg| arg == "--") {
        Some(separator) => (args[..separator].to_vec(), &args[separator + 1..]),
        None => (args.to_vec(), &[][..]),
    };
    let before = paths.len();
    paths.retain(|arg| arg != "--watch");
    let watch = paths.len() != before;
    if paths.iter().any(|arg| arg.starts_with('-')) {
        return Err("usage: glog ls-files [--watch] [-- pathspec...]".into());
    }
    paths.extend_from_slice(rest);
    let repository = git::Repository::main()?;
    let source = WatchSource::Files(paths.clone());
    let snapshot = watch.then(|| source.snapshot(None));
    let every_file = lists_every_file(&paths, &repository);
    let mut view = View::from_files(Some(repository), vec![Source::Worktree], Vec::new());
    view.file_list = true;
    view.extend(tracked_files(&paths, cancel)?);
    let mut app = grep_app(view, None);
    app.title_command = Some("Files".into());
    if every_file {
        app.views.activate(crate::views::View::Files);
    }
    app.watch = watch;
    app.set_watch_source(source, snapshot);
    Ok(app)
}

/// Git's NUL-separated list of the tracked files matching the pathspecs.
fn list_tracked(paths: &[String], cancel: &git::Cancel) -> Result<Vec<u8>, String> {
    let mut command = git::read_command();
    command
        .args(["ls-files", "--full-name", "-z", "--deduplicate", "--"])
        .args(paths);
    let output = git::output_cancellable(&mut command, cancel)
        .map_err(|error| format!("could not run git ls-files: {error}"))?;
    if !output.status.success() {
        return Err(git::stderr_message("git ls-files failed", &output.stderr));
    }
    Ok(output.stdout)
}

/// Changes only with the list itself, unlike the index, which staging edits
/// to listed files also rewrites.
pub(crate) fn tracked_files_fingerprint(paths: &[String]) -> Result<u64, String> {
    let mut fingerprint = DefaultHasher::new();
    list_tracked(paths, &git::Cancel::default())?.hash(&mut fingerprint);
    Ok(fingerprint.finish())
}

fn tracked_files(paths: &[String], cancel: &git::Cancel) -> Result<Vec<File>, String> {
    Ok(list_tracked(paths, cancel)?
        .split(|&byte| byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| File {
            source: 0,
            path: path.to_vec(),
            extension: extension(path),
            target: FileTarget::Local(crate::editor::Source::Worktree),
            hits: Vec::new(),
            number_width: 0,
        })
        .collect())
}

fn grep_app(view: View, query: Option<crate::search::Query>) -> App {
    let mut app = App::new(Vec::new());
    app.mode = Mode::Grep;
    app.history = History::Grep;
    app.set_repository(view.repository.clone());
    app.grep_view = Some(view);
    app.search = query;
    app
}

/// Capture stage-zero blobs together so cached matches do not spawn a Git
/// process per file. Paths stay as bytes, including tabs and non-UTF-8 names.
fn index_blobs(repository: &git::Repository) -> Result<HashMap<Vec<u8>, String>, String> {
    let output = git::read_command_at(Some(repository))
        .args(["ls-files", "--stage", "--full-name", "-z"])
        .output()
        .map_err(|error| format!("Could not read index blobs: {error}"))?;
    if !output.status.success() {
        return Err(git::stderr_message(
            "Could not read index blobs",
            &output.stderr,
        ));
    }
    let mut blobs = HashMap::new();
    for record in output
        .stdout
        .split(|&byte| byte == 0)
        .filter(|record| !record.is_empty())
    {
        let mut fields = record;
        let header = take(&mut fields, b'\t')?;
        let header = std::str::from_utf8(header).map_err(|error| error.to_string())?;
        let mut metadata = header.split_whitespace();
        let _mode = metadata.next().ok_or("Missing index mode")?;
        let blob = metadata.next().ok_or("Missing index blob")?;
        let stage = metadata.next().ok_or("Missing index stage")?;
        if stage == "0" {
            blobs.insert(fields.to_vec(), blob.to_owned());
        }
    }
    Ok(blobs)
}

fn take<'a>(input: &mut &'a [u8], delimiter: u8) -> Result<&'a [u8], String> {
    let end = input
        .iter()
        .position(|byte| *byte == delimiter)
        .ok_or("Malformed Git grep output")?;
    let result = &input[..end];
    *input = &input[end + 1..];
    Ok(result)
}

/// Git grep's `name\0line\0text\n` records, as their bytes arrive.
/// Searches resume where they stopped, so a long record is scanned once
/// rather than again with every chunk.
#[derive(Default)]
struct Records {
    buffer: Vec<u8>,
    /// Where the next record starts in `buffer`.
    start: usize,
    /// The delimiters found so far in the next record.
    delimiters: Vec<usize>,
    /// How far `buffer` was searched for the next delimiter.
    scanned: usize,
}

impl Records {
    const DELIMITERS: [u8; 3] = [0, 0, b'\n'];

    /// The ranges of the next complete record's name, line number and text.
    fn next(&mut self) -> Option<[std::ops::Range<usize>; 3]> {
        while let Some(&delimiter) = Self::DELIMITERS.get(self.delimiters.len()) {
            let Some(offset) = self.buffer[self.scanned..]
                .iter()
                .position(|byte| *byte == delimiter)
            else {
                self.scanned = self.buffer.len();
                return None;
            };
            self.delimiters.push(self.scanned + offset);
            self.scanned += offset + 1;
        }
        let [name, number, text] = self.delimiters[..] else {
            unreachable!()
        };
        let ranges = [self.start..name, name + 1..number, number + 1..text];
        self.start = text + 1;
        self.delimiters.clear();
        Some(ranges)
    }

    /// Drop the records already returned. Only the bytes after the last of
    /// them remain to move, all from the latest input.
    fn consume(&mut self) {
        self.buffer.drain(..self.start);
        self.scanned -= self.start;
        for delimiter in &mut self.delimiters {
            *delimiter -= self.start;
        }
        self.start = 0;
    }
}
fn extension(path: &[u8]) -> Vec<u8> {
    let path = git::raw_path(path);
    path.extension()
        .map(|ext| git::path_bytes(std::path::Path::new(ext)).into_owned())
        .unwrap_or_default()
}
fn extension_label(extension: &[u8]) -> String {
    if extension.is_empty() {
        "(no ext)".into()
    } else {
        format!(".{}", crate::diff::display_path(extension))
    }
}

/// Syntax colors that delta computes in the background, so results show
/// immediately and gain colors once it finishes.
struct Highlighting {
    /// The file and consecutive hits each snippet colors.
    targets: Vec<(usize, std::ops::Range<usize>)>,
    receiver: mpsc::Receiver<Option<Vec<Vec<Option<String>>>>>,
}

impl Highlighting {
    /// Color the files from `first` on.
    fn start(files: &[File], first: usize) -> Option<Self> {
        if !git::delta_enabled() {
            return None;
        }
        let mut targets = Vec::new();
        let mut sources = Vec::new();
        for (index, file) in files.iter().enumerate().skip(first) {
            // The synthetic diff only needs a filename for language detection.
            let path =
                crate::diff::display_path(file.path.rsplit(|&byte| byte == b'/').next().unwrap());
            let mut start = 0;
            for hits in file
                .hits
                .chunk_by(|left, right| match (&left.location, &right.location) {
                    (Location::Line(left), Location::Line(right)) => {
                        left.checked_add(1) == Some(*right)
                    }
                    (
                        Location::Fragment { text: left, .. },
                        Location::Fragment { text: right, .. },
                    ) => std::sync::Arc::ptr_eq(left, right),
                    _ => false,
                })
            {
                let range = start..start + hits.len();
                start = range.end;
                let lines: Vec<_> = match &hits[0].location {
                    Location::File => continue,
                    Location::Fragment { text, .. } => {
                        text.lines().map(crate::github_search::clean).collect()
                    }
                    Location::Line(_) => hits
                        .iter()
                        .map(|hit| {
                            let mut text = hit.text.to_string();
                            if text.ends_with('\r') {
                                text.pop();
                            }
                            text
                        })
                        .collect(),
                };
                if lines.is_empty()
                    || lines
                        .iter()
                        .any(|line| line.chars().any(|ch| ch.is_control() && ch != '\t'))
                {
                    continue;
                }
                targets.push((index, range));
                sources.push((path.clone(), lines));
            }
        }
        if sources.is_empty() {
            return None;
        }
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(git::highlight_sources(
                sources
                    .iter()
                    .map(|(path, lines)| (path.as_str(), lines.as_slice())),
            ));
        });
        Some(Self { targets, receiver })
    }

    fn apply(self, colored: Option<Vec<Vec<Option<String>>>>, files: &mut [File]) {
        let Some(colored) = colored else {
            return;
        };
        for ((file, range), colored) in self.targets.into_iter().zip(colored) {
            for (index, hit) in files[file].hits[range].iter_mut().enumerate() {
                let index = match hit.location {
                    Location::Fragment { line, .. } => line,
                    _ => index,
                };
                if let Some(Some(line)) = colored.get(index) {
                    hit.highlight(line);
                }
            }
        }
    }
}

impl View {
    #[cfg(test)]
    fn parse(
        repository: git::Repository,
        sources: Vec<Source>,
        input: &[u8],
    ) -> Result<Self, String> {
        let mut parser = Parser::new(repository.clone(), sources.clone());
        let mut files = parser.feed(input)?;
        files.extend(parser.finish()?);
        Ok(Self::from_files(Some(repository), sources, files))
    }

    pub fn github(results: Vec<(crate::github_search::File, Vec<Hit>)>) -> Self {
        let mut sources = Vec::new();
        let mut indices = HashMap::new();
        let mut files = Vec::new();
        for (file, hits) in results {
            let label = file.label();
            let source = *indices.entry(label.clone()).or_insert_with(|| {
                sources.push(Source::Github(label));
                sources.len() - 1
            });
            files.push(File {
                source,
                extension: extension(file.path.as_bytes()),
                path: file.path.as_bytes().to_vec(),
                number_width: 0,
                target: FileTarget::Github(file),
                hits,
            });
        }
        let mut view = Self::from_files(None, sources, Vec::new());
        view.color = true;
        view.extend(files);
        view
    }

    fn from_files(
        repository: Option<git::Repository>,
        sources: Vec<Source>,
        files: Vec<File>,
    ) -> Self {
        let mut view = Self {
            file_list: false,
            clear_button: Keymap::default().button(keys::Action::ClearFilters, "all"),
            repository,
            sources,
            files: Vec::new(),
            extensions: BTreeMap::new(),
            nodes: Vec::new(),
            roots: Vec::new(),
            rows: Vec::new(),
            counts: Vec::new(),
            collapsed: HashSet::new(),
            fold_all: false,
            hidden: BTreeSet::new(),
            cursor: 0,
            offset: 0,
            height: 0,
            horizontal: 0,
            path_cursor: crate::path_groups::Cursor::default(),
            path_pan: 0,
            reveal_path: true,
            origin: 0,
            buttons: Vec::new(),
            fold_buttons: Vec::new(),
            directories: BTreeMap::new(),
            file_nodes: HashMap::new(),
            color: false,
            highlighted: 0,
            highlighting: None,
            search: None,
        };
        view.extend(files);
        view
    }

    /// Whether Git grep may still find more matches.
    pub fn searching(&self) -> bool {
        self.search.is_some()
    }

    /// Add files that arrived since the last poll, keeping the selection.
    pub fn poll_search(&mut self) -> Result<bool, String> {
        let (files, done) = self.receive(std::time::Duration::ZERO);
        let changed = !files.is_empty() || done.is_some();
        self.extend(files);
        done.unwrap_or(Ok(())).map(|()| changed)
    }

    /// Take every update Git grep has sent, waiting up to `timeout` for the
    /// first, and how the search ended if it did.
    fn receive(
        &mut self,
        mut timeout: std::time::Duration,
    ) -> (Vec<File>, Option<Result<(), String>>) {
        let mut files = Vec::new();
        while let Some(search) = &self.search {
            let update = match search.updates.recv_timeout(timeout) {
                Ok(update) => update,
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    Update::Done(Err("git grep stopped unexpectedly".into()))
                }
            };
            timeout = std::time::Duration::ZERO;
            match update {
                Update::Files(more) => files.extend(more),
                Update::Done(result) => {
                    self.search = None;
                    return (files, Some(result));
                }
            }
        }
        (files, None)
    }

    /// Block until the search adds files or ends, or `cancel` fires. The
    /// search stops along with the view, which is dropped once cancelled.
    fn wait_for_files(&mut self, cancel: &git::Cancel) -> Result<(), String> {
        while self.searching() && self.files.is_empty() {
            if cancel.is_cancelled() {
                return Err("Grep cancelled".into());
            }
            self.wait_for_update(std::time::Duration::from_millis(50))?;
        }
        Ok(())
    }

    fn wait_for_update(&mut self, timeout: std::time::Duration) -> Result<(), String> {
        let (files, done) = self.receive(timeout);
        self.extend(files);
        done.unwrap_or(Ok(()))
    }

    /// Wait for the whole search, as if `poll_search` ran until it ended.
    #[cfg(test)]
    pub fn settle_search(&mut self) {
        while self.searching() {
            self.wait_for_update(std::time::Duration::MAX).unwrap();
        }
    }

    /// Apply syntax colors once delta has finished computing them.
    pub fn poll_highlighting(&mut self) -> bool {
        let Some(highlighting) = &self.highlighting else {
            return false;
        };
        let colored = match highlighting.receiver.try_recv() {
            Ok(colored) => colored,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => None,
        };
        let highlighting = self.highlighting.take().unwrap();
        highlighting.apply(colored, &mut self.files);
        self.highlight_new_files();
        true
    }
    /// Wait for syntax colors, as if `poll_highlighting` ran once they completed.
    #[cfg(all(test, unix))]
    pub fn settle_highlighting(&mut self) {
        while let Some(highlighting) = self.highlighting.take() {
            let colored = highlighting.receiver.recv().ok().flatten();
            highlighting.apply(colored, &mut self.files);
            self.highlight_new_files();
        }
    }
    /// Color one batch at a time, so streamed files do not start a delta
    /// process each.
    fn highlight_new_files(&mut self) {
        if self.color && self.highlighting.is_none() && self.highlighted < self.files.len() {
            self.highlighting = Highlighting::start(&self.files, self.highlighted);
            self.highlighted = self.files.len();
        }
    }
    pub fn match_count(&self) -> usize {
        self.files.iter().map(|file| file.hits.len()).sum()
    }
    fn node(&mut self, kind: Kind, parent: Option<usize>) -> usize {
        let index = self.nodes.len();
        self.nodes.push(Node {
            kind,
            parent,
            children: Vec::new(),
        });
        if let Some(parent) = parent {
            self.nodes[parent].children.push(index);
        }
        index
    }
    /// Add files to the tree. Files are added in order, so streamed results
    /// form the same tree as loading them at once.
    fn extend(&mut self, files: Vec<File>) {
        if files.is_empty() && !self.nodes.is_empty() {
            return;
        }
        let foldable: Vec<_> = if self.fold_all {
            (0..self.nodes.len())
                .map(|node| self.foldable(node))
                .collect()
        } else {
            Vec::new()
        };
        for file in files {
            let key = (file.source, file.path.clone());
            if let Some(&(index, header)) = self.file_nodes.get(&key) {
                let existing = &mut self.files[index];
                existing.number_width = existing.number_width.max(file.number_width);
                let start = existing.hits.len();
                existing.hits.extend(file.hits);
                for hit in start..self.files[index].hits.len() {
                    self.node(Kind::Match { file: index, hit }, Some(header));
                }
                continue;
            }
            let index = self.files.len();
            *self.extensions.entry(file.extension.clone()).or_default() += 1;
            let root = if let Some(&root) = self.directories.get(&(file.source, Vec::new())) {
                root
            } else {
                let root = self.node(Kind::Source(file.source), None);
                self.directories.insert((file.source, Vec::new()), root);
                self.roots.push(root);
                root
            };
            let mut parent = root;
            for prefix in crate::path_groups::directories(&file.path) {
                let prefix = prefix[..prefix.len() - 1].to_vec();
                parent = if let Some(&node) = self.directories.get(&(file.source, prefix.clone())) {
                    node
                } else {
                    let node = self.node(
                        Kind::Directory(crate::diff::display_path(&prefix)),
                        Some(parent),
                    );
                    self.directories.insert((file.source, prefix), node);
                    node
                };
            }
            let header = self.node(Kind::File(index), Some(parent));
            for hit in 0..file.hits.len() {
                self.node(Kind::Match { file: index, hit }, Some(header));
            }
            self.file_nodes.insert(key, (index, header));
            self.files.push(file);
        }
        self.rebuild();
        if self.fold_all {
            let len = self.collapsed.len();
            self.collapsed.extend(
                (0..self.nodes.len())
                    .filter(|&node| !foldable.get(node).copied().unwrap_or(false))
                    .filter(|&node| self.foldable(node))
                    .collect::<Vec<_>>(),
            );
            if self.collapsed.len() != len {
                self.rebuild();
            }
        }
        self.highlight_new_files();
    }
    fn visible_rows(&self, expanded: bool) -> Vec<Row> {
        fn visit(view: &View, node: usize, depth: usize, expanded: bool, rows: &mut Vec<Row>) {
            if view.visible_count(node) == 0 {
                return;
            }
            // Grep shows expanded groups inline. The file tree gives
            // foldable directories their own rows.
            let inline = match view.nodes[node].kind {
                Kind::Directory(_) => !view.file_list || !view.foldable(node),
                Kind::File(_) => !view.file_list,
                _ => false,
            };
            if inline && (expanded || !view.collapsed.contains(&node)) {
                for child in &view.nodes[node].children {
                    visit(view, *child, depth, expanded, rows);
                }
                return;
            }
            let shown = !matches!(view.nodes[node].kind, Kind::Source(source) if view.sources[source].label().is_empty());
            let search_group =
                expanded && view.file_list && matches!(view.nodes[node].kind, Kind::Directory(_));
            if shown && !search_group {
                rows.push(Row { node, depth });
            }
            if expanded || !view.foldable(node) || !view.collapsed.contains(&node) || !shown {
                for child in &view.nodes[node].children {
                    visit(view, *child, depth + usize::from(shown), expanded, rows);
                }
            }
        }
        let mut rows = Vec::new();
        for root in &self.roots {
            visit(self, *root, 0, expanded, &mut rows);
        }
        rows
    }
    fn rebuild(&mut self) {
        self.fold_buttons.clear();
        let selected = self.rows.get(self.cursor).map(|row| row.node);
        self.counts = vec![(0, 0); self.nodes.len()];
        for node in (0..self.nodes.len()).rev() {
            self.counts[node] = match self.nodes[node].kind {
                Kind::File(file) if self.file_list => (
                    usize::from(!self.hidden.contains(&self.files[file].extension)),
                    0,
                ),
                Kind::Match { file, .. } => (
                    0,
                    usize::from(!self.hidden.contains(&self.files[file].extension)),
                ),
                _ => {
                    let mut count = (0, 0);
                    for child in &self.nodes[node].children {
                        count.0 += self.counts[*child].0;
                        count.1 += self.counts[*child].1;
                    }
                    if matches!(self.nodes[node].kind, Kind::File(_)) && count.1 > 0 {
                        count.0 = 1;
                    }
                    count
                }
            };
        }
        self.rows = self.visible_rows(false);
        self.cursor = selected
            .and_then(|node| self.row_showing(node))
            .unwrap_or(self.cursor.min(self.rows.len().saturating_sub(1)));
    }
    /// The row of a node or, when it has none, of what stands in for it.
    fn row_showing(&self, node: usize) -> Option<usize> {
        let mut shown = Some(node);
        while let Some(node) = shown {
            if let Some(row) = self.rows.iter().position(|row| row.node == node) {
                return Some(row);
            }
            // Expanded headers disappear; keep the cursor on the first
            // visible descendant, including any still-collapsed subgroup.
            if matches!(self.nodes[node].kind, Kind::File(_) | Kind::Directory(_)) {
                if let Some(row) = self
                    .rows
                    .iter()
                    .position(|row| row.node != node && self.within(row.node, node))
                {
                    return Some(row);
                }
            }
            shown = self.nodes[node].parent;
        }
        None
    }
    /// List the tracked files afresh, keeping folds, filters, and the
    /// selection, or its nearest remaining neighbor. Returns whether the
    /// selection remains.
    pub(crate) fn reload_tracked(&mut self, paths: &[String]) -> Result<bool, String> {
        let files = tracked_files(paths, &git::Cancel::default())?;
        let mut fresh = Self::from_files(self.repository.clone(), self.sources.clone(), Vec::new());
        fresh.file_list = true;
        fresh.hidden = self.hidden.clone();
        fresh.extend(files);

        let directories: HashMap<_, _> = self
            .directories
            .iter()
            .map(|(directory, &node)| (node, directory))
            .collect();
        let remaining = |node: usize| match self.nodes[node].kind {
            Kind::Directory(_) => fresh.directories.get(directories[&node]).copied(),
            Kind::File(file) => {
                let file = &self.files[file];
                let key = (file.source, file.path.clone());
                fresh.file_nodes.get(&key).map(|&(_, header)| header)
            }
            Kind::Source(_) | Kind::Match { .. } => None,
        };
        let mut collapsed: HashSet<_> = self
            .collapsed
            .iter()
            .filter_map(|&node| remaining(node))
            .collect();
        if self.fold_all {
            // Fold new groups, but not those expanded since folding all.
            let known: HashSet<_> = (0..self.nodes.len())
                .filter(|&node| self.foldable(node))
                .filter_map(remaining)
                .collect();
            collapsed.extend(
                (0..fresh.nodes.len())
                    .filter(|node| fresh.foldable(*node) && !known.contains(node)),
            );
        }
        let (before, after) = self.rows.split_at(self.cursor.min(self.rows.len()));
        let kept = after
            .first()
            .is_some_and(|row| remaining(row.node).is_some());
        let selected = after
            .iter()
            .chain(before.iter().rev())
            .find_map(|row| remaining(row.node));

        fresh.collapsed = collapsed;
        fresh.fold_all = self.fold_all;
        fresh.rebuild();
        fresh.cursor = selected
            .and_then(|node| fresh.row_showing(node))
            .unwrap_or(0);
        // Keep the selection at the same height on screen.
        fresh.offset = (fresh.cursor + self.offset).saturating_sub(self.cursor);
        fresh.height = self.height;
        fresh.origin = self.origin;
        fresh.horizontal = self.horizontal;
        fresh.path_pan = self.path_pan;
        fresh.reveal_path = self.reveal_path;
        *self = fresh;
        Ok(kept)
    }
    /// Whether `node` is `ancestor` or lies beneath it.
    fn within(&self, node: usize, ancestor: usize) -> bool {
        let mut current = Some(node);
        while let Some(candidate) = current {
            if candidate == ancestor {
                return true;
            }
            current = self.nodes[candidate].parent;
        }
        false
    }
    fn visible_count(&self, node: usize) -> usize {
        let (files, matches) = self.counts[node];
        if self.file_list {
            files
        } else {
            matches
        }
    }

    fn foldable(&self, node: usize) -> bool {
        match self.nodes[node].kind {
            Kind::Match { .. } => false,
            Kind::Source(source) if self.sources[source].label().is_empty() => false,
            _ => {
                // Filters may shrink a collapsed group; keep its way back open.
                self.visible_count(node) > 1
                    || (self.visible_count(node) > 0 && self.collapsed.contains(&node))
            }
        }
    }
    fn selected_extension(&self) -> Option<Vec<u8>> {
        let node = self.rows.get(self.cursor)?.node;
        match self.nodes[node].kind {
            Kind::File(file) | Kind::Match { file, .. } => Some(self.files[file].extension.clone()),
            _ => None,
        }
    }
    pub fn action(&mut self, action: Action) {
        match action {
            Action::Fold => {
                if let Some(row) = self.rows.get(self.cursor) {
                    let node =
                        if self.file_list && matches!(self.nodes[row.node].kind, Kind::File(_)) {
                            std::iter::successors(self.nodes[row.node].parent, |&node| {
                                self.nodes[node].parent
                            })
                            .find(|&node| self.foldable(node))
                        } else {
                            Some(self.focused_path_node().unwrap_or(row.node))
                        };
                    if let Some(node) = node {
                        self.toggle_fold(node);
                    }
                }
            }
            Action::FoldAll => {
                let groups: Vec<_> = (0..self.nodes.len())
                    .filter(|node| self.foldable(*node))
                    .collect();
                self.fold_all = !groups.iter().all(|node| self.collapsed.contains(node));
                if self.fold_all {
                    self.collapsed.extend(groups);
                } else {
                    self.collapsed.clear();
                }
            }
            Action::HideExtension => {
                if let Some(ext) = self.selected_extension() {
                    self.hidden.insert(ext);
                }
            }
            Action::Reset => self.hidden.clear(),
            Action::Extension(ext) => {
                if !self.hidden.remove(&ext) {
                    self.hidden.insert(ext);
                }
            }
        }
        self.path_cursor = crate::path_groups::Cursor::default();
        self.path_pan = 0;
        self.reveal_path = true;
        self.rebuild();
    }
    fn filename(&self, file: usize) -> String {
        crate::diff::display_path(&self.files[file].path)
    }
    fn toggle_fold(&mut self, node: usize) {
        if self.foldable(node) && !self.collapsed.remove(&node) {
            self.collapsed.insert(node);
        }
    }
    fn path_node(&self, row: Row) -> Option<usize> {
        match self.nodes[row.node].kind {
            Kind::Match { .. } => self.nodes[row.node].parent,
            Kind::File(_) | Kind::Directory(_) => Some(row.node),
            _ => None,
        }
    }
    fn path_components(&self, node: usize) -> Vec<(String, usize)> {
        let mut nodes = Vec::new();
        let mut current = Some(node);
        while let Some(node) = current {
            let path = match &self.nodes[node].kind {
                Kind::File(file) => self.filename(*file),
                Kind::Directory(path) => format!("{path}/"),
                _ => break,
            };
            nodes.push((path, node));
            current = self.nodes[node].parent;
        }
        nodes.reverse();
        let mut prefix = 0;
        nodes
            .into_iter()
            .map(|(path, node)| {
                let component = path[prefix..].to_owned();
                prefix = path.len();
                (component, node)
            })
            .collect()
    }
    fn fold_path_components(&self, node: usize) -> Vec<(String, usize)> {
        let parts = self.path_components(node);
        if self.file_list {
            // Ancestors with their own rows already provide the path prefix.
            let start = parts[..parts.len() - 1]
                .iter()
                .rposition(|&(_, ancestor)| self.foldable(ancestor))
                .map_or(0, |index| index + 1);
            let label = parts[start..]
                .iter()
                .map(|(label, _)| label.as_str())
                .collect();
            return vec![(label, node)];
        }
        crate::path_groups::compact(
            parts
                .into_iter()
                .map(|(label, node)| (label, node, self.counts[node].1)),
        )
    }

    fn fold_components(&self, node: usize) -> Vec<usize> {
        self.fold_path_components(node)
            .into_iter()
            .map(|(_, node)| node)
            .filter(|node| self.foldable(*node))
            .collect()
    }
    fn focused_path_node(&self) -> Option<usize> {
        let node = self.path_node(*self.rows.get(self.cursor)?)?;
        let components = self.fold_components(node);
        Some(components[self.path_cursor.index(components.len())?])
    }

    /// What the row's actions act on: its own node, unless Left or a click
    /// chose a folder in its path. The innermost fold is highlighted without
    /// being chosen, and can be a folder even on a match.
    fn action_node(&self) -> Option<usize> {
        let row = *self.rows.get(self.cursor)?;
        let chosen = self.path_node(row).and_then(|node| {
            let components = self.fold_components(node);
            Some(components[self.path_cursor.chosen(components.len())?])
        });
        // A file's own fold stands for all of its matches, not a folder.
        let chosen = chosen.filter(|&node| !matches!(self.nodes[node].kind, Kind::File(_)));
        Some(chosen.unwrap_or(row.node))
    }

    pub fn move_horizontal(&mut self, right: bool) {
        if !right && self.path_pan > 0 {
            let step = self.path_pan.min(4);
            self.horizontal = self.horizontal.saturating_sub(step);
            self.path_pan -= step;
            return;
        }
        let count = self
            .rows
            .get(self.cursor)
            .and_then(|row| self.path_node(*row))
            .map(|node| self.fold_components(node).len())
            .unwrap_or(0);
        if right && self.path_cursor.index(count) == count.checked_sub(1) {
            self.path_cursor.step(right, count);
            self.horizontal = self.horizontal.saturating_add(4);
            self.path_pan = self.path_pan.saturating_add(4);
        } else if count > 0 {
            self.path_cursor.step(right, count);
            self.reveal_path = true;
        } else {
            self.horizontal = self.horizontal.saturating_sub(4);
        }
    }
    fn push_path(
        &self,
        spans: &mut Vec<Span<'static>>,
        row: Row,
        marker: &str,
        style: Style,
    ) -> PathLayout {
        let mut layout = PathLayout {
            marker: spans.len(),
            components: Vec::new(),
        };
        spans.push(Span::styled(marker.to_owned(), style));
        for (component, node) in self.fold_path_components(self.path_node(row).unwrap()) {
            layout.components.push((spans.len(), node));
            spans.push(Span::styled(component, style));
        }
        layout
    }
    #[cfg(test)]
    fn line(&self, row: Row) -> Line<'static> {
        self.line_with_filename(row, false).0
    }
    /// Whether a query matches a row, including the path its hits
    /// share, wherever the hit is drawn.
    fn matches(&self, row: Row, query: Option<&crate::search::Query>) -> bool {
        // Git selected these rows. Only a new pager search needs to
        // match the displayed text again.
        let Some(query) = query.filter(|query| !query.is_grep()) else {
            return self.hit(row).is_some();
        };
        let (line, _, stand_ins) = self.line_with_filename(row, false);
        stand_ins.matches(&line.to_string(), query)
    }

    fn hit(&self, row: Row) -> Option<&Hit> {
        let Kind::Match { file, hit } = self.nodes[row.node].kind else {
            return None;
        };
        Some(&self.files[file].hits[hit])
    }
    /// A row's line, with where it shows path components, if it does, and
    /// the path a hit leaves out.
    fn line_with_filename(
        &self,
        row: Row,
        force_filename: bool,
    ) -> (Line<'static>, Option<PathLayout>, crate::ui::StandIns) {
        let node = &self.nodes[row.node];
        let (files, matches) = self.counts[row.node];
        let file_count = format!("{files} {}", if files == 1 { "file" } else { "files" });
        let match_count = format!(
            "{matches} {}",
            if matches == 1 { "match" } else { "matches" }
        );
        let collapsed = self.collapsed.contains(&row.node);
        let marker = if self.file_list {
            ""
        } else if self.foldable(row.node) {
            if collapsed {
                "▶ "
            } else {
                "▼ "
            }
        } else {
            "  "
        };
        let mut spans = vec![Span::raw("  ".repeat(row.depth))];
        let mut layout = None;
        let mut stand_ins = crate::ui::StandIns::default();
        match &node.kind {
            Kind::Source(source) => spans.push(Span::styled(
                format!(
                    "{marker}{} ({file_count}, {match_count})",
                    self.sources[*source].label()
                ),
                Style::default().fg(Color::Cyan),
            )),
            Kind::Directory(_) => {
                layout =
                    Some(self.push_path(&mut spans, row, marker, Style::default().fg(Color::Cyan)));
                if self.file_list && collapsed {
                    spans.push(Span::styled(
                        format!(" ({file_count})"),
                        Style::default().fg(Color::Cyan),
                    ));
                } else if !self.file_list {
                    spans.push(Span::styled(
                        format!(" ({file_count}, {match_count})"),
                        Style::default().fg(Color::Cyan),
                    ));
                }
            }
            Kind::File(file) => {
                if self.file_list {
                    // Indentation replaces ancestor names on this row.
                    stand_ins.push_undrawn(self.filename(*file));
                }
                layout = Some(self.push_path(
                    &mut spans,
                    row,
                    marker,
                    Style::default().fg(Color::Yellow),
                ));
                if !self.file_list {
                    spans.push(Span::styled(
                        format!(" ({match_count})"),
                        Style::default().fg(Color::Yellow),
                    ));
                }
            }
            Kind::Match { file, hit } => {
                let name = self.filename(*file);
                if *hit == 0 || force_filename {
                    let marker = if self.foldable(self.path_node(row).unwrap()) {
                        "▼ "
                    } else {
                        "  "
                    };
                    layout = Some(self.push_path(
                        &mut spans,
                        row,
                        marker,
                        Style::default().fg(Color::Yellow),
                    ));
                    spans.push(Span::styled(":", Style::default().fg(Color::Yellow)));
                } else {
                    let blank = " ".repeat(2 + Span::raw(&name).width() + 1);
                    stand_ins.push_undrawn(format!("{name}:"));
                    spans.push(Span::raw(blank));
                }
                let width = self.files[*file].number_width;
                let hit = &self.files[*file].hits[*hit];
                if let Some(number) = hit.location.line() {
                    spans.push(Span::styled(
                        format!("{number:>width$}: "),
                        Style::default().fg(Color::DarkGray),
                    ));
                } else {
                    spans.push(Span::raw(" "));
                }
                spans.extend(hit.text.spans.iter().cloned());
            }
        }
        (Line::from(spans), layout, stand_ins)
    }
    pub fn editor_target(&self) -> Result<crate::editor::Target, String> {
        let row = self.rows.get(self.cursor).ok_or("No file selected")?;
        let (file, line) = match self.nodes[row.node].kind {
            Kind::Match { file, hit } => (file, self.files[file].hits[hit].location.line()),
            Kind::File(file) => (file, None),
            _ => return Err("No file selected".into()),
        };
        let file = &self.files[file];
        let FileTarget::Local(source) = &file.target else {
            return Err("Remote files open on GitHub".into());
        };
        crate::editor::Target::from_file(
            self.repository.as_ref().ok_or("No local repository")?,
            &file.path,
            line.map(u32::try_from)
                .transpose()
                .map_err(|_| "Line number is too large")?,
            source,
            crate::editor::Textconv::Disabled,
        )
    }
    pub fn github_match_target(&self) -> Option<crate::github_search::Target> {
        let row = self.rows.get(self.cursor)?;
        if matches!(self.nodes[row.node].kind, Kind::Match { .. }) {
            self.github_target()
        } else {
            None
        }
    }

    pub fn github_target(&self) -> Option<crate::github_search::Target> {
        let row = self.rows.get(self.cursor)?;
        let (file, location) = match self.nodes[row.node].kind {
            Kind::Match { file, hit } => (file, self.files[file].hits[hit].location.clone()),
            Kind::File(file) => (file, crate::github_search::Location::File),
            _ => return None,
        };
        let FileTarget::Github(file) = &self.files[file].target else {
            return None;
        };
        Some(crate::github_search::Target {
            file: file.clone(),
            location,
        })
    }

    /// The path of a file, a match's file, or a folder, relative to its
    /// repository.
    fn node_path(&self, node: usize) -> Option<&Vec<u8>> {
        match self.nodes[node].kind {
            Kind::File(file) | Kind::Match { file, .. } => Some(&self.files[file].path),
            // The node's own path is quoted for display.
            Kind::Directory(_) => self
                .directories
                .iter()
                .find_map(|((_, path), &directory)| (directory == node).then_some(path)),
            _ => None,
        }
    }

    /// The history of the selected file or folder, or of a match's file, up to
    /// the searched revision, if any.
    pub(crate) fn path_history(&self) -> Result<crate::blame::PathHistory, String> {
        const SELECT: &str = "Select a file or folder";
        let node = self.action_node().ok_or(SELECT)?;
        let path = self.node_path(node).ok_or(SELECT)?;
        let repository = self.repository.as_ref().ok_or("No local repository")?;
        let source =
            std::iter::successors(Some(node), |&node| self.nodes[node].parent).find_map(|node| {
                match self.nodes[node].kind {
                    Kind::Source(source) => Some(&self.sources[source]),
                    _ => None,
                }
            });
        let version = match source {
            Some(Source::Revision { hash, .. }) => git::Version::Revision(hash.clone()),
            _ => git::Version::Worktree,
        };
        Ok(crate::blame::PathHistory {
            versions: vec![(version, path.clone())],
            repository: Some(repository.clone()),
        })
    }

    /// Open the selected local file at its selected line.
    pub fn open(&self) -> Option<Result<App, String>> {
        let (version, path, line) = self.selected_source()?;
        Some(crate::blame::load_version(
            version,
            path,
            self.repository.clone()?,
            line,
        ))
    }

    /// Blame the selected match's file in the `date` style.
    pub fn blame(&self, date: Option<&str>) -> Option<Result<App, String>> {
        let (version, path, line) = self.selected_source()?;
        Some(crate::blame::load_version_at_line(
            version,
            false,
            line,
            path,
            self.repository.clone()?,
            date,
        ))
    }

    /// The selected match's file version, path, and line.
    fn selected_source(&self) -> Option<(git::Version, &[u8], usize)> {
        let node = self.rows.get(self.cursor)?.node;
        let (file, line) = match self.nodes[node].kind {
            Kind::Match { file, hit } => (file, self.files[file].hits[hit].location.line()?),
            Kind::File(file) if self.file_list => (file, 1),
            _ => return None,
        };
        let file = &self.files[file];
        let version = match &self.sources[file.source] {
            Source::Revision { hash, .. } => git::Version::Revision(hash.clone()),
            Source::Index => git::Version::Index,
            Source::Github(_) => return None,
            Source::Worktree => {
                crate::blame::worktree_version(&file.path, self.repository.as_ref()?)
            }
        };
        Some((version, &file.path, line))
    }

    /// The selected row, for its menu.
    pub(crate) fn item(&self) -> Option<crate::item_actions::Item> {
        use crate::item_actions::{Item, Kind as ItemKind};
        let node = self.action_node()?;
        let mut item = match &self.nodes[node].kind {
            Kind::File(file) => Item::new(self.filename(*file), ItemKind::File),
            Kind::Match { file, hit } => {
                let mut item = Item::new(self.filename(*file), ItemKind::File);
                item.line = self.files[*file].hits[*hit].location.line();
                if let Some(line) = item.line {
                    item.title = format!("{}:{line}", item.title);
                }
                item.opens = item.line.is_some();
                item.within_file = true;
                item
            }
            Kind::Directory(path) => Item::new(format!("{path}/"), ItemKind::Folder),
            Kind::Source(source) => {
                Item::new(self.sources[*source].label().to_owned(), ItemKind::Other)
            }
        };
        item.path = self.node_path(node).cloned();
        item.history = self.path_history().ok();
        item.category = (self.selected_extension().as_deref())
            .filter(|_| item.file())
            .map(extension_label);
        item.fold = if self.file_list && item.file() {
            std::iter::successors(Some(node), |&node| self.nodes[node].parent)
                .any(|node| self.foldable(node))
                .then_some("Fold enclosing folder")
        } else {
            self.foldable(self.focused_path_node().unwrap_or(node))
                .then_some("Fold / expand")
        };
        Some(item)
    }

    /// Move to a row. A folder chosen in another row's path isn't chosen in it.
    fn move_to(&mut self, index: usize) {
        self.reveal_path = self.path_pan == 0;
        if index != self.cursor {
            self.path_cursor = crate::path_groups::Cursor::default();
        }
        self.cursor = index;
    }

    /// The foldable part of a row's path at a screen position.
    fn fold_button_at(&self, column: u16, row: u16) -> Option<usize> {
        self.fold_buttons
            .iter()
            .find(|(rect, _)| rect.contains((column, row).into()))
            .map(|(_, node)| *node)
    }

    /// Choose a part of the selected row's path.
    fn choose_in_path(&mut self, node: usize) {
        if let Some(path) = (self.rows.get(self.cursor)).and_then(|row| self.path_node(*row)) {
            let components = self.fold_components(path);
            if let Some(component) = components.iter().position(|candidate| *candidate == node) {
                self.path_cursor.select(component, components.len());
            }
        }
    }

    /// Select the row at a screen position, and the folder there in its path,
    /// without acting on it.
    pub(crate) fn select_at(&mut self, column: u16, row: u16) -> bool {
        let Some(line) = row.checked_sub(self.origin).map(usize::from) else {
            return false;
        };
        let index = self.offset + line;
        if line >= self.height || index >= self.rows.len() {
            return false;
        }
        self.cursor = index;
        self.path_cursor = crate::path_groups::Cursor::default();
        if let Some(node) = self.fold_button_at(column, row) {
            self.choose_in_path(node);
            // Keep the path in place under the pointer.
            self.reveal_path = false;
        }
        true
    }

    /// Click a path or row to focus it; click it again to fold or open it.
    pub fn click(&mut self, column: u16, row: u16) -> bool {
        self.reveal_path = self.path_pan == 0;
        if let Some((_, action)) = self
            .buttons
            .iter()
            .find(|(rect, _)| rect.contains((column, row).into()))
        {
            let action = action.clone();
            self.action(action);
            return false;
        }
        if let Some(node) = self.fold_button_at(column, row) {
            let index = self.offset + usize::from(row - self.origin);
            let already_focused = self.cursor == index && self.focused_path_node() == Some(node);
            self.cursor = index;
            self.choose_in_path(node);
            self.reveal_path = false;
            if already_focused {
                self.toggle_fold(node);
                self.rebuild();
                // The row's path may have changed, along with what was chosen in it.
                self.path_cursor = crate::path_groups::Cursor::default();
            }
            return false;
        }
        if row < self.origin || usize::from(row - self.origin) >= self.height {
            return false;
        }
        let index = self.offset + usize::from(row - self.origin);
        if index >= self.rows.len() {
            return false;
        }
        let already_focused = index == self.cursor;
        let opens_file = match self.nodes[self.rows[index].node].kind {
            Kind::Match { .. } => true,
            Kind::File(_) => self.file_list,
            _ => false,
        };
        self.cursor = index;
        self.path_cursor = crate::path_groups::Cursor::default();
        if already_focused && !opens_file {
            self.action(Action::Fold);
        }
        already_focused && opens_file
    }
    pub fn find_row(&mut self, query: Option<&crate::search::Query>, reverse: bool) -> bool {
        let rows = self.visible_rows(true);
        // Search skips group headers. A selected header sits just before
        // its first descendant, so a forward search includes that row.
        let (start, on_row) = match self.rows.get(self.cursor) {
            Some(selected) => match rows.iter().position(|row| row.node == selected.node) {
                Some(start) => (start, true),
                None => (
                    rows.iter()
                        .position(|row| self.within(row.node, selected.node))
                        .unwrap_or(0),
                    false,
                ),
            },
            None => (0, false),
        };
        let n = rows.len();
        // Search forward from before a row as if from the one above it.
        let start = if on_row || reverse || n == 0 {
            start
        } else {
            (start + n - 1) % n
        };
        for index in crate::pager::search_order(n, start, reverse) {
            let row = rows[index];
            if self.matches(row, query) {
                let mut parent = self.nodes[row.node].parent;
                while let Some(node) = parent {
                    self.collapsed.remove(&node);
                    parent = self.nodes[node].parent;
                }
                self.rebuild();
                self.cursor = self
                    .rows
                    .iter()
                    .position(|candidate| candidate.node == row.node)
                    .unwrap();
                self.path_cursor = crate::path_groups::Cursor::default();
                self.reveal_path = self.path_pan == 0;
                return true;
            }
        }
        false
    }
}

impl PagerView for View {
    fn is_empty(&self) -> bool {
        if self.file_list {
            self.files.is_empty()
        } else {
            self.match_count() == 0
        }
    }
    fn cursor(&self) -> usize {
        self.cursor
    }
    fn page(&mut self, delta: isize) {
        // Pages span the results area, which only the view knows.
        self.move_by(delta.signum() * self.height.max(1) as isize);
    }
    fn wheel(&mut self, delta: isize) {
        self.move_by(delta);
    }
    fn move_by(&mut self, delta: isize) {
        let index = self.cursor.saturating_add_signed(delta);
        self.move_to(index.min(self.rows.len().saturating_sub(1)));
    }
    fn top(&mut self) {
        self.move_to(0);
        self.offset = 0;
    }
    fn bottom(&mut self) {
        self.move_to(self.rows.len().saturating_sub(1));
    }
    fn find(&mut self, query: &crate::search::Query, reverse: bool) -> bool {
        self.find_row(Some(query), reverse)
    }
    fn draw(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        query: Option<&crate::search::Query>,
        current: Option<usize>,
    ) {
        self.buttons.clear();
        self.fold_buttons.clear();
        let mut controls = vec![(self.clear_button.clone(), Action::Reset, false)];
        controls.extend(self.extensions.iter().map(|(ext, &count)| {
            (
                format!("[{} {count}] ", extension_label(ext)),
                Action::Extension(ext.clone()),
                self.hidden.contains(ext),
            )
        }));
        let mut spans = Vec::new();
        let mut x = 0;
        for (label, action, hidden) in controls {
            let width = Span::raw(&label).width();
            let visible = width.min((area.width as usize).saturating_sub(x));
            if visible > 0 {
                self.buttons.push((
                    Rect::new(area.x + x as u16, area.y, visible as u16, 1),
                    action,
                ));
            }
            spans.push(Span::styled(
                label,
                if hidden {
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::CROSSED_OUT)
                } else {
                    Style::default().fg(Color::Cyan)
                },
            ));
            x += width;
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect::new(area.x, area.y, area.width, area.height.min(1)),
        );
        self.origin = area.y.saturating_add(1);
        self.height = area.height.saturating_sub(1) as usize;
        self.offset = self
            .offset
            .min(self.rows.len().saturating_sub(self.height.max(1)));
        if self.cursor < self.offset {
            self.offset = self.cursor;
        }
        if self.cursor >= self.offset + self.height.max(1) {
            self.offset = self.cursor + 1 - self.height.max(1);
        }
        let rows_area = Rect::new(
            area.x,
            self.origin,
            area.width,
            area.height.saturating_sub(1),
        );
        if self.rows.is_empty() {
            frame.render_widget(
                Paragraph::new(if !self.file_list {
                    "All matches hidden by extension filters."
                } else if self.files.is_empty() {
                    "No tracked files."
                } else {
                    "All files hidden by extension filters."
                }),
                rows_area,
            );
            return;
        }
        let focused = self.focused_path_node();
        if let Some(&row) = self.rows.get(self.cursor).filter(|_| self.reveal_path) {
            let (line, layout, _) = self.line_with_filename(row, true);
            let offsets = span_offsets(&line);
            let span = layout.and_then(|layout| {
                let (span, _) = layout
                    .components
                    .into_iter()
                    .find(|&(_, node)| Some(node) == focused)?;
                Some(span)
            });
            if let Some(span) = span {
                let (start, end) = (offsets[span].0, offsets[span + 1].0);
                let width = usize::from(area.width).max(1);
                if start < self.horizontal || end - start >= width {
                    self.horizontal = start;
                } else if end > self.horizontal + width {
                    self.horizontal = end - width;
                }
            }
        }
        if self.file_list {
            let width = self
                .line_with_filename(self.rows[self.cursor], true)
                .0
                .width();
            let limit = width.saturating_sub(usize::from(area.width));
            let excess = self.horizontal.saturating_sub(limit);
            self.horizontal -= excess;
            self.path_pan = self.path_pan.saturating_sub(excess);
        }
        self.reveal_path = false;
        let mut lines = Vec::new();
        for index in self.offset..self.rows.len().min(self.offset + self.height) {
            let row = self.rows[index];
            // Repeat the filename at the viewport edge when its first match
            // has scrolled away, so continuation lines keep their context.
            let force_filename = index == self.offset || index == self.cursor;
            let (mut line, layout, stand_ins) = self.line_with_filename(row, force_filename);
            let offsets = span_offsets(&line);
            let mut highlight = None;
            if let Some(layout) = layout {
                // The first component's button includes the fold marker.
                let mut start = offsets[layout.marker].0;
                for (span, node) in layout.components {
                    if index == self.cursor && Some(node) == focused {
                        highlight = Some(offsets[span].1..offsets[span + 1].1);
                    }
                    let end = offsets[span + 1].0;
                    let left = start.saturating_sub(self.horizontal);
                    let right = end.saturating_sub(self.horizontal).min(area.width as usize);
                    if right > left && self.foldable(node) {
                        self.fold_buttons.push((
                            Rect::new(
                                area.x + left as u16,
                                self.origin + (index - self.offset) as u16,
                                (right - left) as u16,
                                1,
                            ),
                            node,
                        ));
                    }
                    start = end;
                }
            }
            if let Some(query) = query {
                let current = current == Some(index);
                if query.is_grep() {
                    if let Some(hit) = self.hit(row) {
                        // The hit's spans are the suffix after the result label.
                        let start = offsets[line.spans.len() - hit.text.spans.len()].1;
                        line = crate::ui::highlight_matches_at(line, query, current, start);
                    }
                } else {
                    line = stand_ins.highlight(line, query, current);
                }
            }
            if let Some(range) = highlight {
                line = ansi::style_ranges(
                    line,
                    std::iter::once((
                        range,
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::Cyan)
                            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                    )),
                );
            }
            if index == self.cursor {
                line.style = Style::default()
                    .bg(crate::ui::dark_gray_background())
                    .add_modifier(Modifier::BOLD);
            }
            line.spans = ansi::display_spans(line.spans);
            lines.push(line);
        }
        frame.render_widget(
            Paragraph::new(Text::from(lines))
                .scroll((0, self.horizontal.min(u16::MAX as usize) as u16)),
            rows_area,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        git::tests::{git, CurrentDirGuard, TestDirectory},
        input, ui,
    };
    use crossterm::event::{
        Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::{backend::TestBackend, Terminal};

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).into()).collect()
    }
    /// Load every result, as the UI would by polling until Git finishes.
    fn load_app(args: &[String]) -> Result<App, String> {
        let mut app = super::load_app(args, &git::Cancel::default())?;
        app.grep_view.as_mut().unwrap().settle_search();
        Ok(app)
    }

    #[test]
    fn streamed_records_form_the_same_files_however_they_are_split() {
        let input: &[u8] = b"a\nb\x001\0one\na\nb\x002\0two\nc\x003\0three\n";
        let repository = git::Repository::checked_out(std::path::PathBuf::from("."));
        let summary = |files: Vec<File>| -> Vec<(Vec<u8>, Vec<String>)> {
            files
                .into_iter()
                .map(|file| {
                    let hits = file.hits.iter().map(|hit| hit.text.to_string()).collect();
                    (file.path, hits)
                })
                .collect()
        };
        let expected = vec![
            (b"a\nb".to_vec(), vec!["one".to_owned(), "two".to_owned()]),
            (b"c".to_vec(), vec!["three".to_owned()]),
        ];
        for split in 0..=input.len() {
            let mut parser = Parser::new(repository.clone(), vec![Source::Worktree]);
            let mut files = parser.feed(&input[..split]).unwrap();
            // A file is released only once a later file starts.
            assert!(files.iter().all(|file| file.path == b"a\nb"), "{split}");
            files.extend(parser.feed(&input[split..]).unwrap());
            files.extend(parser.finish().unwrap());
            assert_eq!(summary(files), expected, "split at {split}");
        }
        let mut truncated = Parser::new(repository, vec![Source::Worktree]);
        truncated.feed(&input[..input.len() - 1]).unwrap();
        assert!(truncated.finish().is_err());
    }
    #[test]
    fn a_huge_matched_line_parses_without_rescanning_each_chunk() {
        let mut input = b"app.min.js\x001\0".to_vec();
        input.resize(input.len() + (4 << 20), b'x');
        input.push(b'\n');
        let repository = git::Repository::checked_out(std::path::PathBuf::from("."));
        let mut parser = Parser::new(repository, vec![Source::Worktree]);
        let started = std::time::Instant::now();
        // Git's output arrives in pipe-sized chunks.
        for chunk in input.chunks(8192) {
            assert!(parser.feed(chunk).unwrap().is_empty());
        }
        let elapsed = started.elapsed();
        assert_eq!(parser.finish().unwrap().len(), 1);
        assert!(elapsed < std::time::Duration::from_secs(1), "{elapsed:?}");
    }
    fn key(app: &mut App, code: KeyCode) {
        input::handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), app);
    }
    fn select(view: &mut View, predicate: impl Fn(&Kind) -> bool) {
        view.cursor = view
            .rows
            .iter()
            .position(|row| predicate(&view.nodes[row.node].kind))
            .unwrap();
    }
    fn fixture(root: &std::path::Path) -> View {
        View::parse(git::Repository::checked_out(root.to_owned()), vec![Source::Worktree],
            b"src/a.rs\0\x31\0needle one\nsrc/a.rs\0\x32\0needle two\nsrc/b.md\0\x31\0needle three\ndocs/c.md\0\x31\0needle four\nplain\0\x31\0needle five\n").unwrap()
    }
    fn folder_focused(view: &View) -> bool {
        view.focused_path_node()
            .is_some_and(|node| matches!(view.nodes[node].kind, Kind::Directory(_)))
    }
    fn has_hit(view: &View, file: usize) -> bool {
        view.rows.iter().any(|row| matches!(view.nodes[row.node].kind, Kind::Match { file: found, .. } if found == file))
    }

    #[test]
    fn tracked_file_tree_folds_and_searches_full_paths() {
        let mut view = View::from_files(None, vec![Source::Worktree], Vec::new());
        view.file_list = true;
        view.extend(
            [
                b"src/nested/a.txt".as_slice(),
                b"src/nested/b.md",
                b"src/c.txt",
                b"docs/only.txt",
            ]
            .into_iter()
            .map(|path| File {
                source: 0,
                path: path.to_vec(),
                extension: extension(path),
                target: FileTarget::Local(crate::editor::Source::Worktree),
                hits: Vec::new(),
                number_width: 0,
            })
            .collect(),
        );

        let lines = |view: &View| {
            view.rows
                .iter()
                .map(|&row| view.line(row).to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            lines(&view),
            [
                "src/",
                "  nested/",
                "    a.txt",
                "    b.md",
                "  c.txt",
                "docs/only.txt",
            ]
        );

        view.move_by(2);
        view.action(Action::Fold);
        assert_eq!(
            lines(&view),
            ["src/", "  nested/ (2 files)", "  c.txt", "docs/only.txt"]
        );
        view.action(Action::Extension(b"md".to_vec()));
        assert_eq!(
            view.line(view.rows[view.cursor]).to_string(),
            "  nested/ (1 file)"
        );
        assert!(view.find(&"src/nested/a.txt".into(), false));
        assert_eq!(
            view.line(view.rows[view.cursor]).to_string(),
            "  nested/a.txt"
        );

        for width in [60, 10] {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 6)).unwrap();
            view.move_horizontal(true);
            terminal
                .draw(|frame| view.draw(frame, frame.area(), None, None))
                .unwrap();
            let line_width = view.line(view.rows[view.cursor]).width();
            assert_eq!(
                view.horizontal,
                line_width.saturating_sub(usize::from(width)).min(4)
            );
        }

        view.action(Action::Fold);
        assert_eq!(lines(&view), ["src/ (2 files)", "docs/only.txt"]);
        assert_eq!(view.cursor, 0);
        view.action(Action::Fold);
        view.bottom();
        view.action(Action::Fold);
        assert_eq!(
            view.line(view.rows[view.cursor]).to_string(),
            "docs/only.txt"
        );
    }

    #[test]
    fn tracked_files_keep_subdirectory_scope_and_open_from_file_rows() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::create_dir("src").unwrap();
        for path in ["outside.txt", "src/one space.txt", "src/two.txt"] {
            std::fs::write(path, "content\n").unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);
        std::fs::write("src/untracked.txt", "content\n").unwrap();
        std::env::set_current_dir(directory.path().join("src")).unwrap();

        let cancel = git::Cancel::default();
        let mut app = crate::prompt_command("ls-files", None, &cancel).unwrap();
        assert!(!app.is_empty());
        let view = app.grep_view.as_mut().unwrap();
        let paths: Vec<_> = view.files.iter().map(|file| file.path.as_slice()).collect();
        assert_eq!(paths, [b"src/one space.txt".as_slice(), b"src/two.txt"]);
        assert!(view.find(&"one space".into(), false));
        key(&mut app, KeyCode::Char('H'));
        assert_eq!(app.mode, Mode::Log);
        assert_eq!(app.commits.len(), 1);
        key(&mut app, KeyCode::Backspace);
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.history, History::Blame);

        let filtered = load_files(&args(&["--", "two.txt"]), &cancel).unwrap();
        assert_eq!(filtered.grep_view.unwrap().files.len(), 1);
        assert!(load_files(&args(&["missing"]), &cancel).unwrap().is_empty());
    }

    #[test]
    fn pager_search_carries_from_grep_with_unicode_case_offsets() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file.txt", "kİİK\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);

        let mut app = load_app(&args(&["-i", "-F", "k"])).unwrap();
        assert!(app.search.is_none());
        key(&mut app, KeyCode::Char('n'));
        assert!(matches!(app.search_match, Some((Mode::Grep, _))));
        key(&mut app, KeyCode::Char('/'));
        key(&mut app, KeyCode::Char('k'));
        key(&mut app, KeyCode::Enter);
        select(app.grep_view.as_mut().unwrap(), |kind| {
            matches!(kind, Kind::Match { .. })
        });
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.history, History::Blame);

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 10)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let kelvin = (0..buffer.area.width)
            .map(|x| &buffer[(x, app.log_row_origin)])
            .find(|cell| cell.symbol() == "K")
            .unwrap();
        assert_eq!(kelvin.fg, ratatui::style::Color::LightYellow);
    }

    #[test]
    fn grep_navigates_git_hits_without_importing_source_dependent_queries() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file.txt", "needle42\nneedle\nother\nneedle\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);

        for (options, expected) in [
            (vec!["-E", "^needle$"], "needle"),
            (vec!["-Fw", "needle"], "needle"),
            (
                vec!["--fixed-strings", "--word-regexp", "--no-color", "needle"],
                "needle",
            ),
            (vec!["-Fv", "needle42"], "other"),
            (
                vec!["--fixed-strings", "--invert-match", "needle42"],
                "other",
            ),
        ] {
            let mut app = load_app(&args(&options)).unwrap();
            assert!(app.search.is_none(), "{options:?}");
            key(&mut app, KeyCode::Char('n'));
            let Some((Mode::Grep, row)) = app.search_match else {
                panic!("expected a result for {options:?}");
            };
            let view = app.grep_view.as_ref().unwrap();
            assert_eq!(view.hit(view.rows[row]).unwrap().text.to_string(), expected);
            key(&mut app, KeyCode::Char('B'));
            assert_eq!(app.history, History::Blame);
            assert!(app.search.is_none());
            key(&mut app, KeyCode::Enter);
            assert_eq!(app.mode, Mode::Show);
            assert!(app.search.is_none());
        }
    }

    #[test]
    fn grep_carries_literals_with_characters_git_regexes_match_as_is() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file.txt", "call my-function#1 & ~x\n").unwrap();
        git(&["add", "."]);

        for options in [vec!["my-function#1 & ~x"], vec!["-E", "my-function#1 & ~x"]] {
            let app = load_app(&args(&options)).unwrap();
            let query = app.search.as_ref().expect("literal pattern carries");
            assert!(query.matches("call my-function#1 & ~x"), "{options:?}");
        }
    }

    #[test]
    fn grep_repeats_the_pattern_using_git_configuration() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file.txt", "needle[0-9]\nneedle42\n").unwrap();
        git(&["add", "."]);
        git(&["config", "grep.patternType", "fixed"]);

        let app = load_app(&args(&["needle[0-9]"])).unwrap();
        let query = app.search.as_ref().unwrap();
        assert!(query.matches("needle[0-9]"));
        assert!(!query.matches("needle42"));
        let app = load_app(&args(&["-E", "needle[0-9]"])).unwrap();
        assert!(app.search.is_none());
    }

    #[test]
    fn grep_repeats_matches_on_whitespace_only_lines() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file.txt", "  \ntext\n   \n").unwrap();
        git(&["add", "."]);

        let mut app = load_app(&args(&["-E", "^ +$"])).unwrap();
        select(app.grep_view.as_mut().unwrap(), |kind| {
            matches!(kind, Kind::Match { hit: 0, .. })
        });
        for (repeat, expected) in [('n', 3), ('n', 1), ('N', 3)] {
            key(&mut app, KeyCode::Char(repeat));
            let (mode, index) = app.search_match.expect("repeat should find a match");
            assert_eq!(mode, Mode::Grep);
            let view = app.grep_view.as_ref().unwrap();
            assert!(matches!(
                view.hit(view.rows[index]).unwrap().location,
                Location::Line(line) if line == expected
            ));
        }
    }

    #[test]
    fn grep_with_not_displays_results_without_seeding_a_search() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file.txt", "needle\nbetween\n").unwrap();
        git(&["add", "."]);

        let app = load_app(&args(&["--not", "-e", "needle"])).unwrap();
        assert!(app.search.is_none());
        let view = app.grep_view.unwrap();
        assert_eq!(view.files[0].hits.len(), 1);
        assert!(matches!(view.files[0].hits[0].location, Location::Line(2)));
    }

    #[test]
    fn grep_leaves_unsupported_regexes_unseeded() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file.txt", "abab\n").unwrap();
        git(&["add", "."]);

        for options in [
            ["-G", r"^\(ab\)\1$"],
            ["-G", "^[[:alpha:]]*$"],
            ["-E", "^[[:alpha:]]+$"],
            ["-E", "^[a&&b]"],
            ["-G", "^[a&&b]"],
        ] {
            let app = load_app(&args(&options)).unwrap();
            assert_eq!(app.grep_view.as_ref().unwrap().files[0].hits.len(), 1);
            assert!(app.search.is_none(), "{options:?}");
        }
    }

    #[test]
    fn grep_repeats_a_basic_regex_with_a_group() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file.txt", "needle\n").unwrap();
        git(&["add", "."]);

        let mut app = load_app(&args(&["-G", r"ne\(e\)dle"])).unwrap();
        key(&mut app, KeyCode::Char('n'));
        assert!(matches!(app.search_match, Some((Mode::Grep, _))));
    }

    #[test]
    fn grep_seeds_the_single_pattern_and_carries_it_into_blame_and_show() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file.txt", "needle here\nbetween\nneedle again\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add"]);

        for (options, expected) in [
            (vec!["needle"], Some("needle")),
            (vec!["--", "needle", "--", "file.txt"], Some("needle")),
            (vec!["-i", "-e", "needle"], None),
            (vec!["-ieneedle"], None),
            (vec!["--ignore-case", "needle"], None),
            (vec!["-F", "ne.dle"], Some("ne.dle")),
            (vec!["-e", "needle", "-e", "between"], None),
            (vec!["ne.dle"], None),
            (vec!["-e", "ne+dle", "-E", "--ignore-case"], None),
            (vec!["-E", "-e", "ne.dle", "-F"], Some("ne.dle")),
            (vec![r"ne\(e\)dle"], None),
            (vec!["-P", "needle(?=42)"], None),
        ] {
            assert_eq!(
                arguments(&args(&options)).unwrap().query.as_deref(),
                expected,
                "{options:?}"
            );
        }
        let mut app = load_app(&args(&["needle"])).unwrap();
        select(app.grep_view.as_mut().unwrap(), |kind| {
            matches!(kind, Kind::Match { .. })
        });
        app.search_reverse = true;
        key(&mut app, KeyCode::Char('B'));
        assert_eq!(app.history, History::Blame);
        assert_eq!(app.search.as_ref().map(AsRef::as_ref), Some("needle"));
        assert!(app.search_reverse);
        assert_eq!(app.selected, 0);
        key(&mut app, KeyCode::Char('N'));
        assert_eq!(app.search_match, Some((Mode::Log, 2)));

        key(&mut app, KeyCode::Enter);
        assert_eq!(app.mode, Mode::Show);
        key(&mut app, KeyCode::Char('n'));
        assert!(matches!(app.search_match, Some((Mode::Show, _))));

        // Wrapping is a viewing preference shared by followed views.
        key(&mut app, KeyCode::Char('S'));
        key(&mut app, KeyCode::Char('B'));
        assert!(app.has_reference_back());
        assert!(!app.show_wrap);
        key(&mut app, KeyCode::Char('S'));
        app.reference_back();
        assert!(app.blame_wrap.enabled);
    }

    #[test]
    fn cached_grep_captures_many_index_blobs_in_one_batch() {
        struct Trace(Option<std::ffi::OsString>);
        impl Drop for Trace {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var("GIT_TRACE", value),
                    None => std::env::remove_var("GIT_TRACE"),
                }
            }
        }

        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::create_dir("nested").unwrap();
        for index in 0..100 {
            std::fs::write(format!("nested/file {index:03} café.txt"), "needle\n").unwrap();
        }
        git(&["add", "."]);
        let blob = git(&["rev-parse", ":nested/file 000 café.txt"]);
        // Grep returns root-relative paths even when launched in a subdirectory.
        std::env::set_current_dir("nested").unwrap();
        let trace_path = directory.path().join("git-trace");
        let trace = Trace(std::env::var_os("GIT_TRACE"));
        std::env::set_var("GIT_TRACE", &trace_path);
        let app = load_app(&args(&["--cached", "needle"])).unwrap();
        drop(trace);

        let view = app.grep_view.unwrap();
        assert_eq!(view.files.len(), 100);
        for file in &view.files {
            assert!(matches!(
                &file.target,
                FileTarget::Local(crate::editor::Source::Index(Ok(found))) if found == &blob
            ));
        }
        let calls = std::fs::read_to_string(trace_path).unwrap();
        assert_eq!(
            calls.matches("built-in: git ls-files").count(),
            1,
            "{calls}"
        );
        assert!(
            !calls.contains("rev-parse --verify"),
            "index blobs must not be resolved one file at a time: {calls}"
        );
    }

    #[test]
    fn cached_grep_editor_keeps_the_displayed_index_snapshot_after_restaging() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let path = "file space.txt";
        std::fs::write(path, "before\nneedle\nafter\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        let mut app = load_app(&args(&["--cached", "needle"])).unwrap();
        select(app.grep_view.as_mut().unwrap(), |kind| {
            matches!(kind, Kind::Match { .. })
        });
        std::fs::write(path, "inserted\nbefore\nneedle\nafter\n").unwrap();
        git(&["add", "."]);
        let previous_visual = std::env::var_os("VISUAL");
        std::env::set_var("VISUAL", "code");
        key(&mut app, KeyCode::Char('e'));
        match previous_visual {
            Some(value) => std::env::set_var("VISUAL", value),
            None => std::env::remove_var("VISUAL"),
        }
        let command = app.pending_editor.take().expect("editor command");
        let mut expected = git::repository_root().unwrap().join(path).into_os_string();
        expected.push(":3:1");
        assert!(command.get_args().any(|arg| arg == expected), "{command:?}");
    }

    #[test]
    fn editor_key_maps_source_lines_to_working_files() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::create_dir("nested").unwrap();
        let path = "nested/file space.rs";
        std::fs::write(path, "before\nneedle\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        std::fs::write(path, "staged\nbefore\nneedle\n").unwrap();
        git(&["add", "."]);
        std::fs::write(path, "working\nstaged\nbefore\nneedle\n").unwrap();
        std::fs::write("nested/loose file.rs", "untracked\nneedle\n").unwrap();
        // Attributes must not suppress positions: grep searches raw text.
        std::fs::write(".gitattributes", "*.rs diff=readable\n").unwrap();
        git(&["config", "diff.readable.textconv", "sed '1d'"]);
        let previous_visual = std::env::var_os("VISUAL");
        std::env::set_var("VISUAL", "code");
        for (options, file, line) in [
            (vec!["needle"], path, 4),
            (vec!["--cached", "needle"], path, 4),
            (vec!["needle", "HEAD"], path, 4),
            (
                vec!["--untracked", "needle", "--", "nested/loose file.rs"],
                "nested/loose file.rs",
                2,
            ),
        ] {
            let mut app = load_app(&args(&options)).unwrap();
            select(app.grep_view.as_mut().unwrap(), |kind| {
                matches!(kind, Kind::Match { .. })
            });
            key(&mut app, KeyCode::Char('e'));
            let command = app.pending_editor.take().expect("editor command");
            // Git's root spelling differs from canonicalize() on Windows:
            // C:/... versus \\?\C:\.... Use the same root as the editor target.
            let mut positioned = git::repository_root().unwrap().join(file).into_os_string();
            positioned.push(format!(":{line}:1"));
            assert!(
                command.get_args().any(|arg| arg == positioned),
                "{command:?}"
            );
            assert_eq!(app.mode, Mode::Grep);
            assert!(app.status.is_none(), "{:?}", app.status);
        }
        match previous_visual {
            Some(value) => std::env::set_var("VISUAL", value),
            None => std::env::remove_var("VISUAL"),
        }
        let mut app = load_app(&args(&["needle"])).unwrap();
        std::fs::remove_file(path).unwrap();
        key(&mut app, KeyCode::Char('e'));
        assert!(app.pending_editor.is_none());
        assert!(app.status.is_some());
        // A bare repository must never treat its own files as working files.
        git(&["clone", "--bare", "-q", ".", "bare.git"]);
        std::env::set_current_dir("bare.git").unwrap();
        let mut bare = load_app(&args(&["needle", "HEAD"])).unwrap();
        select(bare.grep_view.as_mut().unwrap(), |kind| {
            matches!(kind, Kind::Match { .. })
        });
        key(&mut bare, KeyCode::Char('e'));
        assert!(bare.pending_editor.is_none());
        assert!(bare.status.is_some());
    }

    #[test]
    fn files_streamed_after_folding_all_arrive_folded() {
        let directory = TestDirectory::new();
        let mut view = fixture(directory.path());
        view.action(Action::FoldAll);
        let mut parser = Parser::new(
            git::Repository::checked_out(directory.path().to_owned()),
            vec![Source::Worktree],
        );
        let mut files = parser
            .feed(b"plain\0\x32\0needle six\nlib/d.rs\0\x31\0needle seven\nlib/d.rs\0\x32\0needle eight\n")
            .unwrap();
        files.extend(parser.finish().unwrap());
        view.extend(files);
        let shown: Vec<_> = view
            .rows
            .iter()
            .filter_map(|row| match view.nodes[row.node].kind {
                Kind::Match { file, hit } => Some(view.files[file].hits[hit].text.to_string()),
                _ => None,
            })
            .collect();
        // Single matches stay visible since there is nothing to fold.
        assert_eq!(shown, ["needle four"]);
    }

    #[test]
    fn filtered_single_file_folders_keep_explicit_fold_controls_and_state() {
        let directory = TestDirectory::new();
        let mut view = fixture(directory.path());
        let folder = view
            .nodes
            .iter()
            .position(|node| matches!(&node.kind, Kind::Directory(name) if name == "src"))
            .unwrap();
        view.toggle_fold(folder);
        view.rebuild();
        assert!(!has_hit(&view, 0));
        view.action(Action::Extension(b"md".to_vec()));
        assert!(!has_hit(&view, 0));
        let row = view
            .rows
            .iter()
            .find(
                |row| matches!(&view.nodes[row.node].kind, Kind::Directory(name) if name == "src"),
            )
            .unwrap();
        assert!(view.foldable(row.node));
        assert!(view.line(*row).to_string().contains("▶ src/"));
        view.action(Action::Reset);
        assert!(
            !has_hit(&view, 0),
            "restoring filters preserves the folder's fold choice"
        );
        view.action(Action::FoldAll);
        view.action(Action::FoldAll);
        assert!(has_hit(&view, 0));
        select(&mut view, |kind| {
            matches!(kind, Kind::Match { file: 0, .. })
        });
        view.action(Action::Fold);
        assert!(matches!(
            view.nodes[view.rows[view.cursor].node].kind,
            Kind::File(0)
        ));
        assert!(!has_hit(&view, 0));
        view.action(Action::HideExtension);
        assert!(view.hidden.contains(b"rs".as_slice()));
        view.action(Action::Reset);
        assert!(
            !has_hit(&view, 0),
            "filter reset does not expand folded files"
        );
        assert!(view.find(&"needle two".into(), false));
        assert!(matches!(
            view.nodes[view.rows[view.cursor].node].kind,
            Kind::Match { file: 0, hit: 1 }
        ));
        assert!(view.find(&"needle one".into(), true));
    }

    #[test]
    fn extension_buttons_and_empty_filters_use_visible_unicode_hit_regions() {
        let directory = TestDirectory::new();
        let mut view = View::parse(
            git::Repository::checked_out(directory.path().to_owned()),
            vec![Source::Worktree],
            "dir/first.界\0\x31\0needle\ndir/second.rs\0\x31\0needle\nplain\0\x31\0needle\n"
                .as_bytes(),
        )
        .unwrap();
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        terminal
            .draw(|frame| view.draw(frame, frame.area(), None, None))
            .unwrap();
        let (button, _) = view
            .buttons
            .iter()
            .find(|(_, action)| matches!(action, Action::Extension(ext) if ext == "界".as_bytes()))
            .unwrap()
            .clone();
        assert!(!view.click(button.x, button.y));
        assert!(view.hidden.contains("界".as_bytes()));
        for ext in [b"rs".to_vec(), Vec::new()] {
            view.action(Action::Extension(ext));
        }
        assert!(view.rows.is_empty());
        terminal
            .draw(|frame| view.draw(frame, frame.area(), None, None))
            .unwrap();
        assert!(terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
            .contains("All matches hidden"));
        let reset = view.buttons[0].0;
        view.click(reset.x, reset.y);
        assert_eq!(view.hidden.len(), 0);
        assert!(!view.rows.is_empty());
    }

    #[test]
    fn match_navigation_preserves_sources_paths_and_results_on_return() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        std::fs::create_dir("src").unwrap();
        std::fs::write("src/a.rs", "needle committed\nsame\nneedle initial\n").unwrap();
        std::fs::write("src/b.md", "needle notes\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        let original = git(&["rev-parse", "HEAD"]);
        std::fs::write("src/a.rs", "needle staged\nsame\nneedle staged second\n").unwrap();
        git(&["add", "src/a.rs"]);
        std::fs::write("src/a.rs", "needle working\nsame\nneedle working second\n").unwrap();
        std::fs::write("loose.rs", "needle untracked\n").unwrap();
        for (options, expected) in [
            (vec!["needle"], "needle working"),
            (vec!["--cached", "needle"], "needle staged"),
            (vec!["needle", "HEAD"], "needle committed"),
            (
                vec!["--untracked", "needle", "--", "loose.rs"],
                "needle untracked",
            ),
        ] {
            let mut app = load_app(&args(&options)).unwrap();
            let view = app.grep_view.as_mut().unwrap();
            let node = view
                .rows
                .iter()
                .position(|row| match view.nodes[row.node].kind {
                    Kind::Match { file, hit } => {
                        view.files[file].hits[hit].text.to_string() == expected
                    }
                    _ => false,
                })
                .unwrap();
            view.cursor = node;
            let rows = view.rows.iter().map(|row| row.node).collect::<Vec<_>>();
            key(&mut app, KeyCode::Enter);
            assert_eq!(app.history, History::Blame, "{:?}", app.status);
            let line = app.commits[app.selected].blame().unwrap();
            assert_eq!(
                line.code
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>(),
                expected
            );
            assert!(app.file_view());
            key(&mut app, KeyCode::Backspace);
            key(&mut app, KeyCode::Char('B'));
            assert_eq!(app.history, History::Blame, "{:?}", app.status);
            assert!(!app.file_view());
            key(&mut app, KeyCode::Backspace);
            assert_eq!(app.mode, Mode::Grep);
            let view = app.grep_view.as_ref().unwrap();
            assert_eq!(view.cursor, node);
            assert_eq!(
                view.rows.iter().map(|row| row.node).collect::<Vec<_>>(),
                rows
            );
        }
        let mut historical = load_app(&args(&["needle", "HEAD"])).unwrap();
        git(&["add", "src/a.rs"]);
        git(&["commit", "-qm", "advance"]);
        let view = historical.grep_view.as_mut().unwrap();
        select(view, |kind| matches!(kind, Kind::Match { file: 0, hit: 0 }));
        historical.open_grep_match();
        assert_eq!(historical.commits[historical.selected].hash, original);
        std::env::set_current_dir(directory.path().join("src")).unwrap();
        let nested = load_app(&args(&["needle", "--", "a.rs"])).unwrap();
        assert_eq!(nested.grep_view.unwrap().files[0].path, b"src/a.rs");
    }
    #[test]
    fn quotes_are_searched_in_the_whole_repository() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::create_dir("src").unwrap();
        std::fs::write("top.rs", "quoted phrase\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "quote"]);
        std::env::set_current_dir("src").unwrap();
        let repository = git::Repository::main().unwrap();
        let quote =
            load_quote(repository, "quoted phrase", "HEAD", &git::Cancel::default()).unwrap();
        assert_eq!(quote.view.match_count(), 1);
    }
    #[test]
    fn revisions_after_an_option_terminator_open_the_pinned_file() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        for pattern in ["needle", "--cached"] {
            let before = format!("{pattern} before");
            std::fs::write("file.rs", format!("{before}\n")).unwrap();
            git(&["add", "."]);
            git(&["commit", "-qm", "before"]);
            let original = git(&["rev-parse", "HEAD"]);
            let mut app = load_app(&args(&["--", pattern, "HEAD", "--", "file.rs"])).unwrap();
            assert_eq!(app.grep_view.as_ref().unwrap().match_count(), 1);
            select(app.grep_view.as_mut().unwrap(), |kind| {
                matches!(kind, Kind::Match { .. })
            });
            std::fs::write("file.rs", format!("{pattern} after\n")).unwrap();
            git(&["add", "."]);
            git(&["commit", "-qm", "after"]);
            app.open_grep_match();
            assert_eq!(app.history, History::Blame, "{:?}", app.status);
            assert_eq!(app.commits[app.selected].hash, original);
            assert_eq!(
                app.commits[app.selected]
                    .blame()
                    .unwrap()
                    .code
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>(),
                before
            );
            key(&mut app, KeyCode::Backspace);
            assert_eq!(app.mode, Mode::Grep);
        }
    }

    fn mouse(app: &mut App, kind: MouseEventKind, x: u16, y: u16) {
        input::handle(
            Event::Mouse(MouseEvent {
                kind,
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            }),
            app,
        );
    }

    #[test]
    fn keyboard_mouse_search_and_filters_share_the_same_tree_state() {
        let directory = TestDirectory::new();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Grep;
        app.history = History::Grep;
        app.grep_view = Some(fixture(directory.path()));
        let mut terminal = Terminal::new(TestBackend::new(80, 7)).unwrap();
        terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        for _ in 0..4 {
            mouse(&mut app, MouseEventKind::ScrollDown, 0, 3);
        }
        terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        assert!(app.grep_view.as_ref().unwrap().offset > 0);
        key(&mut app, KeyCode::Home);
        terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        assert_eq!(app.grep_view.as_ref().unwrap().offset, 0);
        key(&mut app, KeyCode::Char('Z'));
        key(&mut app, KeyCode::Char('/'));
        for c in "needle two".chars() {
            key(&mut app, KeyCode::Char(c));
        }
        key(&mut app, KeyCode::Enter);
        let view = app.grep_view.as_ref().unwrap();
        assert!(matches!(
            view.nodes[view.rows[view.cursor].node].kind,
            Kind::Match { file: 0, hit: 1 }
        ));
        key(&mut app, KeyCode::Char('z'));
        assert!(!has_hit(app.grep_view.as_ref().unwrap(), 0));
        key(&mut app, KeyCode::Char('t'));
        assert!(app
            .grep_view
            .as_ref()
            .unwrap()
            .hidden
            .contains(b"rs".as_slice()));
        key(&mut app, KeyCode::Char('T'));
        assert!(app.grep_view.as_ref().unwrap().hidden.is_empty());
        terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        let (button, _) = app
            .grep_view
            .as_ref()
            .unwrap()
            .buttons
            .iter()
            .find(|(_, action)| matches!(action, Action::Extension(ext) if ext == b"md"))
            .unwrap()
            .clone();
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            button.x,
            button.y,
        );
        assert!(app
            .grep_view
            .as_ref()
            .unwrap()
            .hidden
            .contains(b"md".as_slice()));
        key(&mut app, KeyCode::Char('h'));
        let cursor = app.grep_view.as_ref().unwrap().cursor;
        mouse(&mut app, MouseEventKind::ScrollDown, 0, 3);
        assert_eq!(app.grep_view.as_ref().unwrap().cursor, cursor);
        key(&mut app, KeyCode::Esc);
        assert!(app.help.is_none());
        key(&mut app, KeyCode::Esc);
        assert!(!app.quit, "Esc is not a quit key");
        key(&mut app, KeyCode::Char('q'));
        assert!(app.quit);
    }

    #[test]
    fn snippet_syntax_preserves_git_match_emphasis() {
        let mut hit = Hit::new(Location::Line(2), "let café = \x1b[1;31mneedle\x1b[m;\r");
        hit.highlight(" \x1b[34mlet\x1b[0m café = \x1b[35mneedle\x1b[0m;");
        assert_eq!(hit.text.to_string(), "let café = needle;");
        assert!(hit
            .text
            .spans
            .iter()
            .any(|span| { span.content == "let" && span.style.fg == Some(Color::Blue) }));
        assert!(hit.text.spans.iter().any(|span| {
            span.content == "needle"
                && span.style.fg == Some(Color::Red)
                && span.style.add_modifier.contains(Modifier::BOLD)
        }));
    }

    #[test]
    fn matching_options_literal_flags_binary_files_and_git_errors_are_kept_distinct() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file.rs", "Needle\n--no-color-moved\n--cached").unwrap();
        std::fs::write("binary", b"Needle\0binary").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        git(&["config", "color.grep.filename", "red bold"]);
        git(&["config", "color.grep.linenumber", "green"]);
        git(&["config", "grep.column", "true"]);
        let load = |values: &[&str]| load_app(&args(values)).map(|app| app.grep_view.unwrap());
        assert_eq!(load(&["-i", "needle"]).unwrap().match_count(), 1);
        assert_eq!(load(&["-ri", "needle"]).unwrap().match_count(), 1);
        assert_eq!(load(&["-e", "--no-color-moved"]).unwrap().match_count(), 1);
        assert!(matches!(
            load(&["-e", "--cached"]).unwrap().sources[0],
            Source::Worktree
        ));
        let plain = load(&["--no-color", "-F", "Needle"]).unwrap();
        assert_eq!(plain.files[0].path, b"file.rs");
        assert_eq!(plain.files[0].hits[0].text, Line::raw("Needle"));
        assert_eq!(load(&["absent"]).unwrap().match_count(), 0);
        assert!(load(&["-E", "("]).is_err());
        assert!(load(&["--count", "Needle"]).is_err());
        assert!(load(&["-e"]).is_err());
        assert!(load(&["Needle", "HEAD^{tree}"]).is_err());
        // Git reads a suffix after REV:path as part of the path.
        let error = load(&["Needle", "HEAD:"]).err().unwrap();
        assert!(error.contains("names a tree"), "{error}");
    }

    #[test]
    fn long_pattern_options_git_lacks_are_rejected() {
        // Git grep only has the short -e and -f forms.
        for option in ["--regexp=needle", "--file=patterns", "--regexp", "--file"] {
            let error = arguments(&args(&[option, "needle"])).err();
            assert!(error.is_some_and(|e| e.contains("unsupported")), "{option}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn nul_delimited_paths_keep_colons_newlines_and_non_utf8_bytes() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        // Parsing must preserve arbitrary bytes even on filesystems that
        // only permit UTF-8 names (such as this test's macOS filesystem).
        let raw = b"odd:\n\xff.rs";
        let mut record = raw.to_vec();
        record.extend_from_slice(b"\0\x31\0needle raw path\n");
        let parsed = View::parse(
            git::Repository::checked_out(directory.path().to_owned()),
            vec![Source::Worktree],
            &record,
        )
        .unwrap();
        assert_eq!(parsed.files[0].path, raw);
        let path = "odd:\n界.rs".as_bytes();
        std::fs::write(git::raw_path(path), "needle raw path\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "odd path"]);
        let mut app = load_app(&args(&["needle"])).unwrap();
        assert_eq!(app.grep_view.as_ref().unwrap().files[0].path, path);
        select(app.grep_view.as_mut().unwrap(), |kind| {
            matches!(kind, Kind::Match { .. })
        });
        app.open_grep_match();
        assert_eq!(app.history, History::Blame, "{:?}", app.status);
        assert_eq!(app.commits[app.selected].blame().unwrap().source_path, path);
    }
    #[test]
    fn compact_matches_align_unicode_names_without_folding_single_findings() {
        let directory = TestDirectory::new();
        let mut view = View::parse(git::Repository::checked_out(directory.path().to_owned()), vec![Source::Worktree],
            "src/界.rs\0\x31\0needle one\nsrc/界.rs\0\x31\x32\0needle two\nsingle/a.md\0\x31\0needle solo\n".as_bytes()).unwrap();
        // Only matching lines: neither folders nor files spend header rows.
        assert_eq!(view.rows.len(), 3);
        assert!(!view
            .rows
            .iter()
            .any(|row| matches!(view.nodes[row.node].kind, Kind::File(_))));
        let text: Vec<_> = view
            .rows
            .iter()
            .map(|row| view.line(*row).to_string())
            .collect();
        let first = text
            .iter()
            .find(|text| text.contains("needle one"))
            .unwrap();
        let second = text
            .iter()
            .find(|text| text.contains("needle two"))
            .unwrap();
        assert!(first.contains("▼ src/界.rs: 1:"), "{first}");
        assert!(!second.contains("界.rs"));
        assert_eq!(
            Span::raw(&first[..first.find("needle").unwrap()]).width(),
            Span::raw(&second[..second.find("needle").unwrap()]).width()
        );
        select(&mut view, |kind| {
            matches!(kind, Kind::Match { file: 1, .. })
        });
        view.action(Action::Fold);
        assert!(has_hit(&view, 1), "one finding needs no file fold");
        assert!(
            view.focused_path_node().is_none(),
            "single-finding ancestors need no cursor"
        );
    }

    #[test]
    fn row_actions_use_a_folder_only_once_it_is_chosen() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        std::fs::create_dir_all("src/deep").unwrap();
        for (file, subject) in [
            ("src/deep/a.rs", "first file"),
            ("src/deep/b.rs", "second file"),
            ("src/c.rs", "third file"),
        ] {
            std::fs::write(file, "needle\n").unwrap();
            git(&["add", "."]);
            git(&["commit", "-qm", subject]);
        }
        let mut view = View::parse(
            git::Repository::checked_out(std::env::current_dir().unwrap()),
            vec![Source::Worktree],
            b"src/deep/a.rs\0\x31\0needle\nsrc/deep/b.rs\0\x31\0needle\nsrc/c.rs\0\x31\0needle\n",
        )
        .unwrap();
        let commits = |view: &View| view.path_history().unwrap().load().unwrap().commits.len();
        // The folder is highlighted for folding, but the match is selected.
        assert!(view.focused_path_node().is_some());
        let item = view.item().unwrap();
        assert_eq!(item.title, "src/deep/a.rs:1");
        assert_eq!(item.path.as_deref(), Some(&b"src/deep/a.rs"[..]));
        assert_eq!(commits(&view), 1);
        view.move_horizontal(false);
        let item = view.item().unwrap();
        assert_eq!(item.title, "src/");
        assert_eq!(item.path.as_deref(), Some(&b"src"[..]));
        assert_eq!(item.line, None);
        assert_eq!(commits(&view), 3);
        // The choice belongs to its row.
        view.move_by(1);
        assert_eq!(view.item().unwrap().title, "src/deep/b.rs:1");
        view.move_by(-1);
        assert_eq!(view.item().unwrap().title, "src/deep/a.rs:1");
        // Clicking the innermost folder chooses it, though it is also the default.
        view.move_by(1);
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        terminal
            .draw(|frame| view.draw(frame, frame.area(), None, None))
            .unwrap();
        let (button, _) = *(view.fold_buttons.iter())
            .find(|(rect, node)| {
                rect.y == view.origin
                    && matches!(&view.nodes[*node].kind, Kind::Directory(path) if path == "src/deep")
            })
            .unwrap();
        view.click(button.right() - 1, button.y);
        assert_eq!(view.item().unwrap().title, "src/deep/");
        assert_eq!(commits(&view), 2);
        view.move_horizontal(true);
        assert_eq!(view.item().unwrap().title, "src/deep/a.rs:1");
    }

    #[test]
    fn path_cursor_skips_single_findings_and_updates_after_filtering() {
        let directory = TestDirectory::new();
        let mut view = View::parse(
            git::Repository::checked_out(directory.path().to_owned()), vec![Source::Worktree],
            b"src/deep/a.rs\0\x31\0needle one\nsrc/b.md\0\x31\0needle two\nplain\0\x31\0needle three\n",
        ).unwrap();
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        terminal
            .draw(|frame| view.draw(frame, frame.area(), None, None))
            .unwrap();
        let focused = view.focused_path_node().unwrap();
        assert!(matches!(&view.nodes[focused].kind, Kind::Directory(path) if path == "src"));
        let highlighted: String = (0..80)
            .filter_map(|x| {
                let cell = &terminal.backend().buffer()[(x, view.origin)];
                (cell.bg == Color::Cyan).then(|| cell.symbol())
            })
            .collect();
        assert_eq!(highlighted, "src/");
        assert!(view.fold_buttons.iter().all(|(_, node)| *node == focused));
        view.move_horizontal(false);
        assert_eq!(view.focused_path_node(), Some(focused));
        view.move_horizontal(true); // The folder is the last useful target: pan immediately.
        assert_eq!(view.horizontal, 4);
        view.action(Action::Extension(b"md".to_vec()));
        assert!(view.focused_path_node().is_none());
        terminal
            .draw(|frame| view.draw(frame, frame.area(), None, None))
            .unwrap();
        assert!(view.fold_buttons.is_empty());
        assert!(!(0..80).any(|x| terminal.backend().buffer()[(x, view.origin)].bg == Color::Cyan));
        view.action(Action::Fold);
        assert!(has_hit(&view, 0));
        select(&mut view, |kind| {
            matches!(kind, Kind::Match { file: 2, .. })
        });
        assert!(view.focused_path_node().is_none());
    }

    #[test]
    fn equivalent_folder_and_file_folds_share_one_cursor_and_mouse_target() {
        let directory = TestDirectory::new();
        let mut view = View::parse(
            git::Repository::checked_out(directory.path().to_owned()), vec![Source::Worktree],
            b"docs/nested/index.html\0\x31\0reflog one\ndocs/nested/index.html\0\x32\0reflog two\ndocs/notes.md\0\x31\0reflog notes\n",
        ).unwrap();
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        let file = view.path_node(view.rows[0]).unwrap();
        assert_eq!(
            view.fold_components(file).len(),
            2,
            "docs has an additional matching file"
        );
        assert_eq!(view.fold_path_components(file)[1].0, "nested/index.html");
        view.action(Action::Extension(b"md".to_vec()));
        assert_eq!(view.fold_components(file), vec![file]);
        assert_eq!(
            view.fold_path_components(file)[0].0,
            "docs/nested/index.html"
        );
        terminal
            .draw(|frame| view.draw(frame, frame.area(), None, None))
            .unwrap();
        let highlighted: String = (0..80)
            .filter_map(|x| {
                let cell = &terminal.backend().buffer()[(x, view.origin)];
                (cell.bg == Color::Cyan).then(|| cell.symbol())
            })
            .collect();
        assert_eq!(highlighted, "docs/nested/index.html");
        assert!(!folder_focused(&view));
        view.move_horizontal(false);
        assert_eq!(view.focused_path_node(), Some(file));
        view.move_horizontal(true);
        assert_eq!(
            view.horizontal, 4,
            "there is no redundant folder stop before panning"
        );
        view.move_horizontal(false);
        view.action(Action::Fold);
        assert!(matches!(
            view.nodes[view.rows[view.cursor].node].kind,
            Kind::File(0)
        ));
        view.action(Action::Fold);
        terminal
            .draw(|frame| view.draw(frame, frame.area(), None, None))
            .unwrap();
        let (button, target) = view.fold_buttons[0];
        assert_eq!(target, file);
        view.click(button.x + 2, button.y); // Clicking docs folds the same group as the filename.
        assert!(matches!(
            view.nodes[view.rows[view.cursor].node].kind,
            Kind::File(0)
        ));
        view.action(Action::Fold);
        view.action(Action::Reset);
        assert_eq!(
            view.fold_components(file).len(),
            2,
            "restoring sibling findings splits the targets again"
        );
    }

    #[test]
    fn menus_offer_history_only_for_committed_files_and_folders() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        std::fs::create_dir_all("new/deep").unwrap();
        std::fs::create_dir("src").unwrap();
        std::fs::write("src/old.rs", "needle\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add a file"]);
        for file in ["src/new.rs", "new/deep/a.rs", "new/deep/b.rs"] {
            std::fs::write(file, "needle\n").unwrap();
        }
        git(&["add", "."]);
        let mut view = View::parse(
            git::Repository::checked_out(std::env::current_dir().unwrap()),
            vec![Source::Worktree],
            b"new/deep/a.rs\0\x31\0needle\nnew/deep/b.rs\0\x31\0needle\nsrc/new.rs\0\x31\0needle\nsrc/old.rs\0\x31\0needle\n",
        )
        .unwrap();
        let mut offered = std::collections::BTreeMap::new();
        for row in 0..view.rows.len() {
            view.move_to(row);
            for _ in 0..2 {
                let item = view.item().unwrap();
                let opened = view.path_history().and_then(|history| history.load());
                let history = item.has_history();
                assert_eq!(opened.is_ok(), history, "{}", item.title);
                offered.insert(item.title, history);
                // Then the folder in its path, if there is one.
                view.move_horizontal(false);
            }
        }
        for (title, history) in [
            ("new/deep/a.rs:1", false),
            ("new/deep/", false),
            ("src/new.rs:1", false),
            ("src/old.rs:1", true),
            ("src/", true),
        ] {
            assert_eq!(offered.get(title), Some(&history), "{title}: {offered:?}");
        }
    }

    #[test]
    fn right_clicking_a_folder_in_a_path_selects_it() {
        let directory = TestDirectory::new();
        let mut view = View::parse(
            git::Repository::checked_out(directory.path().to_owned()),
            vec![Source::Worktree],
            b"src/deep/a.rs\0\x31\0needle\nsrc/deep/b.rs\0\x31\0needle\nsrc/c.rs\0\x31\0needle\n",
        )
        .unwrap();
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        terminal
            .draw(|frame| view.draw(frame, frame.area(), None, None))
            .unwrap();
        let (button, _) = *(view.fold_buttons.iter())
            .find(|(_, node)| {
                matches!(&view.nodes[*node].kind, Kind::Directory(path) if path == "src/deep")
            })
            .unwrap();
        assert!(view.select_at(button.x, button.y));
        assert_eq!(view.item().unwrap().title, "src/deep/");
        // Elsewhere on the row, the match itself is selected.
        assert!(view.select_at(79, button.y));
        assert_eq!(view.item().unwrap().title, "src/deep/a.rs:1");
    }

    #[test]
    fn a_folder_folded_by_clicking_stays_selected() {
        let directory = TestDirectory::new();
        let mut view = View::parse(
            git::Repository::checked_out(directory.path().to_owned()),
            vec![Source::Worktree],
            b"src/deep/a.rs\0\x31\0needle\nsrc/deep/a.rs\0\x32\0needle\nsrc/deep/b.rs\0\x31\0needle\nsrc/c.rs\0\x31\0needle\n",
        )
        .unwrap();
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        // The first click selects the folder, and the second one folds it.
        for _ in 0..2 {
            terminal
                .draw(|frame| view.draw(frame, frame.area(), None, None))
                .unwrap();
            let (button, _) = *(view.fold_buttons.iter())
                .find(|(_, node)| {
                    matches!(&view.nodes[*node].kind, Kind::Directory(path) if path == "src/deep")
                })
                .unwrap();
            view.click(button.x, button.y);
            assert_eq!(view.item().unwrap().title, "src/deep/");
        }
        assert!(!has_hit(&view, 0));
    }

    #[test]
    fn visible_path_cursor_selects_folders_and_pans_beyond_the_filename() {
        let directory = TestDirectory::new();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Grep;
        app.history = History::Grep;
        app.grep_view = Some(View::parse(
            git::Repository::checked_out(directory.path().to_owned()), vec![Source::Worktree],
            "界/sub/a.rs\0\x31\0needle one\n界/sub/a.rs\0\x32\0needle two\n界/sub/b.rs\0\x31\0needle sibling\n界/other.rs\0\x31\0needle three\n".as_bytes(),
        ).unwrap());
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        key(&mut app, KeyCode::Down); // The selected continuation gains a path cursor too.
        terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        let view = app.grep_view.as_ref().unwrap();
        let y = view.origin + 1;
        let highlighted: String = (0..80)
            .filter_map(|x| {
                let cell = &terminal.backend().buffer()[(x, y)];
                (cell.bg == Color::Cyan).then(|| cell.symbol())
            })
            .collect();
        assert_eq!(highlighted, "a.rs");
        for _ in 0..2 {
            key(&mut app, KeyCode::Right);
        }
        terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        assert_eq!(
            app.grep_view.as_ref().unwrap().horizontal,
            8,
            "drawing must not undo manual panning"
        );
        key(&mut app, KeyCode::Up);
        terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        assert_eq!(app.grep_view.as_ref().unwrap().horizontal, 8);
        key(&mut app, KeyCode::Down);
        for expected in [4, 0] {
            key(&mut app, KeyCode::Left);
            assert_eq!(app.grep_view.as_ref().unwrap().horizontal, expected);
            assert!(!folder_focused(app.grep_view.as_ref().unwrap()));
        }
        key(&mut app, KeyCode::Left);
        assert!(folder_focused(app.grep_view.as_ref().unwrap()));
        key(&mut app, KeyCode::Right);
        assert!(!folder_focused(app.grep_view.as_ref().unwrap()));
        key(&mut app, KeyCode::Left);
        key(&mut app, KeyCode::Char('z'));
        let view = app.grep_view.as_ref().unwrap();
        assert!(!has_hit(view, 0) && !has_hit(view, 1) && has_hit(view, 2));
        assert!(view
            .line(view.rows[view.cursor])
            .to_string()
            .contains("▶ 界/sub/"));
        key(&mut app, KeyCode::Char('z')); // Unfold the selected folder.
        assert!(has_hit(app.grep_view.as_ref().unwrap(), 0));
        key(&mut app, KeyCode::Char('z')); // Default cursor is back on the filename.
        let view = app.grep_view.as_ref().unwrap();
        assert!(matches!(
            view.nodes[view.rows[view.cursor].node].kind,
            Kind::File(0)
        ));
        key(&mut app, KeyCode::Char('z'));
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Left);
        key(&mut app, KeyCode::Char('q'));
        assert!(app.quit);
    }

    #[test]
    fn repeated_hits_leave_hidden_filename_padding_unmarked() {
        let directory = TestDirectory::new();
        let mut view = View::parse(
            git::Repository::checked_out(directory.path().to_owned()),
            vec![Source::Worktree],
            b"needle.ts\0\x31\0const needle = 1\nneedle.ts\0\x32\0export default needle\n",
        )
        .unwrap();
        let mut terminal = Terminal::new(TestBackend::new(60, 5)).unwrap();
        terminal
            .draw(|frame| view.draw(frame, frame.area(), Some(&"needle".into()), None))
            .unwrap();
        let marked: String = (0..60)
            .filter_map(|x| {
                let cell = &terminal.backend().buffer()[(x, view.origin + 1)];
                cell.modifier
                    .contains(Modifier::UNDERLINED)
                    .then(|| cell.symbol())
            })
            .collect();
        assert_eq!(marked, "needle");
        assert!(view.matches(view.rows[1], Some(&"needle.ts".into())));
    }

    #[test]
    fn focused_unicode_components_remain_visible_and_override_search_highlights() {
        let directory = TestDirectory::new();
        let mut view = View::parse(
            git::Repository::checked_out(directory.path().to_owned()),
            vec![Source::Worktree],
            "界/very-long-directory/a.rs\0\x31\0needle\n界/very-long-directory/a.rs\0\x32\0needle two\n界/very-long-directory/b.rs\0\x31\0needle sibling\n界/other.rs\0\x31\0needle other\n".as_bytes(),
        )
        .unwrap();
        let mut terminal = Terminal::new(TestBackend::new(12, 5)).unwrap();
        terminal
            .draw(|frame| view.draw(frame, frame.area(), Some(&"a.rs".into()), Some(0)))
            .unwrap();
        assert!(view.horizontal > 0);
        let highlighted: String = (0..12)
            .filter_map(|x| {
                let cell = &terminal.backend().buffer()[(x, view.origin)];
                (cell.bg == Color::Cyan).then(|| cell.symbol())
            })
            .collect();
        assert_eq!(highlighted, "a.rs");
        let baseline = view.horizontal;
        view.move_horizontal(true);
        terminal
            .draw(|frame| view.draw(frame, frame.area(), None, None))
            .unwrap();
        assert_eq!(view.horizontal, baseline + 4);
        view.move_horizontal(false);
        assert_eq!(view.horizontal, baseline);
        view.move_horizontal(false);
        view.move_horizontal(false);
        view.move_horizontal(false); // Clamp at the first component.
        terminal
            .draw(|frame| view.draw(frame, frame.area(), None, None))
            .unwrap();
        assert_eq!(view.horizontal, 2);
        assert_eq!(terminal.backend().buffer()[(0, view.origin)].symbol(), "界");
        assert_eq!(
            terminal.backend().buffer()[(0, view.origin)].bg,
            Color::Cyan
        );
    }

    #[test]
    fn inline_nested_directories_fold_independently_and_restore_selection() {
        let directory = TestDirectory::new();
        let mut view = View::parse(
            git::Repository::checked_out(directory.path().to_owned()), vec![Source::Worktree],
            "界/sub/a.rs\0\x31\0needle one\n界/sub/b.rs\0\x31\0needle two\n界/other.rs\0\x31\0needle three\n".as_bytes(),
        ).unwrap();
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        assert_eq!(view.rows.len(), 3);
        assert!(view
            .line(view.rows[0])
            .to_string()
            .contains("界/sub/a.rs:1:"));
        view.cursor = 2;
        terminal
            .draw(|frame| view.draw(frame, frame.area(), None, None))
            .unwrap();
        let (button, folder) = *view.fold_buttons.iter().find(|(_, node)| matches!(&view.nodes[*node].kind, Kind::Directory(path) if path == "界/sub")).unwrap();
        view.click(button.right() - 1, button.y);
        assert!(
            has_hit(&view, 0) && has_hit(&view, 1),
            "first click only focuses the folder"
        );
        assert_eq!(view.focused_path_node(), Some(folder));
        view.click(button.right() - 1, button.y);
        assert!(!has_hit(&view, 0) && !has_hit(&view, 1));
        assert!(has_hit(&view, 2));
        assert_eq!(view.rows[view.cursor].node, folder);
        assert!(view
            .line(view.rows[view.cursor])
            .to_string()
            .contains("▶ 界/sub/"));
        terminal
            .draw(|frame| view.draw(frame, frame.area(), None, None))
            .unwrap();
        let (button, _) = *view
            .fold_buttons
            .iter()
            .find(|(_, node)| *node == folder)
            .unwrap();
        view.click(button.x, button.y);
        assert!(matches!(
            view.nodes[view.rows[view.cursor].node].kind,
            Kind::Match { file: 0, hit: 0 }
        ));
        assert!(has_hit(&view, 1));
        // The outer path component folds both the nested folder and its sibling.
        terminal
            .draw(|frame| view.draw(frame, frame.area(), None, None))
            .unwrap();
        let (button, _) = *view.fold_buttons.iter().find(|(_, node)| matches!(&view.nodes[*node].kind, Kind::Directory(path) if path == "界")).unwrap();
        view.click(button.x, button.y);
        assert_eq!(
            view.rows.len(),
            3,
            "changing components only moves the path cursor"
        );
        view.click(button.x, button.y);
        assert_eq!(view.rows.len(), 1);
        assert!(view.find(&"界/sub/b.rs".into(), false));
        assert!(matches!(
            view.nodes[view.rows[view.cursor].node].kind,
            Kind::Match { file: 1, hit: 0 }
        ));
    }

    #[test]
    fn viewport_filenames_keep_fold_and_result_clicks_distinct_when_panned() {
        let directory = TestDirectory::new();
        let records = (1..=6)
            .map(|line| format!("界.rs\0{line}\0needle {line}\n"))
            .collect::<String>();
        let mut view = View::parse(
            git::Repository::checked_out(directory.path().to_owned()),
            vec![Source::Worktree],
            records.as_bytes(),
        )
        .unwrap();
        let mut terminal = Terminal::new(TestBackend::new(70, 8)).unwrap();
        let area = Rect::new(3, 1, 60, 3);
        view.cursor = 1;
        view.offset = 1;
        view.horizontal = 1;
        view.reveal_path = false;
        terminal
            .draw(|frame| view.draw(frame, area, None, None))
            .unwrap();
        let y = view.origin;
        let text: String = (0..70)
            .map(|x| terminal.backend().buffer()[(x, y)].symbol())
            .collect();
        // The wide glyph's second terminal cell is blank in TestBackend.
        assert!(
            text.contains('界') && text.contains(".rs:2: needle 2"),
            "{text}"
        );
        let button = view.fold_buttons[0].0;
        assert!(matches!(
            view.nodes[view.fold_buttons[0].1].kind,
            Kind::File(0)
        ));
        assert!(!view.click(button.right() - 1, button.y));
        assert!(!has_hit(&view, 0));
        terminal
            .draw(|frame| view.draw(frame, area, None, None))
            .unwrap();
        assert!(!view.click(area.x + 15, view.origin)); // Expand the collapsed header.
        terminal
            .draw(|frame| view.draw(frame, area, None, None))
            .unwrap();
        assert_eq!(view.cursor, 0);
        let button = view.fold_buttons[0].0;
        assert!(view.click(button.right() + 3, button.y)); // First match's code opens it.
        assert!(has_hit(&view, 0));
    }

    #[test]
    fn enter_opens_matches_and_folds_headers() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::create_dir_all("docs/nested").unwrap();
        std::fs::write("docs/nested/index.html", "needle\nneedle\n").unwrap();
        std::fs::write("docs/notes.md", "needle\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        let mut app = load_app(&args(&["needle"])).unwrap();
        let notes = |view: &View| {
            view.files
                .iter()
                .position(|file| file.path == b"docs/notes.md")
                .unwrap()
        };
        let view = app.grep_view.as_mut().unwrap();
        let file = notes(view);
        select(
            view,
            |kind| matches!(kind, Kind::Match { file: found, .. } if *found == file),
        );
        // Its folder is the only fold target, but Enter still opens the match.
        assert!(view.focused_path_node().is_some());
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.history, History::Blame, "{:?}", app.status);
        key(&mut app, KeyCode::Backspace);
        assert_eq!(app.history, History::Grep);
        key(&mut app, KeyCode::Char('z'));
        let view = app.grep_view.as_ref().unwrap();
        assert!(matches!(
            view.nodes[view.rows[view.cursor].node].kind,
            Kind::Directory(_)
        ));
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.history, History::Grep);
        assert!(
            has_hit(app.grep_view.as_ref().unwrap(), file),
            "Enter expands a header"
        );
    }

    #[test]
    fn search_from_a_collapsed_group_starts_at_its_position() {
        let directory = TestDirectory::new();
        let mut view = View::parse(
            git::Repository::checked_out(directory.path().to_owned()),
            vec![Source::Worktree],
            b"a.rs\x001\x00alpha\nsrc/x.rs\x001\x00alpha\nsrc/x.rs\x002\x00beta\nsrc/y.rs\x001\x00beta\nz.rs\x001\x00alpha\n",
        )
        .unwrap();
        let found = |view: &View| match view.nodes[view.rows[view.cursor].node].kind {
            Kind::Match { file, hit } => (file, hit),
            ref kind => panic!("{kind:?}"),
        };
        let folder = view
            .nodes
            .iter()
            .position(|node| matches!(&node.kind, Kind::Directory(name) if name == "src"))
            .unwrap();
        view.toggle_fold(folder);
        view.rebuild();
        select(&mut view, |kind| matches!(kind, Kind::Directory(_)));
        assert!(view.find(&"alpha".into(), true));
        assert_eq!(found(&view), (0, 0), "backward from the folder");
        view.collapsed.clear();
        let file = view
            .nodes
            .iter()
            .position(|node| matches!(node.kind, Kind::File(1)))
            .unwrap();
        view.toggle_fold(file);
        view.rebuild();
        select(&mut view, |kind| matches!(kind, Kind::File(1)));
        assert!(view.find(&"alpha".into(), false));
        assert_eq!(found(&view), (1, 0), "forward into the file");
    }

    #[test]
    fn searching_a_path_finds_every_hit_in_its_file() {
        let directory = TestDirectory::new();
        let mut view = View::parse(
            git::Repository::checked_out(directory.path().to_owned()),
            vec![Source::Worktree],
            b"a.rs\x001\x00one\na.rs\x002\x00two\nb.rs\x001\x00three\n",
        )
        .unwrap();
        let found = |view: &View| match view.nodes[view.rows[view.cursor].node].kind {
            Kind::Match { file, hit } => (file, hit),
            ref kind => panic!("{kind:?}"),
        };
        select(&mut view, |kind| matches!(kind, Kind::Match { hit: 0, .. }));
        assert!(view.find(&"a.rs".into(), false));
        assert_eq!(found(&view), (0, 1), "the cursor row shows the path");
    }

    #[test]
    fn revisions_naming_the_same_commit_share_one_source() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file.rs", "needle\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        git(&["branch", "other"]);
        let app = load_app(&args(&["needle", "HEAD", "other"])).unwrap();
        let view = app.grep_view.unwrap();
        assert_eq!(view.match_count(), 1);
        let labels: Vec<_> = view
            .roots
            .iter()
            .map(|root| match view.nodes[*root].kind {
                Kind::Source(source) => view.sources[source].label().to_owned(),
                ref kind => panic!("{kind:?}"),
            })
            .collect();
        assert_eq!(labels, ["HEAD, other"]);
    }

    #[test]
    fn paths_after_the_first_pathspec_stay_paths_when_they_name_refs() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        for folder in ["src", "docs"] {
            std::fs::create_dir(folder).unwrap();
            std::fs::write(format!("{folder}/file.rs"), "needle\n").unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        git(&["branch", "docs"]);
        let app = load_app(&args(&["needle", "src", "docs"])).unwrap();
        let view = app.grep_view.unwrap();
        assert_eq!(view.match_count(), 2);
        assert_eq!(view.sources.len(), 1);
    }

    #[test]
    fn top_level_paths_git_finds_ambiguous_are_left_for_git_to_reject() {
        let directory = TestDirectory::new();
        let cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::create_dir("docs").unwrap();
        std::fs::write("docs/file.rs", "needle\n").unwrap();
        git(&["add", "."]);
        // `:/docs` names both this commit and the docs path, which Git
        // rejects rather than glog calling it a commit.
        git(&["commit", "-qm", "touch docs"]);
        drop(cwd);
        let _cwd = CurrentDirGuard::enter(&directory.path().join("docs"));
        let error = load_app(&args(&["needle", ":/docs"])).err().unwrap();
        assert!(error.contains("both revision and filename"), "{error}");
    }

    #[test]
    fn names_git_finds_ambiguous_are_left_for_git_to_reject() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::create_dir("docs").unwrap();
        std::fs::write("docs/file.rs", "needle\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        git(&["branch", "docs"]);
        assert!(load_app(&args(&["needle", "docs"])).is_err());
        let app = load_app(&args(&["needle", "docs", "--"])).unwrap();
        assert_eq!(app.grep_view.unwrap().sources.len(), 2);

        // A commit and a blob whose hashes share the prefix 6fcd.
        let commit = crate::git::tests::trimmed(crate::git::tests::succeed(
            crate::git::tests::git_command(&[
                "commit-tree",
                "-m",
                "one",
                "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
            ])
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000"),
        ));
        assert_eq!(commit, "6fcd7e022d64ef730315723069433b15932358e0");
        std::fs::write("blob", "99864\n").unwrap();
        assert_eq!(
            git(&["hash-object", "-w", "blob"]),
            "6fcdc3c88b4b256c7cb2b32e840461ea4dfc5f8b"
        );
        assert!(load_app(&args(&["needle", "6fcd"])).is_err());
    }
}
