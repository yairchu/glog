use std::{path::PathBuf, process::Command};

use crate::git;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Textconv {
    Allowed,
    Disabled,
}

/// The source used for editor line mapping. Index blobs are captured when
/// the view loads, so later staging cannot change the meaning of its line numbers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Worktree,
    Revision(String),
    Index(Result<String, String>),
}

impl Source {
    pub fn capture(repository: &git::Repository, path: &[u8], version: &git::Version) -> Self {
        match version {
            git::Version::Revision(revision) => Self::Revision(revision.clone()),
            git::Version::Index => Self::Index(file_blob(repository, path, "")),
            git::Version::ConflictStage(stage) => {
                Self::Index(file_blob(repository, path, &format!(":{stage}")))
            }
            git::Version::Worktree | git::Version::Untracked => Self::Worktree,
        }
    }
}

fn file_blob(repository: &git::Repository, path: &[u8], revision: &str) -> Result<String, String> {
    let path = git::raw_path(path);
    let relative = if path.is_absolute() {
        path.canonicalize()
            .map_err(|error| error.to_string())?
            .strip_prefix(
                repository
                    .work_tree()?
                    .canonicalize()
                    .map_err(|error| error.to_string())?,
            )
            .map_err(|_| "file path is outside the repository")?
            .to_owned()
    } else {
        path
    };
    let mut spec = revision.as_bytes().to_vec();
    spec.push(b':');
    append_tree_path(&mut spec, &relative);
    let output = git::read_command_at(Some(repository))
        .args(["rev-parse", "--verify"])
        .arg(git::raw_path(&spec))
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(git::stderr_message(
            "Could not resolve the matched file",
            &output.stderr,
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn append_tree_path(spec: &mut Vec<u8>, path: &std::path::Path) {
    spec.extend(git::path_bytes(path).iter().copied().map(|byte| {
        if cfg!(windows) && byte == b'\\' {
            b'/'
        } else {
            byte
        }
    }));
}

pub struct Target {
    root: PathBuf,
    path: PathBuf,
    line: Option<u32>,
    column_prefix: String,
    /// The result-side blob, when the displayed file is not the working tree.
    blob: Option<String>,
    revision: Option<String>,
    textconv: Textconv,
}

pub(crate) struct Failure {
    pub message: String,
    pub diagnosis: Option<git::BackgroundRead<Option<String>>>,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            message,
            diagnosis: None,
        }
    }
}

impl Target {
    /// A selected line in a file snapshot. All views share the same mapping
    /// from this snapshot to the working file.
    pub fn from_file(
        repository: &git::Repository,
        path: &[u8],
        line: Option<u32>,
        source: &Source,
        textconv: Textconv,
    ) -> Result<Self, String> {
        let root = repository.work_tree()?.to_owned();
        let blob = match source {
            Source::Worktree => None,
            Source::Revision(revision) => Some(file_blob(repository, path, revision)?),
            Source::Index(blob) => Some(blob.clone()?),
        };
        Ok(Self {
            root,
            path: git::raw_path(path),
            line,
            column_prefix: String::new(),
            blob,
            revision: match source {
                Source::Revision(revision) => Some(revision.clone()),
                _ => None,
            },
            textconv,
        })
    }

    pub fn from_patch(
        root: PathBuf,
        path: PathBuf,
        patch: &str,
        row: usize,
        worktree: bool,
        textconv: Textconv,
    ) -> Self {
        let blob = if worktree {
            None
        } else {
            crate::hunk::file_headers(patch)
                .filter_map(|text| {
                    let ids = text.strip_prefix("index ")?;
                    let (_, result) = ids.split_whitespace().next()?.split_once("..")?;
                    Some(result.to_owned())
                })
                .last()
                .filter(|id| {
                    (4..=64).contains(&id.len())
                        && id.bytes().all(|b| b.is_ascii_hexdigit())
                        && id.bytes().any(|b| b != b'0')
                })
        };
        let line = crate::hunk::position(patch, row).map(|position| position.new.max(1));
        Self {
            root,
            path,
            line,
            column_prefix: String::new(),
            blob,
            revision: None,
            textconv,
        }
    }

    pub fn with_column_prefix(mut self, prefix: String) -> Self {
        self.column_prefix = prefix;
        self
    }

    pub fn with_version(mut self, version: Option<git::Version>) -> Self {
        if let Some(git::Version::Revision(revision)) = version {
            self.revision = Some(revision);
        }
        self
    }

    fn missing_path_reason(&self, cancel: &git::Cancel) -> Option<String> {
        let revision = self.revision.as_ref()?;
        let relative = if self.path.is_absolute() {
            self.path.strip_prefix(&self.root).ok()?
        } else {
            &self.path
        };
        // Both paths must be visible to Git's rename detection.
        let output = git::output_cancellable(
            git::read_command_in(&self.root)
                .args([
                    "diff",
                    "--name-status",
                    "-z",
                    "--find-renames",
                    "--diff-filter=DR",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-relative",
                    "--no-exit-code",
                    "--no-quiet",
                    revision,
                    "HEAD",
                    "--",
                ])
                .env("GIT_NO_LAZY_FETCH", "1"),
            cancel,
        )
        .ok()?;
        if !output.status.success() {
            return None;
        }
        let mut fields = output.stdout.split(|&byte| byte == 0);
        while let (Some(status), Some(old)) = (fields.next(), fields.next()) {
            if status.starts_with(b"R") {
                let new = fields.next()?;
                if git::raw_path(old) == relative {
                    return Some(format!(
                        "Git detects a rename to {} in HEAD.",
                        git::raw_path(new).display()
                    ));
                }
            } else if status == b"D" && git::raw_path(old) == relative {
                return Some(
                    "Git reports a deletion between the historical version and HEAD.".into(),
                );
            }
        }

        let mut spec = b"HEAD:".to_vec();
        append_tree_path(&mut spec, relative);
        let exists_in_head = git::output_cancellable(
            git::read_command_in(&self.root)
                .args(["cat-file", "-e"])
                .arg(git::raw_path(&spec))
                .env("GIT_NO_LAZY_FETCH", "1"),
            cancel,
        )
        .ok()?
        .status
        .success();
        exists_in_head.then(|| "The path still exists in HEAD.".into())
    }

    fn unavailable_path(&self) -> Result<Option<String>, String> {
        let path = self.root.join(&self.path);
        let unavailable = match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => None,
            Ok(metadata) if metadata.is_dir() => {
                Some(format!("{} is a directory.", path.display()))
            }
            Ok(_) => Some(format!(
                "{} is not a regular working-tree file.",
                path.display()
            )),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                Some(format!(
                    "{} is missing from the working tree.",
                    path.display()
                ))
            }
            Err(error) => return Err(format!("Could not inspect {}: {error}", path.display())),
        };
        Ok(unavailable)
    }

    fn working_line(&self) -> Result<Option<u32>, String> {
        // Textconv may change the number and meaning of lines. Its displayed
        // positions cannot be translated through a diff of the raw blobs.
        if self.line.is_some() && self.textconv == Textconv::Allowed && self.uses_textconv()? {
            return Ok(None);
        }
        if let (Some(line), Some(blob)) = (self.line, &self.blob) {
            let output = self
                .git()
                .args([
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--no-relative",
                    "--unified=0",
                    "--inter-hunk-context=0",
                    "--no-renames",
                    "--no-exit-code",
                    "--no-quiet",
                ])
                .arg(blob)
                .arg("--")
                .arg(&self.path)
                .env("GIT_NO_LAZY_FETCH", "1")
                .output()
                .map_err(|error| error.to_string())?;
            if !output.status.success() {
                return Err(format!(
                    "Could not locate the working-tree line: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            return Ok(Some(map_line(
                line,
                &String::from_utf8_lossy(&output.stdout),
            )));
        }
        Ok(self.line)
    }

    fn git(&self) -> Command {
        let mut command = git::patch_command_in(&self.root);
        command.arg("--literal-pathspecs");
        command
    }

    fn uses_textconv(&self) -> Result<bool, String> {
        let output = self
            .git()
            .args(["check-attr", "-z", "diff", "--"])
            .arg(&self.path)
            .output()
            .map_err(|error| error.to_string())?;
        if !output.status.success() {
            return Err(git::stderr_message(
                "Could not read Git attributes",
                &output.stderr,
            ));
        }
        let driver = output
            .stdout
            .split(|&b| b == 0)
            .nth(2)
            .ok_or("Missing Git diff attribute")?;
        if matches!(driver, b"set" | b"unset" | b"unspecified") {
            return Ok(false);
        }
        let mut key = std::ffi::OsString::from("diff.");
        key.push(git::raw_path(driver));
        key.push(".textconv");
        let output = self
            .git()
            .args(["config", "--get"])
            .arg(key)
            .output()
            .map_err(|error| error.to_string())?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(git::stderr_message(
                "Could not read textconv configuration",
                &output.stderr,
            )),
        }
    }

    pub(crate) fn command(self) -> Result<Command, Failure> {
        if let Some(message) = self.unavailable_path()? {
            let diagnosis = self.revision.is_some().then(|| {
                git::BackgroundRead::start(move |cancel| self.missing_path_reason(cancel))
            });
            return Err(Failure { message, diagnosis });
        }
        let line = self.working_line()?;
        let editor = editor_command::Editor::new()
            .map_err(|error| format!("Could not load editor; set VISUAL or EDITOR: {error}"))?;
        let path = self.root.join(self.path);
        let program = editor.open(&path);
        let program = std::path::Path::new(program.get_program())
            .file_stem()
            .and_then(|name| name.to_str());
        let units = match program {
            Some("vi" | "vim" | "nvim") => self.column_prefix.len(),
            Some("code" | "code-insiders" | "codium") => self.column_prefix.encode_utf16().count(),
            _ => self.column_prefix.chars().count(),
        };
        let column = u32::try_from(units).unwrap_or(u32::MAX).saturating_add(1);
        Ok(command_at(&editor, &path, line, column))
    }
}

