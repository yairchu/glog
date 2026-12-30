//! Git's range-diff output is human-readable text, not a patch to parse.
use crate::{ansi, app::App, git, pager::PagerView};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Span, Text},
    widgets::{Paragraph, Wrap},
    Frame,
};
use std::collections::HashSet;

pub mod suggestions;

pub fn load_app(args: &[String]) -> Result<App, String> {
    let output = command(args, None)
        .output()
        .map_err(|error| format!("could not run git range-diff: {error}"))?;
    if !output.status.success() {
        return Err(git::stderr_message("git range-diff failed", &output.stderr));
    }
    Ok(App::range_diff(View::new(&String::from_utf8_lossy(
        &output.stdout,
    ))))
}

fn command(args: &[String], repository: Option<&git::Repository>) -> std::process::Command {
    let mut command = git::patch_command_at(repository);
    command
        .args([
            "--no-pager",
            "range-diff",
            crate::print::session_color().view_arg(),
            "--no-ext-diff",
        ])
        .args(args);
    command
}

pub(crate) fn load_view(
    args: &[String],
    repository: &git::Repository,
    cancel: &git::Cancel,
) -> Result<View, String> {
    let output = git::output_cancellable(&mut command(args, Some(repository)), cancel)
        .map_err(|error| format!("could not run git range-diff: {error}"))?;
    if !output.status.success() {
        return Err(git::stderr_message("git range-diff failed", &output.stderr));
    }
    // Keep Git's dual coloring; passing this diff of patches through a patch
    // formatter or file-fold parser would change its meaning and layout.
    Ok(View::new(&String::from_utf8_lossy(&output.stdout)))
}

/// The abbreviated hashes on a pair's line. At least one is present.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pair {
    pub old: Option<String>,
    pub new: Option<String>,
    /// Where the old version's number and hash end on the line.
    old_end: usize,
}

impl Pair {
    /// Parse a line such as `1:  ad93b40 ! 2:  649931f subject`.
    fn parse(line: &str) -> Option<Self> {
        // Numbers are padded to align, but the lines of a pair's own diff
        // are indented further.
        let indent = line.len() - line.trim_start_matches(' ').len();
        if indent >= 4 {
            return None;
        }
        let mut rest = line;
        let mut word = || {
            rest = rest.trim_start_matches(' ');
            let (word, after) = rest.split_once(' ').unwrap_or((rest, ""));
            rest = after;
            (word, line.len() - after.len())
        };
        let number = |word: &str| {
            word.strip_suffix(':').is_some_and(|number| {
                !number.is_empty()
                    && (number.bytes().all(|byte| byte == b'-')
                        || number.bytes().all(|byte| byte.is_ascii_digit()))
            })
        };
        // A missing version has dashes for its hash.
        let hash = |word: &str| {
            if !word.is_empty() && word.bytes().all(|byte| byte == b'-') {
                Some(None)
            } else {
                (word.len() >= 4 && word.bytes().all(|byte| byte.is_ascii_hexdigit()))
                    .then(|| Some(word.to_owned()))
            }
        };
        number(word().0).then_some(())?;
        let (old, old_end) = word();
        let old = hash(old)?;
        matches!(word().0, "=" | "!" | "<" | ">").then_some(())?;
        number(word().0).then_some(())?;
        let new = hash(word().0)?;
        (old.is_some() || new.is_some()).then_some(Self { old, new, old_end })
    }

    /// The version to show unless the old one is asked for.
    pub fn preferred(&self) -> Option<&str> {
        self.new.as_deref().or(self.old.as_deref())
    }
}

/// Git's colored lines, wrapped to the screen, with a line cursor for search.
pub struct View {
    heading: Option<String>,
    pub(crate) lines: Vec<String>,
    /// The lines naming pairs of commits, each followed by its changes.
    pairs: Vec<usize>,
    /// Those of `pairs` whose changes are hidden.
    folded: HashSet<usize>,
    /// How many screen rows each line takes at `width`, when not hidden.
    heights: Vec<usize>,
    /// Each line's first screen row, then the total row count. Hidden lines
    /// take no rows.
    starts: Vec<usize>,
    width: u16,
    pub cursor: usize,
    pub offset: usize,
    height: usize,
    origin: u16,
    reveal: Option<Reveal>,
}

