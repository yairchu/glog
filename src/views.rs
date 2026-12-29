//! Session-level views keep their own navigation and followed-reference stacks.
use std::collections::HashMap;

use crate::app::{App, WatchSource};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum View {
    #[default]
    StatusLog,
    Branches,
    Stashes,
    Reflog,
    Files,
    /// Offered only while bisecting, or once open.
    Bisect,
    Original,
    /// A command typed at the colon prompt, until Escape closes it.
    Command(CommandId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CommandId(u64);

/// How many typed commands to keep. Each may hold a large log in memory.
const MAX_COMMANDS: usize = 3;

struct OpenCommand {
    id: CommandId,
    label: String,
    args: Vec<String>,
    /// The view it was typed in, to return to when closed.
    origin: View,
    viewed: u64,
}

#[derive(Default)]
pub(crate) struct Session {
    active: View,
    pub saved: HashMap<View, Box<App>>,
    pub original_label: Option<&'static str>,
    /// Whether a bisection was in progress when the view menu last opened.
    /// Kept from then so the options do not change under an open menu.
    bisecting: bool,
    /// In the order typed.
    commands: Vec<OpenCommand>,
    /// Counts views shown, to number commands and order when they were seen.
    clock: u64,
    /// The version of a newly installed glog that `:restart` would open.
    pub installed: Option<String>,
}

impl Session {
    pub fn active(&self) -> View {
        self.active
    }

    /// Mark a view as the one shown, returning the one it replaces.
    pub fn activate(&mut self, view: View) -> View {
        self.clock += 1;
        if let View::Command(id) = view {
            if let Some(command) = self.commands.iter_mut().find(|command| command.id == id) {
                command.viewed = self.clock;
            }
        }
        std::mem::replace(&mut self.active, view)
    }

    pub fn in_command(&self) -> bool {
        matches!(self.active, View::Command(_))
    }

    /// Activate a new view for a command typed in the active one, `typed_in`.
    /// Retyping a command replaces its view. Otherwise the command unseen for
    /// longest makes way when there are too many.
    pub fn open_command(&mut self, label: String, args: Vec<String>, typed_in: Box<App>) {
        let id = CommandId(self.clock);
        let origin = self.activate(View::Command(id));
        self.saved.insert(origin, typed_in);
        let replaced = self
            .commands
            .iter()
            .position(|command| command.label == label)
            .or_else(|| {
                (self.commands.len() >= MAX_COMMANDS).then(|| {
                    (0..self.commands.len()).min_by_key(|&index| self.commands[index].viewed)
                })?
            });
        self.commands.push(OpenCommand {
            id,
            label,
            args,
            origin,
            viewed: self.clock,
        });
        if let Some(index) = replaced {
            self.remove_command(index);
        }
    }

    pub fn active_command_args(&self) -> Option<&[String]> {
        self.commands
            .iter()
            .find(|command| self.active == View::Command(command.id))
            .map(|command| command.args.as_slice())
    }

    /// Drop the active command, activating the view it was typed in.
    pub fn close_command(&mut self) -> Option<Box<App>> {
        let index = self
            .commands
            .iter()
            .position(|command| View::Command(command.id) == self.active)?;
        let app = self.saved.remove(&self.commands[index].origin)?;
        let origin = self.remove_command(index);
        self.activate(origin);
        Some(app)
    }

    /// Commands typed in the removed one return to where it would have.
    fn remove_command(&mut self, index: usize) -> View {
        let removed = self.commands.remove(index);
        let view = View::Command(removed.id);
        self.saved.remove(&view);
        for command in &mut self.commands {
            if command.origin == view {
                command.origin = removed.origin;
            }
        }
        removed.origin
    }

    /// Look for what the options depend on, before showing them.
    pub fn refresh_options(&mut self) {
        self.bisecting = crate::bisect::in_progress();
    }

    pub fn options(&self) -> Vec<View> {
        let mut options = vec![
            View::StatusLog,
            View::Branches,
            View::Stashes,
            View::Reflog,
            View::Files,
        ];
        if self.bisecting || self.active == View::Bisect || self.saved.contains_key(&View::Bisect) {
            options.push(View::Bisect);
        }
        if self.original_label.is_some() {
            options.push(View::Original);
        }
        options.extend(
            self.commands
                .iter()
                .rev()
                .map(|command| View::Command(command.id)),
        );
        options
    }

    pub fn label(&self, view: View) -> &str {
        match view {
            View::StatusLog => "Status and Log",
            View::Branches => "Branches",
            View::Stashes => "Stashes",
            View::Reflog => "Reflog",
            View::Files => "Files",
            View::Bisect => "Bisect",
            View::Original => self.original_label.unwrap_or("Original view"),
            View::Command(id) => self
                .commands
                .iter()
                .find(|command| command.id == id)
                .map_or("Command", |command| &command.label),
        }
    }
}

impl View {
    pub fn load(self) -> Result<App, String> {
        let mut app = match self {
            Self::StatusLog => {
                let source = WatchSource::log(Vec::new());
                let snapshot = source.snapshot(None);
                let mut app = crate::status::load_app(&[])?;
                app.watch = true;
                app.set_watch_source(source, Some(snapshot));
                crate::initialize_log_filters(&mut app, crate::log_format::LogOptions::default());
                app
            }
            Self::Branches => crate::branches::load_picker()?,
            Self::Stashes => crate::stash::load_app(&["--watch".into()])?,
            Self::Reflog => crate::git::start_reflog_app(&["--watch".into()]),
            Self::Files => crate::grep::load_files(
                &[
                    "--watch".into(),
                    "--".into(),
                    crate::grep::EVERY_FILE.into(),
                ],
                &crate::git::Cancel::default(),
            )?,
            Self::Bisect => crate::bisect::load_app(&["--watch".into()])?,
            Self::Original | Self::Command(_) => {
                return Err("This view is no longer available".into())
            }
        };
        app.context = match self {
            Self::StatusLog => "status",
            Self::Branches => "branch",
            Self::Stashes => "stash",
            Self::Reflog => "reflog",
            Self::Files => "ls-files",
            Self::Bisect => "bisect log",
            Self::Original | Self::Command(_) => unreachable!(),
        }
        .into();
        Ok(app)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::{History, Mode},
        git::tests::{git, CurrentDirGuard, TestDirectory},
        input, ui,
    };
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{backend::TestBackend, Terminal};
    use std::{fs, path::Path};

    fn press(app: &mut App, code: KeyCode) {
        input::handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), app);
    }

    fn switch(app: &mut App, view: View) {
        press(app, KeyCode::Char('V'));
        let index = app.views.options().iter().position(|v| *v == view).unwrap();
        while app.view_menu != Some(index) {
            press(
                app,
                if app.view_menu.unwrap() < index {
                    KeyCode::Down
                } else {
                    KeyCode::Up
                },
            );
        }
        press(app, KeyCode::Enter);
        assert_eq!(app.views.active, view);
        assert_eq!(app.view_menu, None);
    }

    fn repository() {
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        fs::write("file.txt", "base\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
    }

    #[test]
    fn nested_commands_keep_their_return_path_across_view_switches_and_errors() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        fs::write("two words.txt", "one\ntwo words\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "second"]);
        let mut app = crate::prompt_command("log", None, &crate::git::Cancel::default()).unwrap();
        press(&mut app, KeyCode::Down);
        assert_eq!(app.selected, 1);
        let command = |app: &mut App, text: &str| {
            press(app, KeyCode::Char(':'));
            for c in text.chars() {
                press(app, KeyCode::Char(c));
            }
            press(app, KeyCode::Enter);
            while app.loading_command() {
                app.poll_command();
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };
        // A loading command leaves the current view in place until it arrives.
        press(&mut app, KeyCode::Char(':'));
        press(&mut app, KeyCode::Char('d'));
        press(&mut app, KeyCode::Enter);
        assert!(app.loading_command());
        press(&mut app, KeyCode::Esc);
        assert!(!app.loading_command());
        assert_eq!((app.mode, app.selected), (Mode::Log, 1));
        command(&mut app, "grep 'two words'");
        assert_eq!(app.mode, Mode::Grep);
        command(&mut app, "blame 'two words.txt'");
        assert_eq!(app.history, History::Blame);
        command(&mut app, "2");
        assert_eq!(app.selected, 1);
        command(&mut app, "grep missing");
        assert_eq!(app.message(), Some("no matches"));
        assert_eq!(app.selected, 1);
        assert_eq!(app.views.label(app.views.active), "blame two words.txt");
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.mode, Mode::Grep);
        let typed = app.views.active;
        assert_eq!(app.views.label(typed), "grep two words");
        press(&mut app, KeyCode::End);
        press(&mut app, KeyCode::Char('B'));
        assert_eq!(app.history, History::Blame);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.mode, Mode::Show);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.mode, Mode::Log);
        assert_eq!(app.history, History::Blame);
        // The view it was typed in stays available beside the command.
        switch(&mut app, View::Branches);
        switch(&mut app, View::StatusLog);
        assert_eq!(app.history, History::Log);
        app.selected = 1;
        switch(&mut app, typed);
        assert_eq!(app.history, History::Blame);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.mode, Mode::Grep);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.mode, Mode::Log);
        assert_eq!(app.selected, 1);
        assert_eq!(app.views.active, View::StatusLog);
        assert!(!app.views.options().contains(&typed));
        assert!(!app.quit);
        press(&mut app, KeyCode::Char(':'));
        press(&mut app, KeyCode::Char('d'));
        for expected in [
            "grep missing",
            "blame 'two words.txt'",
            "grep 'two words'",
            "d",
        ] {
            press(&mut app, KeyCode::Up);
            assert_eq!(app.command_input.as_ref().unwrap().value(), expected);
        }
        for _ in 0..4 {
            press(&mut app, KeyCode::Down);
        }
        assert_eq!(app.command_input.as_ref().unwrap().value(), "d");
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('/'));
        press(&mut app, KeyCode::Up);
        assert_eq!(app.search_query(), Some(""));
        press(&mut app, KeyCode::Esc);
        command(&mut app, "grep 'two words'");
        press(&mut app, KeyCode::Char('q'));
        assert!(app.quit);
    }

    fn run_command(app: &mut App, text: &str) {
        press(app, KeyCode::Char(':'));
        for c in text.chars() {
            press(app, KeyCode::Char(c));
        }
        press(app, KeyCode::Enter);
        while app.loading_command() {
            app.poll_command();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(app.message(), None, ":{text}");
    }

    #[test]
    fn commands_ignore_surrounding_whitespace() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        let mut app = crate::prompt_command("log", None, &crate::git::Cancel::default()).unwrap();
        run_command(&mut app, "grep base");
        // Option-Space types a no-break space on macOS.
        for command in ["log", "log ", " log \u{a0}"] {
            run_command(&mut app, command);
        }
        press(&mut app, KeyCode::Char(':'));
        for expected in ["log", "grep base"] {
            press(&mut app, KeyCode::Up);
            assert_eq!(app.command_input.as_ref().unwrap().value(), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn prompt_opens_completed_file_with_trailing_space() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        let path = "trailing.txt ";
        fs::write(path, "file with a trailing space\n").unwrap();
        git(&["add", "--", path]);

        let mut app = crate::prompt_command("log", None, &crate::git::Cancel::default()).unwrap();
        press(&mut app, KeyCode::Char(':'));
        for c in "trailing".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        while app.loading_prompt_candidates() {
            app.poll_prompt_candidates();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        press(&mut app, KeyCode::Tab);
        assert_eq!(
            app.command_input.as_ref().unwrap().value(),
            "trailing.txt\\ "
        );
        press(&mut app, KeyCode::Enter);
        while app.loading_command() {
            app.poll_command();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(app.message(), None);
        assert!(app.file_view());
    }

    #[test]
    #[cfg(unix)]
    fn prompt_opens_completed_paths_with_tabs_and_newlines() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        let mut app = crate::prompt_command("log", None, &crate::git::Cancel::default()).unwrap();

        for (prefix, path) in [("tab", "tab\tfile.txt"), ("newline", "newline\nfile.txt")] {
            fs::write(path, "file contents\n").unwrap();
            git(&["add", "--", path]);
            press(&mut app, KeyCode::Char(':'));
            for c in prefix.chars() {
                press(&mut app, KeyCode::Char(c));
            }
            while app.loading_prompt_candidates() {
                app.poll_prompt_candidates();
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            press(&mut app, KeyCode::Tab);
            let completed = app.command_input.as_ref().unwrap().value();
            assert_eq!(shell_words::split(completed).unwrap(), [path]);
            press(&mut app, KeyCode::Enter);
            while app.loading_command() {
                app.poll_command();
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert_eq!(app.message(), None);
            assert!(app.file_view());
            press(&mut app, KeyCode::Esc);
        }
    }

    #[test]
    fn pasted_links_may_contain_quotes() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        fs::write("what's new.txt", "news\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "news"]);
        let hash = git(&["rev-parse", "HEAD"]);
        let mut app = crate::prompt_command("log", None, &crate::git::Cancel::default()).unwrap();
        run_command(
            &mut app,
            &format!("https://github.com/o/r/blob/{hash}/what's%20new.txt "),
        );
        assert!(app.file_view());
    }

    #[test]
    fn typed_file_in_another_case_has_its_tracked_history() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        if !std::path::Path::new("FILE.TXT").exists() {
            // The filesystem is case-sensitive.
            return;
        }
        let mut app =
            crate::prompt_command("FILE.TXT", None, &crate::git::Cancel::default()).unwrap();
        assert_eq!(app.context, "file.txt");
        press(&mut app, KeyCode::Char('B'));
        assert_eq!(
            app.commits[app.selected].kind,
            crate::git::CommitKind::Revision
        );
    }

    #[test]
    fn typed_file_keeps_its_history_through_a_staged_rename() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        git(&["mv", "file.txt", "renamed.txt"]);
        let mut app =
            crate::prompt_command("renamed.txt", None, &crate::git::Cancel::default()).unwrap();
        press(&mut app, KeyCode::Char('B'));
        assert_eq!(
            app.commits[app.selected].kind,
            crate::git::CommitKind::Revision
        );
    }

    #[test]
    fn blaming_a_filtered_file_keeps_its_lines() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        git(&["config", "filter.body.clean", "sed 1,2d"]);
        git(&["config", "filter.body.required", "true"]);
        fs::write(".gitattributes", "*.txt filter=body\n").unwrap();
        fs::write("filtered.txt", "head 1\nhead 2\nbody 1\nbody 2\n").unwrap();
        git(&["add", ".gitattributes", "filtered.txt"]);
        git(&["commit", "-qm", "filtered"]);
        let mut app =
            crate::prompt_command("filtered.txt:3", None, &crate::git::Cancel::default()).unwrap();
        press(&mut app, KeyCode::Char('B'));
        let kinds: Vec<_> = app.commits.iter().map(|commit| commit.kind).collect();
        use crate::git::CommitKind::{Revision, WorkingTree};
        assert_eq!(kinds, [WorkingTree, WorkingTree, Revision, Revision]);
        assert_eq!(app.selected, 2);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_in_the_file_view_lead_to_their_targets() {
        use std::os::unix::fs::symlink;
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        fs::create_dir("dir").unwrap();
        symlink("../file.txt", "dir/link").unwrap();
        symlink("dir/link", "chain").unwrap();
        symlink("gone", "dangling").unwrap();
        symlink("dir", "directory").unwrap();
        symlink("../outside", "escaping").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "links"]);
        fs::write("file.txt", "changed\n").unwrap();

        let open = |command: &str| {
            *crate::prompt_command(command, None, &crate::git::Cancel::default()).unwrap()
        };
        let text = |app: &App| -> String {
            let line = app.commits[app.selected].blame().unwrap();
            let spans = line.text(&app.log_format);
            spans.iter().map(|span| span.content.as_ref()).collect()
        };
        for (command, target) in [("chain", "changed"), ("show HEAD:chain", "base")] {
            let mut app = open(command);
            assert_eq!(text(&app), "→ dir/link");
            press(&mut app, KeyCode::Enter);
            assert_eq!(text(&app), "→ ../file.txt");
            press(&mut app, KeyCode::Enter);
            assert_eq!(text(&app), target);
            press(&mut app, KeyCode::Backspace);
            press(&mut app, KeyCode::Esc);
            assert_eq!(text(&app), "→ dir/link");
            // Blame opens commits instead, until its columns are hidden again.
            press(&mut app, KeyCode::Char('B'));
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.mode, Mode::Show);
            press(&mut app, KeyCode::Esc);
            press(&mut app, KeyCode::Char('B'));
            press(&mut app, KeyCode::Enter);
            assert_eq!(text(&app), "→ ../file.txt");
        }
        for path in ["dangling", "directory", "escaping"] {
            let mut app = open(&format!("show HEAD:{path}"));
            let link = text(&app);
            press(&mut app, KeyCode::Enter);
            assert!(app.message().is_some(), "{path}");
            assert_eq!(text(&app), link);
        }
    }

    #[test]
    fn typed_commands_stay_open_until_unseen_for_longest() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        let mut app = crate::prompt_command("log", None, &crate::git::Cancel::default()).unwrap();
        let typed = |app: &App| {
            app.views
                .commands
                .iter()
                .rev()
                .map(|command| command.label.clone())
                .collect::<Vec<_>>()
        };
        run_command(&mut app, "grep base");
        let grep = app.views.active;
        switch(&mut app, View::StatusLog);
        run_command(&mut app, "blame file.txt");
        switch(&mut app, View::Branches);
        run_command(&mut app, "show HEAD");
        assert_eq!(typed(&app), ["show HEAD", "blame file.txt", "grep base"]);
        switch(&mut app, grep);
        assert_eq!(app.mode, Mode::Grep);
        switch(&mut app, View::StatusLog);
        run_command(&mut app, "log --all");
        assert_eq!(typed(&app), ["log --all", "show HEAD", "grep base"]);
        // Closing one returns where it was typed, leaving the others.
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.views.active, View::StatusLog);
        assert_eq!(typed(&app), ["show HEAD", "grep base"]);
        // Retyping a command doesn't list it twice.
        run_command(&mut app, "grep base");
        assert_ne!(app.views.active, grep);
        assert_eq!(typed(&app), ["grep base", "show HEAD"]);
        assert_eq!(app.views.saved.len(), 3);
        let show = app.views.options().pop().unwrap();
        switch(&mut app, show);
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.views.active, View::Branches);
        assert_eq!(app.history, History::Branches);

        // A command typed in another's view returns there, or past it once
        // it's gone.
        for command in ["grep base", "blame file.txt", "show HEAD", "log --all"] {
            run_command(&mut app, command);
        }
        assert_eq!(typed(&app), ["log --all", "show HEAD", "blame file.txt"]);
        run_command(&mut app, "show HEAD");
        assert_eq!(typed(&app), ["show HEAD", "log --all", "blame file.txt"]);
        // Show returns to its own Log first.
        press(&mut app, KeyCode::Esc);
        for expected in ["log --all", "blame file.txt"] {
            press(&mut app, KeyCode::Esc);
            assert_eq!(app.views.label(app.views.active), expected);
        }
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.views.active, View::Branches);
        assert!(typed(&app).is_empty());
    }

    fn blame_date(app: &App) -> &str {
        &app.commits[app.selected].blame().unwrap().file.date
    }

    #[test]
    fn nested_commands_inherit_view_settings_unless_they_override_them() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        let mut app = crate::prompt_command("log", None, &crate::git::Cancel::default()).unwrap();
        switch(&mut app, View::Branches);
        switch(&mut app, View::StatusLog);
        app.show_wrap = false;

        run_command(&mut app, "blame --date=relative file.txt");
        assert_eq!(blame_date(&app), "relative");
        assert!(!app.show_wrap);
        assert!(app.views.saved.contains_key(&View::Branches));
        // Blames opened from it, directly or through other commands, keep
        // its date style.
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.mode, Mode::Show);
        app.show_cursor = app.show_rows.len() - 1;
        app.blame_show_line();
        assert_eq!(blame_date(&app), "relative");
        run_command(&mut app, "log");
        run_command(&mut app, "blame file.txt");
        assert_eq!(blame_date(&app), "relative");
        run_command(&mut app, "blame --date=short file.txt");
        assert_eq!(blame_date(&app), "short");

        // Returning restores the date style of the view returned to, and
        // keeps session settings changed meanwhile.
        app.show_wrap = true;
        for _ in 0..10 {
            if !app.views.in_command() {
                break;
            }
            press(&mut app, KeyCode::Esc);
        }
        assert_eq!((app.mode, app.history), (Mode::Log, History::Log));
        assert!(app.show_wrap);
        run_command(&mut app, "blame file.txt");
        assert_ne!(blame_date(&app), "relative");
    }

    #[test]
    fn loaded_commands_wait_for_open_prompts() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        let mut app = crate::prompt_command("log", None, &crate::git::Cancel::default()).unwrap();
        for c in ":grep base".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Enter);
        assert!(app.loading_command());
        press(&mut app, KeyCode::Char('/'));
        press(&mut app, KeyCode::Char('x'));
        // Give the grep ample time to finish in the background.
        for _ in 0..200 {
            app.poll_command();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(app.mode, Mode::Log);
        assert_eq!(app.search_query(), Some("x"));
        press(&mut app, KeyCode::Esc);
        while app.loading_command() {
            app.poll_command();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(app.mode, Mode::Grep);
        assert_eq!(app.search_query(), None);
    }

    #[test]
    fn scoped_logs_can_open_status_and_restore_the_original_query() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        fs::write("other.txt", "other\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "unrelated"]);
        fs::write("file.txt", "dirty\n").unwrap();

        for args in [
            vec!["HEAD~"],
            vec!["--", "file.txt"],
            vec!["HEAD", "--", "file.txt"],
        ] {
            let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
            for watch in [false, true] {
                let source = WatchSource::log(args.clone());
                let snapshot = watch.then(|| source.snapshot(None));
                let mut app = App::new(source.load(None).unwrap());
                crate::initialize_views(&mut app, crate::Command::Log, &args);
                crate::initialize_log_filters(&mut app, crate::log_format::LogOptions::default());
                app.set_watch_source(source, snapshot);
                app.watch = watch;
                app.context = format!("log {}", args.join(" ")).into();
                app.log_offset = 2;
                let original_context = app.context.clone();
                let original_hashes: Vec<_> = app
                    .commits
                    .iter()
                    .map(|commit| commit.hash.clone())
                    .collect();

                switch(&mut app, View::StatusLog);
                assert_eq!(app.mode, Mode::Status, "{args:?}, watch={watch}");
                assert!(app.watch);
                assert!(app.status_view.is_some());
                press(&mut app, KeyCode::Tab);
                assert_eq!(app.commits[0].kind, crate::git::CommitKind::WorkingTree);
                assert!(app
                    .commits
                    .iter()
                    .any(|commit| commit.subject == "unrelated"));

                switch(&mut app, View::Original);
                assert_eq!(app.mode, Mode::Log);
                assert_eq!(app.watch, watch);
                assert_eq!(app.context, original_context);
                assert_eq!(app.log_offset, 2);
                assert_eq!(
                    app.commits
                        .iter()
                        .map(|commit| &commit.hash)
                        .collect::<Vec<_>>(),
                    original_hashes.iter().collect::<Vec<_>>()
                );
                assert_eq!(app.views.label(View::Original), "Log");
            }
        }
    }

    #[test]
    fn escape_in_status_after_following_a_fixup_switches_to_log() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        git(&["commit", "--allow-empty", "-qm", "fixup! base"]);
        fs::write("file.txt", "dirty\n").unwrap();
        let mut app = View::StatusLog.load().unwrap();
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.mode, Mode::Log);
        let fixup = app
            .commits
            .iter()
            .position(|commit| commit.subject == "fixup! base")
            .unwrap();
        let target = app.fixup_label(fixup).unwrap().target.unwrap();
        app.follow_fixup(crate::app::LogLink {
            from: fixup,
            target,
        });
        assert!(app.has_reference_back());
        press(&mut app, KeyCode::Home);
        assert_eq!(
            app.commits[app.selected].kind,
            crate::git::CommitKind::WorkingTree
        );
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.mode, Mode::Status);

        let mut terminal = Terminal::new(TestBackend::new(400, 12)).unwrap();
        terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("Tab/Esc Log"), "{screen}");
        assert!(screen.contains("Backspace back"), "{screen}");
        assert!(!screen.contains("Esc/Backspace back"), "{screen}");

        press(&mut app, KeyCode::Esc);
        assert_eq!(app.mode, Mode::Log);
        assert_eq!(
            app.commits[app.selected].kind,
            crate::git::CommitKind::WorkingTree
        );
    }

    #[test]
    fn escape_in_status_after_following_a_show_reference_switches_to_log() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        git(&["commit", "--allow-empty", "-qm", "second"]);
        fs::write("file.txt", "dirty\n").unwrap();
        let mut app = View::StatusLog.load().unwrap();
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.mode, Mode::Log);
        let base = app
            .commits
            .iter()
            .position(|commit| commit.subject == "base")
            .unwrap();
        let hash = app.commits[base].hash.clone();
        app.selected = base - 1;
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.mode, Mode::Show);
        app.follow_reference(&hash);
        assert!(app.has_show_reference_back());
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.mode, Mode::Log);
        press(&mut app, KeyCode::Home);
        assert_eq!(
            app.commits[app.selected].kind,
            crate::git::CommitKind::WorkingTree
        );
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.mode, Mode::Status);

        press(&mut app, KeyCode::Esc);
        assert_eq!(app.mode, Mode::Log);
        assert_eq!(
            app.commits[app.selected].kind,
            crate::git::CommitKind::WorkingTree
        );
    }

    #[test]
    fn switching_to_clean_status_log_resolves_autosquash_links() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        git(&["commit", "--allow-empty", "-qm", "fixup! base"]);
        let mut app = View::Branches.load().unwrap();
        app.views.active = View::Branches;

        switch(&mut app, View::StatusLog);
        assert_eq!(app.mode, Mode::Log);
        // An unchanged watch snapshot must not be needed to initialize links.
        assert!(!app.poll_watch());
        let fixup = app
            .commits
            .iter()
            .position(|commit| commit.subject == "fixup! base")
            .unwrap();
        let label = app.fixup_label(fixup).expect("fixup target link");
        let target = label.target.expect("resolved target");
        assert_eq!(app.commits[target].subject, "base");
    }

    #[test]
    fn switching_to_status_log_opens_log_when_clean() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        let mut app = View::Branches.load().unwrap();
        app.views.active = View::Branches;

        switch(&mut app, View::StatusLog);
        assert_eq!(app.mode, Mode::Log);
        assert!(app.watch);
        assert_eq!(app.commits[app.selected].subject, "base");
    }

    #[test]
    fn switching_between_log_and_branches_keeps_shared_commits() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        let base = git(&["rev-parse", "HEAD"]);
        git(&["branch", "side"]);
        git(&["commit", "--allow-empty", "-qm", "middle"]);
        let middle = git(&["rev-parse", "HEAD"]);
        git(&["branch", "landmark"]);
        git(&["commit", "--allow-empty", "-qm", "tip"]);
        let tip = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-q", "side"]);
        git(&["commit", "--allow-empty", "-qm", "side tip"]);
        let side = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-q", "-"]);

        let mut app = View::StatusLog.load().unwrap();
        app.selected = app.commits.iter().position(|c| c.hash == base).unwrap();
        switch(&mut app, View::Branches);
        assert_eq!(app.commits[app.selected].hash, base);

        app.selected = app.commits.iter().position(|c| c.hash == middle).unwrap();
        switch(&mut app, View::StatusLog);
        assert_eq!(app.mode, Mode::Log);
        assert_eq!(app.commits[app.selected].hash, middle);
        assert!(app.log_folds.visible(app.selected));
        assert!(app.center_selection);

        app.selected = app.commits.iter().position(|c| c.hash == tip).unwrap();
        switch(&mut app, View::Branches);
        assert_eq!(app.commits[app.selected].hash, tip);

        // A side tip absent from this Log leaves its saved cursor alone.
        app.selected = app.commits.iter().position(|c| c.hash == side).unwrap();
        switch(&mut app, View::StatusLog);
        assert_eq!(app.commits[app.selected].hash, tip);
    }

    #[test]
    fn switching_from_blame_finds_the_existing_fork_or_tip_and_restores_blame() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        git(&["branch", "-m", "main"]);
        fs::write("file.txt", "base\nshared test\n").unwrap();
        git(&["commit", "-qam", "introduce shared test"]);
        let shared = git(&["rev-parse", "HEAD"]);
        git(&["commit", "--allow-empty", "-qm", "fork"]);
        let fork = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-qb", "sibling"]);
        git(&["commit", "--allow-empty", "-qm", "sibling tip"]);
        git(&["checkout", "-qb", "feature", "main"]);
        fs::write("file.txt", "base\nshared test\nbranch test\n").unwrap();
        git(&["commit", "-qam", "introduce branch test"]);
        let unique = git(&["rev-parse", "HEAD"]);
        fs::write("file.txt", "base\nshared test\n").unwrap();
        git(&["commit", "-qam", "remove branch test"]);
        let tip = git(&["rev-parse", "HEAD"]);

        let mut app =
            crate::blame::load_app(&["feature^".into(), "file.txt".into()], None).unwrap();
        crate::initialize_views(&mut app, crate::Command::Blame, &[]);
        app.selected = 1;
        assert_eq!(app.commits[app.selected].hash, shared);
        switch(&mut app, View::Branches);
        assert_eq!(app.commits[app.selected].hash, fork);
        assert!(!app.commits.iter().any(|row| row.hash == shared));
        assert!(app.center_selection);
        let hashes: Vec<_> = app.commits.iter().map(|row| row.hash.clone()).collect();
        // Re-enter the saved Branches view from a different blamed line.
        app.watch = false;
        switch(&mut app, View::Original);
        assert_eq!(app.history, History::Blame);
        assert_eq!(app.selected, 1);
        app.selected = 2;
        assert_eq!(app.commits[app.selected].hash, unique);
        switch(&mut app, View::Branches);
        assert_eq!(app.commits[app.selected].hash, tip);
        assert!(!app.watch);
        assert_eq!(
            app.commits
                .iter()
                .map(|row| row.hash.clone())
                .collect::<Vec<_>>(),
            hashes
        );
        switch(&mut app, View::Original);
        assert_eq!(app.selected, 2);

        switch(&mut app, View::Branches);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.history, History::Log);
        press(&mut app, KeyCode::Down);
        let review_commit = app.commits[app.selected].hash.clone();
        switch(&mut app, View::Original);
        assert_eq!(app.history, History::Blame);
        assert_eq!(app.selected, 2);
        switch(&mut app, View::Branches);
        assert_eq!(app.history, History::Branches);
        assert_eq!(app.commits[app.selected].hash, tip);
        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.history, History::Log);
        assert_eq!(app.commits[app.selected].hash, review_commit);

        // The same action also works when Blame was reached from a branch
        // review, whose session slot is already named Branches.
        let mut review = View::Branches.load().unwrap();
        review.views.active = View::Branches;
        review.selected = review
            .commits
            .iter()
            .position(|row| row.hash == tip)
            .unwrap();
        press(&mut review, KeyCode::Enter);
        press(&mut review, KeyCode::Enter);
        review.show_cursor = review
            .show_rows
            .iter()
            .position(|row| row.text.contains("-branch test"))
            .unwrap();
        press(&mut review, KeyCode::Char('B'));
        assert_eq!(review.history, History::Blame);
        assert_eq!(review.commits[review.selected].hash, unique);
        let blamed_line = review.selected;
        switch(&mut review, View::Branches);
        assert_eq!(review.history, History::Branches);
        assert_eq!(review.commits[review.selected].hash, tip);
        press(&mut review, KeyCode::Backspace);
        assert_eq!(review.history, History::Blame);
        assert_eq!(review.selected, blamed_line);

        // A commit already displayed should remain an exact match.
        git(&["branch", "landmark", &unique]);
        let mut exact =
            crate::blame::load_app(&["feature^".into(), "file.txt".into()], None).unwrap();
        crate::initialize_views(&mut exact, crate::Command::Blame, &[]);
        exact.selected = 2;
        switch(&mut exact, View::Branches);
        assert_eq!(exact.commits[exact.selected].hash, unique);
    }

    #[test]
    fn switching_from_blame_without_a_containing_branch_keeps_the_saved_selection() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        let base = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-qb", "abandoned"]);
        fs::write("file.txt", "abandoned test\n").unwrap();
        git(&["commit", "-qam", "abandoned test"]);
        let abandoned = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-q", "-"]);
        git(&["branch", "-D", "abandoned"]);
        let mut app = crate::blame::load_app(&[abandoned, "file.txt".into()], None).unwrap();
        crate::initialize_views(&mut app, crate::Command::Blame, &[]);
        let mut branches = View::Branches.load().unwrap();
        branches.watch = false;
        let selected = branches.selected;
        app.views.saved.insert(View::Branches, Box::new(branches));
        switch(&mut app, View::Branches);
        assert_eq!(app.selected, selected);
        assert_eq!(app.commits[app.selected].hash, base);
    }

    #[test]
    fn switching_from_branches_to_a_new_dirty_log_keeps_the_commit() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        let base = git(&["rev-parse", "HEAD"]);
        git(&["branch", "side"]);
        git(&["commit", "--allow-empty", "-qm", "tip"]);
        fs::write("file.txt", "dirty\n").unwrap();
        let mut app = View::Branches.load().unwrap();
        app.views.active = View::Branches;
        app.selected = app.commits.iter().position(|c| c.hash == base).unwrap();

        switch(&mut app, View::StatusLog);
        assert_eq!(app.mode, Mode::Log);
        assert_eq!(app.commits[app.selected].hash, base);
        assert!(app.status_view.is_some());
    }

    #[test]
    fn switching_preserves_status_and_followed_branch_navigation() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        fs::write("file.txt", "changed\n").unwrap();
        let mut app = View::StatusLog.load().unwrap();
        app.views.active = View::StatusLog;
        app.status_view.as_mut().unwrap().cursor = 1;
        app.status_view.as_mut().unwrap().horizontal = 8;

        // Internal branch browsing must work even for a single current branch.
        switch(&mut app, View::Branches);
        assert_eq!(app.history, History::Branches);
        assert!(app.watch);
        let picker = crate::branches::summary(&app);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.history, History::Log);
        assert!(app.has_reference_back());
        app.log_offset = 3;
        app.search = Some("base".into());
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.mode, Mode::Show);
        app.show_cursor = 2;
        app.show_offset = 1;

        switch(&mut app, View::Stashes);
        assert!(app.commits.is_empty());
        assert_eq!(app.history, History::Stash);
        assert_eq!(app.terminal_title(Path::new("/work/repo")), "Stash (repo)");
        assert_eq!(
            crate::branches::summary(app.branch_picker().unwrap()),
            picker
        );

        switch(&mut app, View::Reflog);
        assert_eq!(app.history, History::Reflog);
        assert!(app.opening_reflog());
        switch(&mut app, View::Stashes);
        assert_eq!(app.history, History::Stash);
        switch(&mut app, View::Reflog);
        assert!(app.opening_reflog());
        let (snapshot, update) = app
            .pending_reflog
            .as_ref()
            .unwrap()
            .result
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        app.apply_reflog(snapshot, update).unwrap();
        app.bottom();
        let reflog_selected = app.selected;
        app.log_offset = 2;

        switch(&mut app, View::Branches);
        assert_eq!(app.mode, Mode::Show);
        assert_eq!(app.show_cursor, 2);
        assert_eq!(app.show_offset, 1);
        assert_eq!(app.log_offset, 3);
        assert_eq!(app.search.as_ref().map(AsRef::as_ref), Some("base"));
        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.history, History::Branches);

        switch(&mut app, View::StatusLog);
        assert_eq!(app.mode, Mode::Log);
        assert_eq!(app.commits[app.selected].subject, "base");
        // Carrying the commit into Log leaves Status navigation intact.
        assert_eq!(app.status_view.as_ref().unwrap().cursor, 1);
        assert_eq!(app.status_view.as_ref().unwrap().horizontal, 8);
        assert!(app.watch);
        assert!(app.watch_source.is_some());
        assert_eq!(app.views.saved.len(), 3);
        switch(&mut app, View::Reflog);
        assert_eq!(app.history, History::Reflog);
        assert_eq!(app.selected, reflog_selected);
        assert_eq!(app.log_offset, 2);
    }

    #[test]
    fn original_diff_and_status_log_keep_separate_return_paths() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        fs::write("file.txt", "changed\n").unwrap();
        let mut app = crate::git::load_diff_app(&[]).unwrap();
        app.views.active = View::Original;
        app.views.original_label = Some("Diff");
        app.show_cursor = 2;
        switch(&mut app, View::StatusLog);
        app.follow_reference("HEAD");
        assert!(app.has_reference_back());
        switch(&mut app, View::Original);
        assert_eq!(app.mode, Mode::Show);
        assert_eq!(app.show_cursor, 2);
        assert!(!app.has_reference_back());
        assert_eq!(app.terminal_title(Path::new("/work/repo")), "Diff (repo)");
        switch(&mut app, View::StatusLog);
        assert!(app.has_reference_back());
        press(&mut app, KeyCode::Backspace);
        assert!(!app.has_reference_back());
        assert_eq!(app.views.active, View::StatusLog);
    }

    #[test]
    fn saved_diff_keeps_wrapped_cursor_and_viewport() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        fs::write("file.txt", format!("{}\n", "abcdefghij".repeat(12))).unwrap();

        for change_code_stats in [false, true] {
            let mut app = crate::git::load_diff_app(&[]).unwrap();
            crate::initialize_views(&mut app, crate::Command::Diff, &[]);
            if let Some(row) = app.show_rows.iter().position(|row| row.folded) {
                app.show_cursor = row;
                app.toggle_show_file();
            }
            app.show_cursor = app
                .show_rows
                .iter()
                .position(|row| crate::ansi::plain(&row.text).starts_with("+abcdefghij"))
                .unwrap();
            let mut terminal = Terminal::new(TestBackend::new(20, 8)).unwrap();
            terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
            for _ in 0..3 {
                press(&mut app, KeyCode::Down);
            }
            terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
            assert_eq!(app.show_cursor_continuation(), 3);
            let position = (app.show_cursor, app.show_cursor_screen(), app.show_offset);

            switch(&mut app, View::StatusLog);
            if change_code_stats {
                press(&mut app, KeyCode::Char('C'));
                assert!(app.code_stats);
            }
            switch(&mut app, View::Original);
            terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
            assert_eq!(app.show_cursor_continuation(), 3);
            assert_eq!(
                (app.show_cursor, app.show_cursor_screen(), app.show_offset),
                position,
                "change_code_stats={change_code_stats}"
            );
        }
    }

    #[test]
    fn menu_shields_navigation_and_mouse_and_renders_on_small_screens() {
        let mut app = App::new(Vec::new());
        app.views.active = View::StatusLog;
        app.mode = Mode::Status;
        press(&mut app, KeyCode::Char('V'));
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.mode, Mode::Status);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.view_menu, Some(1));
        input::handle(
            Event::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: 8,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            &mut app,
        );
        assert_eq!(app.mode, Mode::Status);
        assert_eq!(app.view_menu, Some(1));
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        for label in [
            "Views",
            "Status and Log",
            "Branches",
            "Stashes",
            "Reflog",
            "Esc cancel",
        ] {
            assert!(screen.contains(label), "{screen}");
        }
        let mut tiny = Terminal::new(TestBackend::new(8, 3)).unwrap();
        tiny.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.view_menu, None);
        assert!(!app.quit);
        app.begin_search(false);
        press(&mut app, KeyCode::Char('V'));
        assert_eq!(app.search_query(), Some("V"));
        assert_eq!(app.view_menu, None);
    }

    #[test]
    fn menu_views_watch_changes_and_remember_when_frozen() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        let mut app = View::StatusLog.load().unwrap();
        switch(&mut app, View::Branches);
        assert!(app.watch);
        git(&["branch", "feature"]);
        assert!(app.poll_watch());
        assert!(crate::branches::summary(&app)
            .iter()
            .any(|line| line.to_string().contains("feature")));
        press(&mut app, KeyCode::Char('W'));
        assert!(!app.watch);
        switch(&mut app, View::Stashes);
        assert!(app.watch);
        assert!(app.commits.is_empty());
        for content in ["first\n", "second\n", "third\n"] {
            fs::write("file.txt", content).unwrap();
            git(&["stash", "push", "-qm", content.trim()]);
            assert!(app.poll_watch());
        }
        app.selected = 1;
        let selected = app.commits[1].hash.clone();
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.mode, Mode::Show);
        app.show_cursor = 2;
        // Drop the oldest stash: refs/stash remains on the same commit.
        git(&["stash", "drop", "-q", "stash@{2}"]);
        assert!(app.poll_watch());
        assert_eq!(app.commits.len(), 2);
        assert_eq!(app.commits[app.selected].hash, selected);
        assert_eq!(app.show_cursor, 2);
        fs::write("file.txt", "fourth\n").unwrap();
        git(&["stash", "push", "-qm", "fourth"]);
        assert!(app.poll_watch());
        assert_eq!(app.selected, 2);
        assert_eq!(app.commits[app.selected].hash, selected);
        assert_eq!(
            app.commits[app.selected].show_cache_key(),
            format!("{selected} stash@{{2}}")
        );
        press(&mut app, KeyCode::Char('W'));
        switch(&mut app, View::Reflog);
        assert!(app.watch);
        press(&mut app, KeyCode::Char('W'));
        switch(&mut app, View::Branches);
        assert!(!app.watch);
        switch(&mut app, View::Stashes);
        assert!(!app.watch);
        switch(&mut app, View::Reflog);
        assert!(!app.watch);
    }

    #[test]
    fn reflog_watch_preserves_repeated_visits_without_moving_refs() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        git(&["reset", "--soft", "HEAD"]);
        git(&["reset", "--soft", "HEAD"]);
        let mut app = crate::git::load_reflog_app(&["--watch".into()]).unwrap();
        app.selected = 1;
        let old_len = app.commits.len();
        git(&["reset", "--soft", "HEAD"]);
        assert!(app.poll_watch());
        assert_eq!(app.commits.len(), old_len + 1);
        assert_eq!(app.selected, 2);
        assert!(!app.poll_watch());
        // Deleting an entry also leaves HEAD and all branch refs unchanged.
        git(&["reflog", "delete", "HEAD@{0}"]);
        assert!(app.poll_watch());
        assert_eq!(app.selected, 1);
        assert_eq!(app.commits.len(), old_len);
        // Removing the selected visit leaves a visible event selected.
        git(&["checkout", "-qb", "feature"]);
        assert!(app.poll_watch());
        app.selected = 0;
        git(&["reflog", "delete", "HEAD@{0}"]);
        assert!(app.poll_watch());
        assert!(app.log_folds.visible(app.selected));
        assert!(!app.commits[app.selected]
            .reflog()
            .unwrap()
            .action
            .starts_with("checkout:"));
    }

    fn reset_at(second: u8) {
        let status = crate::git::tests::git_command(&["reset", "--soft", "HEAD"])
            .env(
                "GIT_COMMITTER_DATE",
                format!("2026-11-10T12:00:{second:02}+00:00"),
            )
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn capped_reflog_watch_keeps_the_selected_repeated_visit() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        for second in 0..3 {
            reset_at(second);
        }
        // Display dates can coincide even when the underlying visits differ.
        let mut app = crate::git::load_reflog_app(&[
            "--watch".into(),
            "-n3".into(),
            "--date=format:%Y-%m-%d".into(),
        ])
        .unwrap();
        app.selected = 1;
        reset_at(3);
        assert!(app.poll_watch());
        assert_eq!(app.commits.len(), 3);
        assert_eq!(
            app.selected, 2,
            "keep the visit still inside the count limit"
        );
    }

    #[test]
    fn capped_reflog_watch_keeps_same_second_visits() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        for _ in 0..3 {
            reset_at(0);
        }
        for limit in [vec!["-n3"], vec!["-n", "3"], vec!["--max-count=3"]] {
            let mut args = vec!["--watch".to_owned()];
            args.extend(limit.into_iter().map(str::to_owned));
            let mut app = crate::git::load_reflog_app(&args).unwrap();
            app.selected = 1;
            reset_at(0);
            assert!(app.poll_watch());
            assert_eq!(app.commits.len(), 3);
            assert_eq!(
                app.selected, 2,
                "a new same-second visit must move the selected visit down: {args:?}"
            );
        }
    }

    #[test]
    fn reflog_watch_keeps_selection_when_an_older_repeated_visit_is_deleted() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        for second in 0..3 {
            reset_at(second);
        }
        let mut app =
            crate::git::load_reflog_app(&["--watch".into(), "--date=format:%Y-%m-%d".into()])
                .unwrap();
        app.selected = 1;
        git(&["reflog", "delete", "HEAD@{2}"]);
        assert!(app.poll_watch());
        assert_eq!(
            app.selected, 1,
            "deleting an older visit leaves this visit in place"
        );
    }

    #[test]
    fn standalone_lists_watch_only_when_requested_and_keep_arguments() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        for watched in [false, true] {
            let mut args = vec!["-n".into(), "1".into(), "--date=iso-strict".into()];
            if watched {
                args.push("--watch".into());
            }
            let mut app = crate::git::load_reflog_app(&args).unwrap();
            assert_eq!(app.watch, watched);
            assert!(app.watch_source.is_some());
            git(&["reset", "--soft", "HEAD"]);
            assert_eq!(app.poll_watch(), watched);
            assert_eq!(app.commits.len(), 1);
            args.insert(0, "list".into());
            let mut app = crate::stash::load_app(&args).unwrap();
            assert_eq!(app.watch, watched);
            assert!(app.watch_source.is_some());
            fs::write("file.txt", "stash\n").unwrap();
            git(&["stash", "push", "-qm", "stash"]);
            assert_eq!(app.poll_watch(), watched);
            assert!(app.commits.len() <= 1);
        }
        assert!(crate::stash::load_app(&["show".into(), "--watch".into()]).is_err());
        assert!(crate::git::load_reflog_app(&["--date".into(), "--watch".into()]).is_err());
    }

    #[test]
    fn an_open_bisect_view_stays_in_the_menu_after_the_bisection_ends() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        repository();
        git(&["commit", "-q", "--allow-empty", "-m", "bad"]);
        git(&["bisect", "start", "HEAD", "HEAD~"]);
        let mut app = View::Bisect.load().unwrap();
        app.views.activate(View::Bisect);
        git(&["bisect", "reset"]);
        switch(&mut app, View::Reflog);
        switch(&mut app, View::Bisect);
        assert_eq!(app.context, "bisect log");
    }

    #[test]
    fn a_failed_switch_keeps_the_current_view() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "--bare", "-q"]);
        let mut app = App::new(Vec::new());
        app.views.active = View::Original;
        app.views.original_label = Some("Diff");
        press(&mut app, KeyCode::Char('V'));
        while app.view_menu != Some(0) {
            press(&mut app, KeyCode::Up);
        }
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.views.active, View::Original);
        assert_eq!(app.view_menu, None);
        assert!(app.views.saved.is_empty());
        assert!(app.status.is_some());
        assert!(!app.quit);
    }

    #[test]
    fn saved_views_show_adjusted_context_on_return() {
        struct ResetContext;
        impl Drop for ResetContext {
            fn drop(&mut self) {
                crate::patch_options::reset_context();
            }
        }
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        let _context = ResetContext;
        repository();
        let lines = |changed| {
            (1..=20)
                .map(|line| format!("{line}{}\n", if line == changed { " changed" } else { "" }))
                .collect::<String>()
        };
        fs::write("file.txt", lines(0)).unwrap();
        git(&["commit", "-qam", "lines"]);
        fs::write("file.txt", lines(10)).unwrap();
        git(&["commit", "-qam", "change"]);
        let mut app = crate::prompt_command("log", None, &crate::git::Cancel::default()).unwrap();
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.mode, Mode::Show);
        let shows_line = |app: &mut App, line: &str| {
            app.ensure_show_rows();
            app.show_rows
                .iter()
                .any(|row| crate::ansi::plain(&row.text) == format!(" {line}"))
        };
        assert!(!shows_line(&mut app, "2"));
        press(&mut app, KeyCode::Char(':'));
        for c in "show".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Enter);
        while app.loading_command() {
            app.poll_command();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(app.mode, Mode::Show);
        for _ in 0..5 {
            press(&mut app, KeyCode::Char('+'));
        }
        assert!(shows_line(&mut app, "2"));
        while app.views.in_command() {
            press(&mut app, KeyCode::Esc);
        }
        assert_eq!(app.mode, Mode::Show);
        assert!(shows_line(&mut app, "2"));
    }
}