#[cfg(test)]
fn command_for(
    editor: &editor_command::Editor,
    path: &std::path::Path,
    line: Option<u32>,
) -> Command {
    command_at(editor, path, line, 1)
}

fn command_at(
    editor: &editor_command::Editor,
    path: &std::path::Path,
    line: Option<u32>,
    column: u32,
) -> Command {
    #[cfg(target_os = "macos")]
    if let Some(line) = line {
        let command = editor.open(path);
        if std::path::Path::new(command.get_program()).file_name() == Some("xed".as_ref()) {
            let args: Vec<_> = command.get_args().collect();
            let mut positioned = Command::new(command.get_program());
            positioned.args(&args[..args.len() - 1]);
            positioned.args(["--line", &line.to_string()]).arg(path);
            return positioned;
        }
    }
    let mut command = match line {
        Some(line) => editor.open_at(path, line, column),
        None => editor.open(path),
    };
    // The crate's generic path:line:column formatter uses Path::display(),
    // which loses non-UTF-8 bytes. Preserve the original path in that argument.
    if let Some(line) = line.filter(|_| path.to_str().is_none()) {
        let args: Vec<_> = command.get_args().map(std::ffi::OsStr::to_owned).collect();
        if args
            .last()
            .is_some_and(|arg| arg == format!("{}:{line}:{column}", path.display()).as_str())
        {
            let mut exact = path.as_os_str().to_owned();
            exact.push(format!(":{line}:{column}"));
            let mut corrected = Command::new(command.get_program());
            corrected.args(&args[..args.len() - 1]).arg(exact);
            command = corrected;
        }
    }
    let program = std::path::Path::new(command.get_program())
        .file_stem()
        .and_then(|name| name.to_str());
    if line.is_some()
        && matches!(program, Some("code" | "code-insiders" | "codium"))
        && !command.get_args().any(|arg| arg == "-g" || arg == "--goto")
    {
        command.arg("--goto");
    }
    command
}