enum Reveal {
    Cursor,
    Search,
}

impl View {
    pub fn new(text: &str) -> Self {
        let lines: Vec<_> = text.lines().map(str::to_owned).collect();
        let pairs = (0..lines.len())
            .filter(|&index| Pair::parse(&ansi::plain(&lines[index])).is_some())
            .collect();
        Self {
            heading: None,
            lines,
            pairs,
            folded: HashSet::new(),
            heights: Vec::new(),
            starts: Vec::new(),
            width: 0,
            cursor: 0,
            offset: 0,
            height: 0,
            origin: 0,
            reveal: None,
        }
    }
    pub(crate) fn set_heading(&mut self, heading: String) {
        self.heading = Some(heading);
    }
    fn last(&self) -> usize {
        self.lines.len().saturating_sub(1)
    }
    fn line_at(&self, screen: usize) -> usize {
        self.starts
            .partition_point(|&start| start <= screen)
            .saturating_sub(1)
            .min(self.last())
    }
    fn max_offset(&self) -> usize {
        let total = self.starts.last().copied().unwrap_or(self.lines.len());
        total.saturating_sub(self.height.max(1))
    }
    /// Move the cursor to the line at a screen row, if there is one.
    pub fn click(&mut self, row: u16) -> bool {
        if row < self.origin || usize::from(row - self.origin) >= self.height {
            return false;
        }
        let screen = self.offset + usize::from(row - self.origin);
        let found = self.starts.last().is_some_and(|&total| screen < total);
        if found {
            self.cursor = self.line_at(screen);
        }
        found
    }

    /// The line of the pair that a line belongs to.
    fn pair_line(&self, line: usize) -> Option<usize> {
        let after = self.pairs.partition_point(|&pair| pair <= line);
        Some(self.pairs[after.checked_sub(1)?])
    }

    /// How many lines of changes follow a pair's line.
    fn changes(&self, pair: usize) -> usize {
        let after = self.pairs.partition_point(|&other| other <= pair);
        self.pairs.get(after).unwrap_or(&self.lines.len()) - pair - 1
    }

    fn hidden(&self, line: usize) -> bool {
        self.pair_line(line)
            .is_some_and(|pair| pair != line && self.folded.contains(&pair))
    }

    /// The pair whose line or diff the cursor is on.
    pub(crate) fn selected_pair(&self) -> Option<Pair> {
        let line = self.pair_line(self.cursor)?;
        Pair::parse(&ansi::plain(&self.lines[line]))
    }