/// Map unchanged lines exactly; replaced/deleted lines land on the nearest
/// replacement or surviving line. Zero-length old ranges insert *after* start.
fn map_line(line: u32, patch: &str) -> u32 {
    let mut offset = 0_i64;
    for header in patch.lines().filter_map(crate::hunk::header) {
        let [(old, count)] = header.old[..] else {
            continue;
        };
        let (new, added) = header.new;
        // Empty ranges name the preceding line, not their first line.
        let old = old.saturating_add(u32::from(count == 0));
        let new = new.saturating_add(u32::from(added == 0));
        if line < old {
            break;
        }
        if line < old.saturating_add(count) {
            return new
                .saturating_add((line - old).min(added.saturating_sub(1)))
                .max(1);
        }
        offset = i64::from(new) + i64::from(added) - i64::from(old) - i64::from(count);
    }
    (i64::from(line) + offset).clamp(1, i64::from(u32::MAX)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ansi;
    use std::path::Path;

    fn editor(command: &str) -> editor_command::Editor {
        editor_command::EditorBuilder::new()
            .string(Some(command))
            .build()
            .unwrap()
    }

    #[test]
    fn vscode_goto_preserves_user_arguments_and_paths() {
        for program in [
            "code",
            "code-insiders",
            "codium",
            "/Applications/VS Code/bin/code",
        ] {
            let config = format!("'{program}' --wait --reuse-window");
            let command = command_for(&editor(&config), Path::new("/repo/file space.rs"), Some(42));
            assert_eq!(command.get_program(), program);
            assert_eq!(
                command.get_args().collect::<Vec<_>>(),
                [
                    "--wait",
                    "--reuse-window",
                    "/repo/file space.rs:42:1",
                    "--goto"
                ]
            );
        }
        for flag in ["-g", "--goto"] {
            let command = command_for(
                &editor(&format!("code {flag}")),
                Path::new("/file"),
                Some(3),
            );
            assert_eq!(command.get_args().collect::<Vec<_>>(), [flag, "/file:3:1"]);
        }
        let command = command_for(&editor("code"), Path::new("/file"), None);
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["/file"]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn xcode_uses_a_separate_line_option() {
        let command = command_for(
            &editor("xed --wait"),
            Path::new("/repo/file space"),
            Some(42),
        );
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["--wait", "--line", "42", "/repo/file space"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn editor_line_arguments_preserve_non_utf8_paths() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let path = Path::new(OsStr::from_bytes(b"/repo/file-\xff.rs"));
        let command = command_for(&editor("code"), path, Some(2));
        assert_eq!(
            command.get_args().next().unwrap().as_bytes(),
            b"/repo/file-\xff.rs:2:1"
        );
        let command = command_for(&editor("vim"), path, Some(2));
        assert!(command.get_args().any(|arg| arg == path));
    }

    #[test]
    fn patch_positions_count_result_lines_and_skip_deletions() {
        let patch = "diff --git a/f b/f\nindex aaaa..bbbb 100644\n--- a/f\n+++ b/f\n@@ -10,4 +10,5 @@\n context\n-old\n+new\n+extra\n\n tail\n\\ No newline at end of file\n@@ -30 +31 @@\n-last\n+end\n";
        for (row, expected) in [
            (0, None),
            (4, Some(10)),
            (5, Some(10)),
            (6, Some(11)),
            (7, Some(11)),
            (8, Some(12)),
            (9, Some(13)),
            (10, Some(14)),
            (13, Some(31)),
            (14, Some(31)),
        ] {
            let target = Target::from_patch(
                PathBuf::new(),
                "f".into(),
                patch,
                row,
                false,
                Textconv::Allowed,
            );
            assert_eq!(target.line, expected, "row {row}");
        }
        let combined = "diff --cc f\nindex aaaa,bbbb..cccc\n@@@ -3,2 -3,2 +3,3 @@@\n  context\n- old\n +new\n++extra\n";
        for (row, line) in [(2, 3), (3, 3), (4, 4), (5, 4), (6, 5)] {
            let target = Target::from_patch(
                PathBuf::new(),
                "f".into(),
                combined,
                row,
                false,
                Textconv::Allowed,
            );
            assert_eq!(target.line, Some(line), "combined row {row}");
            assert_eq!(target.blob.as_deref(), Some("cccc"));
        }
    }

    #[test]
    fn line_translation_handles_insertions_deletions_and_replacements() {
        let patch = "@@ -0,0 +1,2 @@\n+a\n+b\n@@ -4,2 +5,0 @@\n-old\n-gone\n@@ -9,2 +9,3 @@\n-old\n-old\n+new\n+new\n+extra\n";
        for (line, expected) in [
            (1, 3),
            (3, 5),
            (4, 6),
            (5, 6),
            (6, 6),
            (8, 8),
            (9, 9),
            (10, 10),
            (11, 12),
        ] {
            assert_eq!(map_line(line, patch), expected, "line {line}");
        }
        assert_eq!(map_line(1, "@@ -1,2 +0,0 @@\n-a\n-b\n"), 1);
    }

    #[test]
    fn textconv_patch_positions_do_not_become_working_file_lines() {
        use crate::git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::create_dir("nested").unwrap();
        std::fs::write(".gitattributes", "nested/* diff=readable\n").unwrap();
        git(&["config", "diff.readable.textconv", "sed '1d'"]);
        std::fs::write("nested/file space", "header\none\nold\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        std::fs::write("nested/file space", "header\none\nnew\n").unwrap();
        git(&["add", "."]);
        std::env::set_current_dir("nested").unwrap();

        for (args, worktree) in [
            (
                vec!["diff", "--cached", "--textconv", "--full-index"],
                false,
            ),
            (
                vec!["show", "--format=", "--textconv", "--full-index"],
                false,
            ),
            (vec!["diff", "--textconv", "--full-index"], true),
        ] {
            if args[0] == "show" {
                git(&["commit", "-qm", "change"]);
            } else if worktree {
                std::fs::write("file space", "header\none\nnewer\n").unwrap();
            }
            let patch = git(&args);
            let row = patch
                .lines()
                .position(|line| line.starts_with("+new"))
                .unwrap();
            let target = Target::from_patch(
                directory.path().into(),
                "nested/file space".into(),
                &patch,
                row,
                worktree,
                Textconv::Allowed,
            );
            assert_eq!(target.line, Some(2), "the displayed line is transformed");
            assert_eq!(target.working_line().unwrap(), None, "{args:?}");

            // Status and expanded submodules explicitly disable textconv,
            // so the same attributes must not suppress their raw positions.
            let mut raw_args = args.clone();
            raw_args.push("--no-textconv");
            let raw = git(&raw_args);
            let row = raw
                .lines()
                .position(|line| line.starts_with("+new"))
                .unwrap();
            let target = Target::from_patch(
                directory.path().into(),
                "nested/file space".into(),
                &raw,
                row,
                worktree,
                Textconv::Disabled,
            );
            assert_eq!(target.working_line().unwrap(), Some(3), "{raw_args:?}");
        }
    }

    #[test]
    fn collapsed_show_file_opens_at_its_first_change() {
        use crate::git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        let original = (1..=25).map(|n| format!("line {n}\n")).collect::<String>();
        std::fs::write("file.txt", &original).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "original"]);
        std::fs::write("file.txt", original.replace("line 10\n", "changed\n")).unwrap();
        git(&["commit", "-qam", "change"]);
        let mut app = crate::git::load_show_app(&[]).unwrap();
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.file.is_some())
            .unwrap();
        if !app.show_rows[app.show_cursor].folded {
            app.toggle_show_file();
        }
        let target = app.show_editor_target(app.show_cursor).unwrap();
        assert_eq!(target.line, Some(10));
    }

    #[test]
    fn wrapped_show_editor_targets_source_columns_after_historical_line_mapping() {
        use crate::git::tests::{git, CurrentDirGuard, TestDirectory};
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use ratatui::{backend::TestBackend, Terminal};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        for (source, width, utf16_column, byte_column) in [
            ("abcdefghijklmnopqrst", 10, 10, 10),
            ("hello world again", 14, 13, 13),
            ("\tabcdefghijklmnop", 10, 2, 2),
            ("界界界界界界界", 10, 5, 13),
            ("😀😀😀😀😀😀", 10, 9, 17),
            ("éééééééé", 6, 11, 16),
        ] {
            std::fs::write("file space.txt", format!("{source}\n")).unwrap();
            git(&["add", "."]);
            git(&["commit", "-qm", "snapshot"]);
            let mut app = crate::git::load_show_app(&[]).unwrap();
            if let Some(folded) = app.show_rows.iter().position(|row| row.folded) {
                app.show_cursor = folded;
                app.toggle_show_file();
            }
            app.show_cursor = app
                .show_rows
                .iter()
                .position(|row| ansi::plain(&row.text) == format!("+{source}"))
                .unwrap_or_else(|| panic!("source={source:?} rows={:?}", app.show_rows));
            let mut terminal = Terminal::new(TestBackend::new(width, 9)).unwrap();
            terminal
                .draw(|frame| crate::ui::draw(frame, &mut app))
                .unwrap();
            app.move_by(1, 1);
            terminal
                .draw(|frame| crate::ui::draw(frame, &mut app))
                .unwrap();
            assert_eq!(app.show_cursor_continuation(), 1, "{source:?}");
            std::fs::write("file space.txt", format!("inserted\n{source}\n")).unwrap();
            for (program, column) in [("code", utf16_column), ("vim", byte_column)] {
                let previous_visual = std::env::var_os("VISUAL");
                std::env::set_var("VISUAL", program);
                crate::input::handle(
                    Event::Key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE)),
                    &mut app,
                );
                match previous_visual {
                    Some(value) => std::env::set_var("VISUAL", value),
                    None => std::env::remove_var("VISUAL"),
                }
                let command = app
                    .pending_editor
                    .take()
                    .unwrap_or_else(|| panic!("{:?}", app.status));
                let mut path = crate::git::repository_root()
                    .unwrap()
                    .join("file space.txt")
                    .into_os_string();
                if program == "code" {
                    path.push(format!(":2:{column}"));
                    assert!(
                        command.get_args().any(|arg| arg == path),
                        "source={source:?}: {command:?}"
                    );
                } else {
                    assert!(
                        command
                            .get_args()
                            .any(|arg| arg == format!("+call cursor(2, {column})").as_str()),
                        "source={source:?}: {command:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn staged_and_historical_lines_follow_worktree_edits() {
        use crate::git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("file space", "one\ntwo\nthree\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        std::fs::write("file space", "one\nnew\nthree\n").unwrap();
        git(&["add", "."]);
        let patch = git(&["diff", "--cached", "--full-index", "--color=always"]);
        let row = patch
            .lines()
            .position(|line| ansi::plain(line) == "+new")
            .unwrap();
        std::fs::write("file space", "intro\none\nnew\nthree\n").unwrap();
        git(&["config", "diff.relative", "true"]);
        git(&["config", "diff.interHunkContext", "20"]);
        let target = Target::from_patch(
            directory.path().into(),
            "file space".into(),
            &patch,
            row,
            false,
            Textconv::Allowed,
        );
        assert_eq!(target.working_line().unwrap(), Some(3));
        // The same patch remains meaningful after it becomes a commit.
        git(&["commit", "-qm", "change"]);
        assert_eq!(target.working_line().unwrap(), Some(3));
        std::fs::remove_file("file space").unwrap();
        assert!(target
            .unavailable_path()
            .unwrap()
            .unwrap()
            .ends_with("is missing from the working tree."));
    }

    #[test]
    fn historical_editor_explains_renames_through_replaced_directories() {
        use crate::git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::create_dir("old").unwrap();
        std::fs::write("old/source.txt", "content unique to this file\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add file"]);
        let revision = git(&["rev-parse", "HEAD"]);
        let target = Target::from_file(
            &git::Repository::main().unwrap(),
            b"old/source.txt",
            Some(1),
            &Source::Revision(revision.trim().to_owned()),
            Textconv::Allowed,
        )
        .unwrap();

        git(&["mv", "old/source.txt", "new.txt"]);
        std::fs::remove_dir("old").unwrap();
        std::fs::write("old", "replaces the old directory\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "rename file and replace directory"]);

        let error = target.missing_path_reason(&git::Cancel::default()).unwrap();
        assert!(
            error.ends_with("Git detects a rename to new.txt in HEAD."),
            "{error}"
        );
    }

    #[test]
    fn historical_editor_explains_renames_when_a_directory_replaces_the_file() {
        use crate::git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("old", "content unique to this file\n").unwrap();
        git(&["add", "old"]);
        git(&["commit", "-qm", "add file"]);
        let revision = git(&["rev-parse", "HEAD"]);
        let target = Target::from_file(
            &git::Repository::main().unwrap(),
            b"old",
            Some(1),
            &Source::Revision(revision.trim().to_owned()),
            Textconv::Allowed,
        )
        .unwrap();

        git(&["mv", "old", "new.txt"]);
        std::fs::create_dir("old").unwrap();
        std::fs::write("old/child.txt", "replacement directory entry\n").unwrap();
        git(&["add", "old"]);
        git(&["commit", "-qm", "replace old path with a directory"]);

        let error = target.missing_path_reason(&git::Cancel::default()).unwrap();
        assert!(
            error.ends_with("Git detects a rename to new.txt in HEAD."),
            "{error}"
        );
    }

    fn finish_diagnosis(app: &mut crate::app::App) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !app.poll_editor_diagnosis() {
            assert!(
                std::time::Instant::now() < deadline,
                "editor diagnosis timed out"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn historical_show_editor_explains_missing_paths() {
        use crate::git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("old name.txt", "content unique to this file\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add file"]);
        let revision = git(&["rev-parse", "HEAD"]);
        let mut app = crate::git::load_show_app(&[revision.trim().to_owned()]).unwrap();
        if let Some(folded) = app.show_rows.iter().position(|row| row.folded) {
            app.show_cursor = folded;
            app.toggle_show_file();
        }
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| ansi::plain(&row.text) == "+content unique to this file")
            .unwrap();

        std::fs::remove_file("old name.txt").unwrap();
        app.request_editor();
        assert!(app
            .message()
            .unwrap()
            .ends_with("is missing from the working tree."));
        let now = std::time::Instant::now();
        assert!(!app.poll_activity(now));
        assert!(app.poll_activity(now + std::time::Duration::from_millis(200)));
        assert!(app
            .activity
            .text()
            .unwrap()
            .contains("Checking historical path"));

        use crossterm::event::{Event, KeyCode, KeyEvent};
        let press = |app: &mut crate::app::App, code| {
            crate::input::handle(Event::Key(KeyEvent::from(code)), app);
        };
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.mode, crate::app::Mode::Show);
        assert!(!app.poll_editor_diagnosis());
        assert!(app.poll_activity(now + std::time::Duration::from_millis(250)));
        assert!(app.activity.text().is_none());

        app.request_editor();
        let cursor = app.show_cursor;
        press(&mut app, KeyCode::Up);
        assert_ne!(app.show_cursor, cursor);
        assert!(!app.poll_editor_diagnosis());
        app.show_cursor = cursor;

        app.request_editor();
        finish_diagnosis(&mut app);
        assert!(app
            .status
            .as_deref()
            .unwrap()
            .ends_with("The path still exists in HEAD."));
        assert!(app.pending_editor.is_none());

        git(&["restore", "old name.txt"]);
        git(&["mv", "old name.txt", "new name.txt"]);
        git(&["commit", "-qm", "rename file"]);
        app.request_editor();
        finish_diagnosis(&mut app);
        assert!(app
            .status
            .as_deref()
            .unwrap()
            .ends_with("Git detects a rename to new name.txt in HEAD."));
        assert!(app.pending_editor.is_none());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("new name.txt", "old name.txt").unwrap();
            app.request_editor();
            finish_diagnosis(&mut app);
            let message = app.message().unwrap();
            assert!(
                message.contains("is not a regular working-tree file"),
                "{message}"
            );
            assert!(
                message.ends_with("Git detects a rename to new name.txt in HEAD."),
                "{message}"
            );
            assert!(app.pending_editor.is_none());
            std::fs::remove_file("old name.txt").unwrap();
        }

        git(&["rm", "new name.txt"]);
        git(&["commit", "-qm", "delete file"]);
        app.request_editor();
        finish_diagnosis(&mut app);
        assert!(app
            .status
            .as_deref()
            .unwrap()
            .ends_with("Git reports a deletion between the historical version and HEAD."));
        assert!(app.pending_editor.is_none());
    }

    #[test]
    fn show_editor_explains_a_file_deleted_by_the_selected_commit() {
        use crate::git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write("deleted.txt", "deleted content\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "add file"]);
        git(&["rm", "deleted.txt"]);
        git(&["commit", "-qm", "delete file"]);

        let mut app = crate::git::load_show_app(&["HEAD".into()]).unwrap();
        if let Some(folded) = app.show_rows.iter().position(|row| row.folded) {
            app.show_cursor = folded;
            app.toggle_show_file();
        }
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| ansi::plain(&row.text) == "-deleted content")
            .unwrap();
        app.request_editor();
        finish_diagnosis(&mut app);

        let message = app.status.as_deref().unwrap();
        assert!(message.contains("Git reports a deletion"), "{message}");
        assert!(app.pending_editor.is_none());
    }

    #[test]
    fn expanded_untracked_files_keep_raw_editor_line_positions() {
        use crate::git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q"]);
        std::fs::write(".gitattributes", "*.txt diff=readable\n").unwrap();
        git(&["config", "diff.readable.textconv", "sed '1d'"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        std::fs::write("new.txt", "header\none\ntwo\n").unwrap();
        let mut app = crate::git::load_diff_app(&[]).unwrap();
        app.show_cursor = app.show_rows.iter().position(|row| row.folded).unwrap();
        app.toggle_show_file();
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| ansi::plain(&row.text) == "+two")
            .unwrap();

        let previous_visual = std::env::var_os("VISUAL");
        std::env::set_var("VISUAL", "code");
        app.request_editor();
        match previous_visual {
            Some(value) => std::env::set_var("VISUAL", value),
            None => std::env::remove_var("VISUAL"),
        }
        let command = app.pending_editor.expect("editor command");
        // Git's repository root can use a different path spelling than
        // canonicalize() on Windows (C:/... versus \\?\C:\...).
        let mut positioned = crate::git::repository_root()
            .unwrap()
            .join("new.txt")
            .into_os_string();
        positioned.push(":3:1");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [positioned.as_os_str(), "--goto".as_ref()],
            "the untracked patch shows raw lines despite its textconv attribute"
        );
    }
}