    /// What folding does to the pair at the cursor, if it has changes.
    pub(crate) fn fold_label(&self) -> Option<&'static str> {
        let pair = self.pair_line(self.cursor)?;
        (self.changes(pair) > 0).then(|| {
            if self.folded.contains(&pair) {
                "Expand changes"
            } else {
                "Fold changes"
            }
        })
    }

    /// Fold or expand the changes of the pair at the cursor. Returns whether
    /// it has any.
    pub(crate) fn toggle_fold(&mut self) -> bool {
        let pair = self.pair_line(self.cursor);
        let Some(pair) = pair.filter(|&pair| self.changes(pair) > 0) else {
            return false;
        };
        self.change_folds(|folded| {
            if !folded.remove(&pair) {
                folded.insert(pair);
            }
        });
        true
    }

    /// Fold all changes, or expand them if they all are folded.
    pub(crate) fn toggle_all_folds(&mut self) {
        let pairs = self.pairs.iter().copied();
        let all: HashSet<_> = pairs.filter(|&pair| self.changes(pair) > 0).collect();
        self.change_folds(|folded| {
            *folded = if *folded == all { HashSet::new() } else { all };
        });
    }

    /// Change what is folded, keeping the cursor on a shown line and in place
    /// on the screen.
    fn change_folds(&mut self, change: impl FnOnce(&mut HashSet<usize>)) {
        change(&mut self.folded);
        if self.hidden(self.cursor) {
            self.cursor = self.pair_line(self.cursor).unwrap_or(0);
        }
        let row = |view: &Self| view.starts.get(view.cursor).copied().unwrap_or(0);
        let above = row(self).saturating_sub(self.offset);
        if !self.heights.is_empty() {
            self.lay_out();
        }
        self.offset = row(self).saturating_sub(above).min(self.max_offset());
        self.reveal = Some(Reveal::Cursor);
    }

    /// Move to the line of the previous or next pair.
    pub(crate) fn jump_pair(&mut self, delta: isize) {
        let mut pairs = self.pairs.iter().copied();
        let target = if delta < 0 {
            pairs.rfind(|&pair| pair < self.cursor)
        } else {
            pairs.find(|&pair| pair > self.cursor)
        };
        if let Some(target) = target {
            self.cursor = target;
            self.reveal = Some(Reveal::Cursor);
        }
    }

    /// A folded pair's line says how much is hidden.
    fn fold_note(&self, line: usize) -> Option<Span<'static>> {
        self.folded.contains(&line).then(|| {
            let count = self.changes(line);
            let lines = if count == 1 { "line" } else { "lines" };
            Span::styled(
                format!("  ▶ {count} {lines}"),
                Style::default().add_modifier(Modifier::DIM),
            )
        })
    }

    fn line_height(&self, index: usize, note: Option<Span<'static>>) -> usize {
        let mut line = ansi::normalized_line(&self.lines[index]);
        line.spans = ansi::display_spans(line.spans);
        line.spans.extend(note);
        // Use Ratatui's own wrapping rules, including word boundaries and wide glyphs.
        Paragraph::new(line)
            .wrap(Wrap { trim: false })
            .line_count(self.width)
            .max(1)
    }

    /// Place the lines, given their `heights`.
    fn lay_out(&mut self) {
        let mut starts = vec![0];
        let mut total = 0;
        for index in 0..self.lines.len() {
            if self.folded.contains(&index) {
                // The note may wrap.
                total += self.line_height(index, self.fold_note(index));
            } else if !self.hidden(index) {
                total += self.heights[index];
            }
            starts.push(total);
        }
        self.starts = starts;
    }

    /// The commit to show for a click on a pair's own line, after `click`
    /// moved the cursor there. Clicks on a pair's diff only move the cursor.
    pub(crate) fn clicked_commit(&self, column: u16, row: u16) -> Option<String> {
        let pair = Pair::parse(&ansi::plain(self.lines.get(self.cursor)?))?;
        let first = self.offset + usize::from(row.checked_sub(self.origin)?)
            == *self.starts.get(self.cursor)?;
        // The line is plain ASCII up to there, so columns are bytes.
        let on_old = first && usize::from(column) < pair.old_end;
        let old = pair.old.as_deref().filter(|_| on_old);
        old.or(pair.preferred()).map(str::to_owned)
    }
    pub fn scroll(&mut self, delta: isize) {
        self.offset = self
            .offset
            .saturating_add_signed(delta)
            .min(self.max_offset());
        let first = self.line_at(self.offset);
        let last = self.line_at(self.offset + self.height.max(1) - 1);
        self.cursor = self.cursor.clamp(first, last);
    }
}

impl PagerView for View {
    fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
    fn cursor(&self) -> usize {
        self.cursor
    }
    fn wheel(&mut self, delta: isize) {
        self.scroll(delta);
    }
    fn move_by(&mut self, delta: isize) {
        for _ in 0..delta.unsigned_abs() {
            let mut next = self.cursor;
            loop {
                next = next.saturating_add_signed(delta.signum());
                if next > self.last() || !self.hidden(next) {
                    break;
                }
            }
            if next > self.last() || next == self.cursor {
                break;
            }
            self.cursor = next;
        }
        self.reveal = Some(Reveal::Cursor);
    }
    /// Scroll the screen, keeping the cursor on it.
    fn page(&mut self, delta: isize) {
        self.scroll(delta.signum() * self.height.max(1) as isize);
    }
    fn top(&mut self) {
        self.cursor = 0;
        self.offset = 0;
    }
    fn bottom(&mut self) {
        self.cursor = self.last();
        if self.hidden(self.cursor) {
            self.cursor = self.pair_line(self.cursor).unwrap_or(0);
        }
        self.offset = self.max_offset();
        self.reveal = Some(Reveal::Cursor);
    }
    /// Move the cursor to the next line matching `query`.
    fn find(&mut self, query: &crate::search::Query, reverse: bool) -> bool {
        for index in crate::pager::search_order(self.lines.len(), self.cursor, reverse) {
            if query.matches(&ansi::plain(&self.lines[index])) {
                if self.hidden(index) {
                    let pair = self.pair_line(index);
                    self.change_folds(|folded| folded.retain(|&line| Some(line) != pair));
                }
                self.cursor = index;
                self.reveal = Some(Reveal::Search);
                return true;
            }
        }
        false
    }
    fn draw(
        &mut self,
        frame: &mut Frame,
        mut area: Rect,
        query: Option<&crate::search::Query>,
        current: Option<usize>,
    ) {
        if let Some(heading) = &self.heading {
            let paragraph = Paragraph::new(heading.as_str()).wrap(Wrap { trim: false });
            let height = paragraph
                .line_count(area.width)
                .min(area.height.saturating_sub(1) as usize) as u16;
            frame.render_widget(paragraph, Rect::new(area.x, area.y, area.width, height));
            area.y += height;
            area.height -= height;
        }
        self.origin = area.y;
        self.height = usize::from(area.height);
        if self.width != area.width || self.heights.len() != self.lines.len() {
            self.width = area.width;
            self.heights = (0..self.lines.len())
                .map(|index| self.line_height(index, None))
                .collect();
            self.lay_out();
        }
        let cursor_start = self.starts[self.cursor.min(self.lines.len())];
        let cursor_end = self
            .starts
            .get(self.cursor + 1)
            .copied()
            .unwrap_or(cursor_start);
        if let Some(reveal) = self.reveal.take() {
            let matched = match reveal {
                Reveal::Search => query.and_then(|query| {
                    self.lines.get(self.cursor).and_then(|text| {
                        crate::ui::wrapped_match_rows(
                            &ansi::normalized_line(text),
                            query,
                            area.width,
                            cursor_end - cursor_start,
                        )
                    })
                }),
                Reveal::Cursor => None,
            };
            let rows = matched.map_or(cursor_start..cursor_end, |rows| {
                cursor_start + rows.start..cursor_start + rows.end
            });
            if rows.start < self.offset {
                self.offset = rows.start;
            } else if rows.end > self.offset + self.height {
                self.offset = rows.end.saturating_sub(self.height).min(rows.start);
            }
        }
        self.offset = self.offset.min(self.max_offset());
        let first = self.line_at(self.offset);
        let within = self.offset - self.starts[first];
        // Each shown line takes at least one screen row, so no later line is visible.
        let lines: Vec<_> = (first..self.lines.len())
            .filter(|&index| !self.hidden(index))
            .take(self.height)
            .map(|index| {
                let mut line = ansi::normalized_line(&self.lines[index]);
                if index == self.cursor {
                    line.style = line.style.bg(crate::ui::dark_gray_background());
                }
                if let Some(query) = query {
                    line = crate::ui::highlight_matches(line, query, current == Some(index));
                }
                // Search ranges refer to the original bytes; expand tabs after.
                line.spans = ansi::display_spans(std::mem::take(&mut line.spans));
                line.spans.extend(self.fold_note(index));
                line
            })
            .collect();
        frame.render_widget(
            Paragraph::new(Text::from(lines))
                .scroll((within.min(u16::MAX as usize) as u16, 0))
                .wrap(Wrap { trim: false }),
            area,
        );
        // Fill the cursor line's unused columns, including its continuations.
        for screen in cursor_start.max(self.offset)..cursor_end.min(self.offset + self.height) {
            let y = area.y + (screen - self.offset) as u16;
            for x in area.x..area.right() {
                let cell = &mut frame.buffer_mut()[(x, y)];
                if cell.bg == Color::Reset {
                    cell.bg = crate::ui::dark_gray_background();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::{git, CurrentDirGuard, TestDirectory};
    use crate::{
        ansi,
        app::{History, Mode},
        input, ui,
    };
    use crossterm::event::{
        Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::{backend::TestBackend, Terminal};

    fn fixture() {
        git(&["init", "-q"]);
        std::fs::write("file.rs", "base\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        git(&["tag", "base"]);
        let lines = |changed| {
            (0..80)
                .map(|index| {
                    let call = if changed && [12, 36, 60].contains(&index) {
                        "new"
                    } else {
                        "old"
                    };
                    format!("let value{index} = {call}{index}_operation();\n")
                })
                .collect::<String>()
        };
        std::fs::write("file.rs", lines(false)).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "feature"]);
        git(&["tag", "before"]);
        std::fs::write("file.rs", lines(true)).unwrap();
        git(&["add", "."]);
        git(&["commit", "--amend", "-qm", "feature"]);
        git(&["tag", "after"]);
    }

    fn view(app: &App) -> &View {
        app.range_diff_view.as_ref().unwrap()
    }

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).into()).collect()
    }

    fn key(code: KeyCode, app: &mut App) {
        input::handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), app);
    }

    fn mouse(kind: MouseEventKind, row: u16, app: &mut App) {
        input::handle(
            Event::Mouse(MouseEvent {
                kind,
                column: 0,
                row,
                modifiers: KeyModifiers::NONE,
            }),
            app,
        );
    }

    #[test]
    fn search_reveals_wrapped_matches_and_keeps_manual_scrolling() {
        for prefix in [
            "prefix ".repeat(50),
            "界".repeat(150),
            "\tword ".repeat(50),
            format!("\x1b[32m{}\x1b[0m", "x".repeat(1920)),
        ] {
            let mut app = App::range_diff(View::new(&format!("header\n{prefix}needle\nfooter")));
            let mut terminal = Terminal::new(TestBackend::new(30, 8)).unwrap();
            terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
            app.search = Some("needle".into());
            app.repeat_search(false);
            terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
            let visible: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(visible.contains("needle"), "match hidden for {prefix:?}");
            let offset = view(&app).offset;
            assert!(offset > 1);
            app.repeat_search(true);
            terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
            assert_eq!(view(&app).offset, offset);
            mouse(MouseEventKind::ScrollUp, 3, &mut app);
            terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
            assert_eq!(view(&app).offset, offset - 3);
        }
    }

    #[test]
    fn nested_diff_keeps_git_colors_and_supports_wrapped_scrolling_and_search() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        fixture();
        let ranges = args(&["base..before", "base..after"]);
        let output = git::patch_command()
            .args([
                "--no-pager",
                "range-diff",
                "--color=always",
                "--no-ext-diff",
            ])
            .args(&ranges)
            .output()
            .unwrap();
        assert!(output.status.success());
        let expected = String::from_utf8(output.stdout).unwrap();
        assert!(expected.contains("\x1b["));
        assert!(expected.contains("new36_operation"));
        for width in [20, 100] {
            let mut app = load_app(&ranges).unwrap();
            assert_eq!(app.history, History::RangeDiff);
            assert!(!app.has_log_view());
            assert_eq!(view(&app).lines, expected.lines().collect::<Vec<_>>());
            let mut terminal = Terminal::new(TestBackend::new(width, 10)).unwrap();
            terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
            mouse(MouseEventKind::ScrollDown, 3, &mut app);
            terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
            assert_eq!(view(&app).offset, 3);
            mouse(MouseEventKind::ScrollUp, 3, &mut app);
            terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
            assert_eq!(view(&app).offset, 0);
            for _ in 0..100 {
                mouse(MouseEventKind::ScrollDown, 3, &mut app);
            }
            terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
            assert_eq!(
                view(&app).offset,
                view(&app).starts.last().unwrap() - view(&app).height
            );
            key(KeyCode::Home, &mut app);
            terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
            assert_eq!(view(&app).offset, 0);
            key(KeyCode::Char(' '), &mut app);
            terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
            assert_eq!(view(&app).offset, view(&app).height);
            key(KeyCode::Char('/'), &mut app);
            for c in "new36_operation".chars() {
                key(KeyCode::Char(c), &mut app);
            }
            key(KeyCode::Enter, &mut app);
            terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
            let found = view(&app).cursor;
            assert!(ansi::plain(&view(&app).lines[found]).contains("new36_operation"));
            let start = view(&app).starts[found];
            assert!((view(&app).offset..view(&app).offset + view(&app).height).contains(&start));
            // Patch-only actions must not interpret a diff of diffs as a file.
            for code in [
                KeyCode::Tab,
                KeyCode::Char('s'),
                KeyCode::Char('B'),
                KeyCode::Char('e'),
                KeyCode::Char('W'),
                KeyCode::Char('O'),
            ] {
                key(code, &mut app);
            }
            assert_eq!(app.mode, Mode::RangeDiff);
            assert!(!app.watch && app.status.is_none() && app.pending_editor.is_none());
            let row = view(&app).origin + 1;
            mouse(MouseEventKind::Down(MouseButton::Left), row, &mut app);
            assert_eq!(view(&app).cursor, view(&app).line_at(view(&app).offset + 1));
            key(KeyCode::Char('h'), &mut app);
            terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
            let offset = view(&app).offset;
            mouse(MouseEventKind::ScrollDown, 3, &mut app);
            assert_eq!(view(&app).offset, offset);
            key(KeyCode::Esc, &mut app);
            assert!(app.help.is_none() && !app.quit);
            key(KeyCode::Esc, &mut app);
            assert!(!app.quit, "Esc is not a quit key");
            key(KeyCode::Char('q'), &mut app);
            assert!(app.quit);
        }
    }

    #[test]
    fn range_forms_colors_pathspecs_and_errors_are_delegated_to_git() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        fixture();
        let lines = |values: &[&str]| view(&load_app(&args(values)).unwrap()).lines.clone();
        let expected = lines(&["base..before", "base..after"]);
        assert!(!expected.is_empty());
        assert_eq!(lines(&["base", "before", "after"]), expected);
        assert_eq!(lines(&["before...after"]), expected);
        let plain: Vec<_> = expected.iter().map(|line| ansi::plain(line)).collect();
        assert_ne!(plain, expected);
        assert_eq!(lines(&["--no-color", "base..before", "base..after"]), plain);
        assert!(lines(&["base..before", "base..after", "--", "absent"]).is_empty());
        assert!(load_app(&[]).is_err());
        assert!(load_app(&args(&["missing..before", "base..after"])).is_err());
    }

    #[test]
    fn refs_named_like_hashes_are_not_taken_for_the_listed_commits() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        fixture();
        let [before, after] = ["before", "after"].map(|tag| git(&["rev-parse", tag]));
        let load = || {
            let mut app = load_app(&args(&["base..before", "base..after"])).unwrap();
            let mut terminal = Terminal::new(TestBackend::new(100, 10)).unwrap();
            terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
            app
        };
        let pair = view(&load()).selected_pair().unwrap();
        for hash in [pair.old.unwrap(), pair.new.unwrap()] {
            git(&["branch", &hash, "base"]);
        }
        let shown = |app: &App| {
            assert_eq!(app.mode, Mode::Show);
            app.commits[app.selected].hash.clone()
        };

        let mut app = load();
        key(KeyCode::Char('y'), &mut app);
        assert_eq!(app.pending_copy.as_ref(), Some(&after));
        let item = app.range_diff_item().unwrap();
        assert_eq!(item.old_version.as_ref(), Some(&before));
        assert!(item.texts.contains(&("old hash".into(), before.clone())));
        key(KeyCode::Enter, &mut app);
        assert_eq!(shown(&app), after);

        let mut app = load();
        let row = view(&app).origin;
        mouse(MouseEventKind::Down(MouseButton::Left), row, &mut app);
        assert_eq!(shown(&app), before);
    }
}
