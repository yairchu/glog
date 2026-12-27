use crate::{
    app::{App, History, LogAction, Mode},
    item_actions,
};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use tui_input::{backend::crossterm::to_input_request, Input, InputRequest};
use unicode_segmentation::UnicodeSegmentation;

fn search_cursor_byte(input: &Input) -> usize {
    input
        .value()
        .char_indices()
        .nth(input.cursor())
        .map_or(input.value().len(), |(index, _)| index)
}

/// The text before and after the cursor.
pub(crate) fn split_at_cursor(input: &Input) -> (&str, &str) {
    input.value().split_at(search_cursor_byte(input))
}

fn set_search_cursor(input: &mut Input, byte: usize) {
    let value = input.value();
    let boundary = value
        .grapheme_indices(true)
        .find(|(start, _)| *start >= byte)
        .map_or(value.len(), |(start, _)| start);
    input.handle(InputRequest::SetCursor(value[..boundary].chars().count()));
}

fn delete_search_range(input: &mut Input, range: std::ops::Range<usize>) {
    if range.is_empty() {
        return;
    }
    let start = range.start;
    let mut value = String::from(std::mem::take(input));
    value.replace_range(range, "");
    *input = value.into();
    set_search_cursor(input, start);
}

fn edit_input(input: &mut Input, request: InputRequest) {
    use InputRequest::*;

    let cursor = search_cursor_byte(input);
    let value = input.value();
    let target = match request {
        GoToPrevChar | DeletePrevChar => value[..cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(cursor, |(start, _)| start),
        GoToNextChar | DeleteNextChar => {
            cursor + value[cursor..].graphemes(true).next().map_or(0, str::len)
        }
        GoToPrevWord | DeletePrevWord => value[..cursor]
            .grapheme_indices(true)
            .rev()
            .skip_while(|(_, text)| !search_word_grapheme(text))
            .find(|(_, text)| !search_word_grapheme(text))
            .map_or(0, |(index, text)| index + text.len()),
        GoToNextWord | DeleteNextWord => value[cursor..]
            .grapheme_indices(true)
            .skip_while(|(_, text)| !search_word_grapheme(text))
            .find(|(_, text)| !search_word_grapheme(text))
            .map_or(value.len(), |(index, _)| cursor + index),
        _ => {
            input.handle(request);
            // An insertion can merge with the grapheme to its right.
            set_search_cursor(input, search_cursor_byte(input));
            return;
        }
    };
    match request {
        DeletePrevChar | DeletePrevWord => delete_search_range(input, target..cursor),
        DeleteNextChar | DeleteNextWord => delete_search_range(input, cursor..target),
        _ => set_search_cursor(input, target),
    }
}

fn search_word_grapheme(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

/// Apply the event, returning whether it may have changed what's drawn.
pub fn handle(event: Event, app: &mut App) -> bool {
    if let Event::FocusGained | Event::FocusLost = event {
        app.focused = matches!(event, Event::FocusGained);
        return false;
    }
    // Key releases and mouse motion are ignored, so they need no new frame.
    let ignored = match &event {
        Event::Key(key) => key.kind != KeyEventKind::Press,
        Event::Mouse(mouse) => matches!(
            mouse.kind,
            MouseEventKind::Moved | MouseEventKind::Drag(_) | MouseEventKind::Up(_)
        ),
        _ => false,
    };
    if !ignored {
        if matches!(event, Event::Key(_)) {
            app.keyboard_layout_hint = None;
        }
        apply(event, app);
        // Input bursts can leave a commit or view and return before the next poll.
        app.cancel_stale_message_link();
        app.cancel_stale_editor_diagnosis();
    }
    !ignored
}

fn apply(event: Event, app: &mut App) {
    if let Event::Key(key) = event {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            app.quit = true;
            return;
        }
        if key.code == KeyCode::Char('l') && key.modifiers.contains(KeyModifiers::CONTROL) {
            app.redraw = true;
            return;
        }
        let entering_command = app.command_input.is_some();
        if key.code == KeyCode::Char('/') && app.accept_directory() {
            return;
        }
        if entering_command && !matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            app.stop_completing();
        }
        if let Some(input) = app.command_input.as_mut().or(app.search_input.as_mut()) {
            match key.code {
                KeyCode::Tab if entering_command => app.complete(true),
                KeyCode::BackTab if entering_command => app.complete(false),
                KeyCode::Esc if entering_command => app.command_input = None,
                KeyCode::Enter if entering_command => app.submit_command(),
                KeyCode::Esc => app.search_input = None,
                KeyCode::Enter => app.submit_search(),
                KeyCode::Char('r') if key.modifiers == KeyModifiers::CONTROL => {
                    app.search_input_regex = !app.search_input_regex;
                }
                KeyCode::Up => app.recall_input(true),
                KeyCode::Down => app.recall_input(false),
                // Alt+Backspace can arrive as ESC followed by Ctrl+H (0x08).
                KeyCode::Char('h')
                    if key.modifiers == (KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    edit_input(input, InputRequest::DeletePrevWord);
                }
                // Windows reports AltGr as Ctrl+Alt, so characters typed
                // with it carry modifiers tui-input does not insert.
                KeyCode::Char(c)
                    if key
                        .modifiers
                        .contains(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    edit_input(input, InputRequest::InsertChar(c));
                }
                _ => {
                    // Windows reports Shift on editing keys, which other
                    // terminals fold away; keep them working while it's held.
                    let mut key = key;
                    if !matches!(key.code, KeyCode::Char(_)) {
                        key.modifiers.remove(KeyModifiers::SHIFT);
                    }
                    // Terminals can report Readline's Meta shortcuts as Alt.
                    let request = match (key.code, key.modifiers) {
                        // Plain Backspace can arrive as Ctrl+H (0x08).
                        (KeyCode::Backspace, KeyModifiers::CONTROL) => {
                            Some(InputRequest::DeletePrevWord)
                        }
                        (KeyCode::Char('b'), KeyModifiers::ALT | KeyModifiers::META) => {
                            Some(InputRequest::GoToPrevWord)
                        }
                        (KeyCode::Char('f'), KeyModifiers::ALT | KeyModifiers::META) => {
                            Some(InputRequest::GoToNextWord)
                        }
                        (KeyCode::Char('d'), KeyModifiers::ALT | KeyModifiers::META) => {
                            Some(InputRequest::DeleteNextWord)
                        }
                        (KeyCode::Char(c), modifiers)
                            if modifiers.contains(KeyModifiers::ALT) && !c.is_control() =>
                        {
                            Some(InputRequest::InsertChar(c))
                        }
                        _ => to_input_request(&Event::Key(key)),
                    };
                    if let Some(request) = request {
                        edit_input(input, request);
                    }
                }
            }
            return;
        }
        // Command bindings use ASCII; text entry above accepts every script.
        if let KeyCode::Char(c) = key.code {
            if !c.is_ascii() && c.is_alphabetic() {
                app.keyboard_layout_hint = Some(crate::app::KeyboardLayoutHint::new(c));
                return;
            }
        }
        if let Some(menu) = &mut app.show_link_menu {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => app.show_link_menu = None,
                KeyCode::Up | KeyCode::Char('k') => {
                    menu.selected = menu.selected.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    menu.selected = (menu.selected + 1).min(menu.options.len() - 1);
                }
                KeyCode::Enter => app.select_show_link(),
                _ => {}
            }
            return;
        }
        if let Some(menu) = &mut app.item_menu {
            match key.code {
                KeyCode::Esc => app.item_menu = app.item_menu.take().and_then(|menu| menu.back()),
                KeyCode::Char('q' | '.') => app.item_menu = None,
                KeyCode::Up | KeyCode::Char('k') => menu.move_by(-1),
                KeyCode::Down | KeyCode::Char('j') => menu.move_by(1),
                KeyCode::Enter => {
                    if let Some(entry) = menu.selected_entry() {
                        item_actions::choose(app, entry);
                    }
                }
                key => {
                    if let Some(entry) = menu.entry_for(key) {
                        item_actions::choose(app, entry);
                    }
                }
            }
            return;
        }
        if let Some(index) = &mut app.view_menu {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q' | 'V') => app.view_menu = None,
                KeyCode::Up | KeyCode::Char('k') => *index = index.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => {
                    *index = (*index + 1).min(app.views.options().len() - 1);
                }
                KeyCode::Enter => app.select_view(),
                _ => {}
            }
            return;
        }
        if key.code == KeyCode::Char('V') {
            app.open_view_menu();
            return;
        }
        if app.help.is_some() {
            match key.code {
                KeyCode::Esc | KeyCode::Char('h') | KeyCode::Char('q') => app.help = None,
                KeyCode::Up | KeyCode::Char('k') => app.help_scroll.move_by(-1),
                KeyCode::Down | KeyCode::Char('j') => app.help_scroll.move_by(1),
                KeyCode::PageUp | KeyCode::Char('b') => app.help_scroll.page(-1),
                KeyCode::PageDown | KeyCode::Char(' ' | 'f') => app.help_scroll.page(1),
                KeyCode::Home | KeyCode::Char('g' | '<') => app.help_scroll.top(),
                KeyCode::End | KeyCode::Char('G' | '>') => app.help_scroll.bottom(),
                _ => {}
            }
            return;
        }
        if key.code == KeyCode::Char(':') {
            app.begin_command();
            return;
        }
        if key.code == KeyCode::Char('q') {
            app.quit = true;
            return;
        }
        if key.code == KeyCode::Esc {
            app.escape();
            return;
        }
        if key.code == KeyCode::Char('.') {
            item_actions::open_menu(app, None);
            return;
        }
        if let Some(action) = item_actions::of(app)
            .iter()
            .find(|action| action.key == key.code)
        {
            (action.run)(app);
            return;
        }
        if app.mode == Mode::Grep {
            match key.code {
                KeyCode::Backspace if app.has_reference_back() => app.reference_back(),
                // Rows other than matches fold instead.
                KeyCode::Enter | KeyCode::Tab => app.open_grep_match(),
                KeyCode::Char('B') if app.history == History::Grep => app.blame_grep_match(),
                KeyCode::Char('W') if app.is_file_list() => app.toggle_watch(),
                KeyCode::Char('e') => app.request_editor(),
                KeyCode::Char('z') => app.grep_action(crate::grep::Action::Fold),
                KeyCode::Char('Z') => app.grep_action(crate::grep::Action::FoldAll),
                KeyCode::Char('t') => app.grep_action(crate::grep::Action::HideExtension),
                KeyCode::Char('T') => app.grep_action(crate::grep::Action::Reset),
                KeyCode::Left | KeyCode::Right => {
                    if let Some(view) = &mut app.grep_view {
                        view.move_horizontal(key.code == KeyCode::Right);
                    }
                }
                _ => pager_key(key.code, app),
            }
            return;
        }
        if app.mode == Mode::GithubFile {
            match key.code {
                KeyCode::Char('e') => app.request_editor(),
                KeyCode::Backspace => app.reference_back(),
                _ => pager_key(key.code, app),
            }
            return;
        }
        if app.mode == Mode::RangeDiff {
            if key.code == KeyCode::Backspace && app.has_reference_back() {
                app.reference_back();
                return;
            }
            match key.code {
                KeyCode::Left | KeyCode::Right if key.modifiers.contains(KeyModifiers::SHIFT) => {
                    let delta = if key.code == KeyCode::Right { 1 } else { -1 };
                    app.range_diff_action(|view| view.jump_pair(delta));
                }
                KeyCode::Char('Z') => app.range_diff_action(|view| view.toggle_all_folds()),
                _ => pager_key(key.code, app),
            }
            return;
        }
        if key.code == KeyCode::Char('O') {
            app.open_github_commit();
            return;
        }
        if key.code == KeyCode::Char('W') && app.mode != Mode::Status {
            app.toggle_watch();
            return;
        }
        if key.code == KeyCode::Backspace && app.history == History::Blame && app.has_blame_back() {
            app.blame_back();
            return;
        }
        if key.code == KeyCode::Backspace
            && app.mode == Mode::Show
            && app.history == History::Bisect
        {
            app.switch_mode();
            return;
        }
        if key.code == KeyCode::Backspace && app.has_reference_back() {
            app.reference_back();
            return;
        }
        if key.code == KeyCode::Char('e')
            && (app.mode == Mode::Status
                || app.mode == Mode::Log
                    && matches!(app.history, History::Blame | History::Branches))
        {
            app.request_editor();
            return;
        }
        if key.code == KeyCode::Char('U') && matches!(app.mode, Mode::Show | Mode::Status) {
            app.cycle_stat_unit();
            return;
        }
        if app.mode == Mode::Status {
            if key.code == KeyCode::Char('C') {
                app.toggle_code_stats();
                return;
            }
            if key.code == KeyCode::Char('B') {
                app.open_bisect();
                return;
            }
            // Commit rows open the commit; other rows fold below.
            let commit = (key.code == KeyCode::Enter)
                .then(|| {
                    app.status_view
                        .as_ref()?
                        .selected_commit()
                        .map(str::to_owned)
                })
                .flatten();
            if let Some(commit) = commit {
                app.follow_reference(&commit);
                return;
            }
            match key.code {
                KeyCode::Char('A') => app.blame_status_line(),
                KeyCode::Char('H') => app.open_selected_history(),
                KeyCode::Tab => app.switch_mode(),
                KeyCode::Char('h') => app.open_help(),
                KeyCode::Left if key.modifiers.contains(KeyModifiers::SHIFT) => {
                    show_adjacent(app, -1)
                }
                KeyCode::Right if key.modifiers.contains(KeyModifiers::SHIFT) => {
                    show_adjacent(app, 1)
                }
                _ => {
                    if let Some(view) = &mut app.status_view {
                        match key.code {
                            KeyCode::Up | KeyCode::Char('k') => view.move_by(-1),
                            KeyCode::Down | KeyCode::Char('j') => view.move_by(1),
                            KeyCode::PageUp | KeyCode::Char('b') => {
                                view.move_by(-(view.height.max(1) as isize))
                            }
                            KeyCode::PageDown | KeyCode::Char(' ') | KeyCode::Char('f') => {
                                view.move_by(view.height.max(1) as isize)
                            }
                            KeyCode::Left | KeyCode::Right => view.pan(key.code == KeyCode::Right),
                            KeyCode::Home | KeyCode::Char('g' | '<') => view.cursor = 0,
                            KeyCode::End | KeyCode::Char('G' | '>') => view.bottom(),
                            KeyCode::Enter | KeyCode::Char('z') => view.toggle(),
                            KeyCode::Char('s') => {
                                view.toggle_stat();
                                app.show_stat = view.show_stat;
                            }
                            _ => {}
                        }
                    }
                }
            }
            return;
        }
        if app.mode == Mode::Log && app.history == History::Bisect {
            if matches!(key.code, KeyCode::Left | KeyCode::Right)
                && !key.modifiers.contains(KeyModifiers::SHIFT)
            {
                app.move_bisect_gap(key.code == KeyCode::Right);
                return;
            }
            if key.code == KeyCode::Char('z')
                || key.code == KeyCode::Enter && app.focused_bisect_gap().is_some()
            {
                app.toggle_bisect_gap();
                return;
            }
            if matches!(
                key.code,
                KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Home
                    | KeyCode::End
                    | KeyCode::Tab
                    | KeyCode::Char('g' | 'G' | '<' | '>' | '/' | '?' | 'n' | 'N')
            ) {
                if let Some(graph) = &mut app.bisect_graph {
                    graph.focus = None;
                }
            }
        }
        use crate::log_format::Field;
        let field = match key.code {
            KeyCode::Char(c) if app.mode == Mode::Log => {
                Field::for_key(c).filter(|field| match app.history {
                    History::Log | History::Bisect => true,
                    History::Blame => Field::ATTRIBUTION.contains(field),
                    History::Stash => matches!(field, Field::Author | Field::Date),
                    History::Branches => field == &Field::Date,
                    History::Reflog
                    | History::RangeDiff
                    | History::Grep
                    | History::GithubSearch => false,
                })
            }
            _ => None,
        };
        if let Some(field) = field {
            if app.log_format.shows(field) || app.ensure_blame() {
                app.log_format.toggle(field);
                app.search_match = None;
            }
            return;
        }
        match key.code {
            KeyCode::Tab => app.switch_mode(),
            KeyCode::Enter if app.mode == Mode::Log => app.open_log_row(),
            KeyCode::Char('p') if app.mode == Mode::Log && app.history == History::Blame => {
                app.blame_parent()
            }
            KeyCode::Backspace if app.mode == Mode::Log && app.history == History::Blame => {
                app.blame_back()
            }
            KeyCode::Char(c @ ('T' | 'M' | 'z' | 'Z')) if app.mode == Mode::Log => app
                .apply_log_action(match c {
                    'T' => LogAction::Reset,
                    'M' => LogAction::Merges,
                    'z' => LogAction::Fold,
                    _ => LogAction::FoldAll,
                }),
            KeyCode::Char('s') if app.mode == Mode::Show => app.toggle_show_stat(),
            KeyCode::Char('C') if app.mode == Mode::Show => app.toggle_code_stats(),
            KeyCode::Char('T') if app.mode == Mode::Show => app.toggle_file_filter(None),
            KeyCode::Char('B') if blame(app) => app.toggle_attribution(),
            KeyCode::Char('L') if blame(app) => {
                app.hide_blame_line_numbers = !app.hide_blame_line_numbers;
            }
            KeyCode::Char('+' | '=') if app.mode == Mode::Show => app.adjust_show_context(1),
            KeyCode::Char('-') if app.mode == Mode::Show => app.adjust_show_context(-1),
            KeyCode::Char('[') if app.mode == Mode::Show => app.jump_show_file(-1),
            KeyCode::Char(']') if app.mode == Mode::Show => app.jump_show_file(1),
            // Plain arrows act within the view, as horizontal keys do in
            // pagers; Shift-arrows step through history.
            KeyCode::Left | KeyCode::Right if key.modifiers.contains(KeyModifiers::SHIFT) => {
                let delta = if key.code == KeyCode::Right { 1 } else { -1 };
                if app.mode == Mode::Show {
                    show_adjacent(app, delta)
                } else {
                    app.move_adjacent(delta)
                }
            }
            KeyCode::Char('S') if app.text_view() => app.toggle_text_wrap(),
            KeyCode::Left | KeyCode::Right if app.mode == Mode::Show && app.on_summary_path() => {
                app.move_summary_path(key.code == KeyCode::Right)
            }
            KeyCode::Left | KeyCode::Right if app.text_view() => {
                app.pan_text(key.code == KeyCode::Right)
            }
            _ => pager_key(key.code, app),
        }
    } else if let Event::Mouse(mouse) = event {
        if app.view_menu.is_some() || app.show_link_menu.is_some() || app.command_input.is_some() {
            return;
        }
        let position = ratatui::layout::Position::new(mouse.column, mouse.row);
        if let Some(menu) = &app.item_menu {
            match mouse.kind {
                MouseEventKind::Down(MouseButton::Left) => match menu.entry_at(position) {
                    Some(entry) => item_actions::choose(app, entry),
                    None => app.item_menu = None,
                },
                // Reopen the menu on another row.
                MouseEventKind::Down(MouseButton::Right) => app.item_menu = None,
                _ => {}
            }
            if app.item_menu.is_some() || mouse.kind != MouseEventKind::Down(MouseButton::Right) {
                return;
            }
        }
        // The views behind the help overlay and search prompt ignore the
        // mouse. The header stays visible, so its tabs still close help.
        let tab_click = mouse.kind == MouseEventKind::Down(MouseButton::Left)
            && mouse.row == 0
            && ((app.log_tab_start..app.log_tab_end).contains(&mouse.column)
                || (app.show_tab_start..app.show_tab_end).contains(&mouse.column));
        if app.help.is_some() && !tab_click && app.search_input.is_none() {
            match mouse.kind {
                MouseEventKind::ScrollUp => app.help_scroll.move_by(-3),
                MouseEventKind::ScrollDown => app.help_scroll.move_by(3),
                _ => {}
            }
            return;
        }
        if app.search_input.is_some() {
            return;
        }
        if mouse.kind == MouseEventKind::Down(MouseButton::Right) {
            let selected = match app.mode {
                Mode::Show => app.select_show_row_at(position),
                Mode::Grep if app.is_file_list() => app
                    .grep_view
                    .as_mut()
                    .is_some_and(|view| view.select_at(mouse.row)),
                Mode::Log if matches!(app.history, History::Log | History::Branches) => {
                    app.select_log_row_at(mouse.row)
                }
                Mode::RangeDiff => app
                    .range_diff_view
                    .as_mut()
                    .is_some_and(|view| view.click(mouse.row)),
                _ => false,
            };
            if selected {
                app.search_match = None;
                item_actions::open_menu(app, Some(position));
            }
            return;
        }
        if let Some(view) = app.pager_view() {
            match mouse.kind {
                MouseEventKind::ScrollUp => view.wheel(-3),
                MouseEventKind::ScrollDown => view.wheel(3),
                MouseEventKind::Down(MouseButton::Left) if app.mode == Mode::Grep => {
                    app.search_match = None;
                    if app
                        .grep_view
                        .as_mut()
                        .is_some_and(|view| view.click(mouse.column, mouse.row))
                    {
                        app.open_grep_match();
                    }
                }
                MouseEventKind::Down(MouseButton::Left) => {
                    let clicked = app.range_diff_view.as_mut().and_then(|view| {
                        app.search_match = None;
                        view.click(mouse.row)
                            .then(|| view.clicked_commit(mouse.column, mouse.row))?
                    });
                    if let Some(hash) = clicked {
                        app.follow_reference(&hash);
                        return;
                    }
                    if let Some(view) = &mut app.github_file_view {
                        app.search_match = None;
                        view.pager.click(mouse.row);
                    }
                }
                _ => {}
            }
            return;
        }
        if app.mode == Mode::Show && mouse.kind == MouseEventKind::Down(MouseButton::Left) {
            if app
                .stat_unit_button
                .is_some_and(|rect| rect.contains((mouse.column, mouse.row).into()))
            {
                app.cycle_stat_unit();
                return;
            }
            if app
                .code_stats_button
                .is_some_and(|rect| rect.contains((mouse.column, mouse.row).into()))
            {
                app.toggle_code_stats();
                return;
            }
            let filter = app
                .file_filter_buttons
                .iter()
                .find(|(rect, _)| rect.contains((mouse.column, mouse.row).into()))
                .map(|(_, category)| category.clone());
            if let Some(category) = filter {
                app.toggle_file_filter(category);
                return;
            }
        }
        if app.mode == Mode::Log && mouse.kind == MouseEventKind::Down(MouseButton::Left) {
            let action = app
                .type_buttons
                .iter()
                .find(|(rect, _)| rect.contains((mouse.column, mouse.row).into()))
                .map(|(_, kind)| kind.clone());
            if let Some(kind) = action {
                app.apply_log_action(kind);
                return;
            }
        }

        if app.mode == Mode::Status && mouse.row != 0 {
            let bisect = matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
                && app
                    .status_view
                    .as_ref()
                    .and_then(|view| view.bisect_button)
                    .is_some_and(|rect| rect.contains((mouse.column, mouse.row).into()));
            if bisect {
                app.open_bisect();
                return;
            }
            if let Some(view) = &mut app.status_view {
                match mouse.kind {
                    MouseEventKind::ScrollUp => view.move_by(-3),
                    MouseEventKind::ScrollDown => view.move_by(3),
                    MouseEventKind::Down(MouseButton::Left) => view.click(mouse.row),
                    _ => {}
                }
            }
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight if app.text_view() => {
                app.pan_text(mouse.kind == MouseEventKind::ScrollRight);
            }
            MouseEventKind::ScrollUp if app.mode == Mode::Show => app.scroll_show(-3),
            MouseEventKind::ScrollDown if app.mode == Mode::Show => app.scroll_show(3),
            MouseEventKind::ScrollUp if wrapped_blame(app) => app.move_by(-2, 3),
            MouseEventKind::ScrollDown if wrapped_blame(app) => app.move_by(2, 3),
            MouseEventKind::ScrollUp => app.move_by(-1, 3),
            MouseEventKind::ScrollDown => app.move_by(1, 3),
            MouseEventKind::Down(MouseButton::Left) if mouse.row == 0 => {
                if app
                    .branch_diff_button
                    .is_some_and(|rect| rect.contains((mouse.column, mouse.row).into()))
                {
                    app.request_branch_diff();
                    return;
                }
                if (app.log_tab_start..app.log_tab_end).contains(&mouse.column) {
                    if app.mode != Mode::Log {
                        app.switch_mode();
                    }
                    app.help = None;
                } else if (app.show_tab_start..app.show_tab_end).contains(&mouse.column) {
                    if app.mode == Mode::Log {
                        app.switch_mode();
                    }
                    app.help = None;
                }
            }
            MouseEventKind::Down(MouseButton::Left)
                if app.mode == Mode::Log && mouse.row >= app.log_row_origin =>
            {
                if let Some((_, row, edge)) = app
                    .visible_bisect_gaps
                    .iter()
                    .find(|(rect, _, _)| rect.contains((mouse.column, mouse.row).into()))
                    .cloned()
                {
                    app.click_bisect_gap(row, edge);
                    return;
                }
                if let Some(url) = app
                    .visible_log_urls
                    .iter()
                    .find(|(rect, _)| rect.contains((mouse.column, mouse.row).into()))
                    .map(|(_, url)| url.clone())
                {
                    app.follow_link(&crate::commit_links::Target::Url(url));
                    return;
                }
                if let Some(link) = app
                    .visible_log_links
                    .iter()
                    .find(|(rect, _)| rect.contains((mouse.column, mouse.row).into()))
                    .map(|(_, link)| *link)
                {
                    app.follow_fixup(link);
                    return;
                }
                if let Some(fork) = app
                    .visible_log_forks
                    .iter()
                    .find(|(rect, _)| rect.contains((mouse.column, mouse.row).into()))
                    .map(|(_, fork)| fork.clone())
                {
                    app.open_fork(&fork);
                    return;
                }
                let row = usize::from(mouse.row - app.log_row_origin);
                if let Some(Some(selected)) = app.visible_log_rows.get(row).copied() {
                    if app.history == History::Branches {
                        app.selected = selected;
                        app.open_branch();
                    } else if app.history == History::Blame && app.blame_wrap.enabled {
                        if crate::ui::focus_wrapped_blame(app, row, selected) {
                            app.open_log_row();
                        }
                    } else {
                        let had_gap_focus = app.focused_bisect_gap().is_some();
                        if let Some(graph) = &mut app.bisect_graph {
                            graph.focus = None;
                        }
                        if app.selected == selected && !had_gap_focus {
                            app.open_log_row();
                        } else {
                            app.selected = selected;
                        }
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Left)
                if app.mode == Mode::Show && mouse.row >= app.show_row_origin =>
            {
                let row = usize::from(mouse.row - app.show_row_origin);
                if row < app.visible_show_rows {
                    if let Some((_, index, target)) = app
                        .visible_show_paths
                        .iter()
                        .find(|(rect, _, _)| rect.contains((mouse.column, mouse.row).into()))
                        .cloned()
                    {
                        app.click_summary_path(index, target, app.show_offset + row);
                        return;
                    }
                    let reference = app
                        .visible_show_links
                        .iter()
                        .find(|(rect, _)| rect.contains((mouse.column, mouse.row).into()))
                        .map(|(_, target)| target.clone());
                    if let Some(target) = reference {
                        app.click_show_link(target);
                    } else {
                        app.click_show_row(row);
                    }
                }
            }
            _ => {}
        }
    }
}

fn blame(app: &App) -> bool {
    app.mode == Mode::Log && app.history == History::Blame
}

fn wrapped_blame(app: &App) -> bool {
    blame(app) && app.blame_wrap.enabled
}

/// Navigation shared by history, patches, and the range-diff text pager.
fn pager_key(code: KeyCode, app: &mut App) {
    match code {
        KeyCode::Up | KeyCode::Char('k') => app.move_by(-1, 1),
        KeyCode::Down | KeyCode::Char('j') => app.move_by(1, 1),
        KeyCode::PageUp | KeyCode::Char('b') if app.mode == Mode::Show => {
            app.scroll_show(-(app.visible_show_rows.max(1) as isize));
        }
        KeyCode::PageDown | KeyCode::Char(' ') | KeyCode::Char('f') if app.mode == Mode::Show => {
            app.scroll_show(app.visible_show_rows.max(1) as isize);
        }
        KeyCode::PageUp | KeyCode::Char('b') if blame(app) => {
            app.move_by(-2, app.blame_wrap.height);
        }
        KeyCode::PageDown | KeyCode::Char(' ' | 'f') if blame(app) => {
            app.move_by(2, app.blame_wrap.height);
        }
        KeyCode::PageUp | KeyCode::Char('b') => app.move_by(-2, 20),
        KeyCode::PageDown | KeyCode::Char(' ' | 'f') => app.move_by(2, 20),
        KeyCode::Char('g' | '<') | KeyCode::Home => app.top(),
        KeyCode::Char('G' | '>') | KeyCode::End => app.bottom(),
        KeyCode::Char('/') => app.begin_search(false),
        KeyCode::Char('?') => app.begin_search(true),
        KeyCode::Char('n') => app.repeat_search(false),
        KeyCode::Char('N') => app.repeat_search(true),
        KeyCode::Char('h') => app.open_help(),
        _ => {}
    }
}

/// Whether the event targets what's on screen, as clicks do, rather than
/// acting relative to the current state, as keys and the wheel do.
pub fn is_click(event: &Event) -> bool {
    matches!(event, Event::Mouse(mouse) if matches!(mouse.kind, MouseEventKind::Down(_)))
}

fn show_adjacent(app: &mut App, delta: isize) {
    if app.move_selection(delta) {
        app.show_offset = 0;
        app.show_cursor = 0;
        app.mode = Mode::Show;
        app.load_show();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, KeyModifiers, MouseEvent};

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn tab_cycles_prompt_completions_and_typing_continues_from_the_choice() {
        let mut app = App::new(Vec::new());
        let value = |app: &App| app.command_input.as_ref().unwrap().value().to_owned();
        let typed = |app: &mut App, text: &str| {
            for c in text.chars() {
                handle(key(KeyCode::Char(c)), app);
            }
        };
        handle(key(KeyCode::Char(':')), &mut app);
        typed(&mut app, "st");
        handle(key(KeyCode::Tab), &mut app);
        assert_eq!(value(&app), "status ");
        handle(key(KeyCode::Tab), &mut app);
        assert_eq!(value(&app), "stash ");
        handle(key(KeyCode::BackTab), &mut app);
        assert_eq!(value(&app), "status ");
        handle(key(KeyCode::BackTab), &mut app);
        assert_eq!(value(&app), "stash show ");
        assert_eq!(app.prompt_completions().unwrap().1, Some(2));
        // Typing accepts the choice; the next Tab completes what follows it.
        typed(&mut app, "--s");
        assert_eq!(app.prompt_completions().unwrap().1, None);
        handle(key(KeyCode::Tab), &mut app);
        assert_eq!(value(&app), "stash show --stat ");
        // Within the line, completion applies at the cursor.
        for _ in 0.."--stat ".len() {
            handle(key(KeyCode::Left), &mut app);
        }
        typed(&mut app, "--s ");
        handle(key(KeyCode::Left), &mut app);
        handle(key(KeyCode::Tab), &mut app);
        assert_eq!(value(&app), "stash show --stat --stat ");
        typed(&mut app, "!");
        assert_eq!(value(&app), "stash show --stat! --stat ");
    }

    #[test]
    fn tab_replaces_the_word_at_the_cursor_and_keeps_later_arguments() {
        let mut app = App::new(Vec::new());
        app.command_input = Some(Input::new("status --watch".into()).with_cursor(2));
        let value = |app: &App| app.command_input.as_ref().unwrap().value().to_owned();
        handle(key(KeyCode::Tab), &mut app);
        assert_eq!(value(&app), "status --watch");
        handle(key(KeyCode::Tab), &mut app);
        assert_eq!(value(&app), "stash --watch");
    }

    #[test]
    fn tab_leaves_existing_arguments_it_would_drop_or_repeat() {
        let mut app = App::new(Vec::new());
        for (text, cursor) in [
            // Before a word, rather than in it.
            ("stash --stat", "stash ".len()),
            ("status", 0),
            // The only completion is gh search code.
            ("gh search code foo", "gh s".len()),
        ] {
            app.command_input = Some(Input::new(text.into()).with_cursor(cursor));
            handle(key(KeyCode::Tab), &mut app);
            assert_eq!(app.command_input.as_ref().unwrap().value(), text);
        }
    }

    #[test]
    fn layout_hint_is_visible_in_navigation_and_expires_without_losing_status() {
        use ratatui::{backend::TestBackend, Terminal};
        use std::time::Duration;

        for mode in [
            Mode::Log,
            Mode::Show,
            Mode::Status,
            Mode::Grep,
            Mode::GithubFile,
            Mode::RangeDiff,
        ] {
            let mut app = App::new(Vec::new());
            app.mode = mode;
            app.status = Some("Existing error".into());
            handle(key(KeyCode::Char('ש')), &mut app);
            let hint = app.keyboard_layout_hint.unwrap();
            let since = hint.since;
            assert_eq!(hint.letter, 'ש');
            let mut terminal = Terminal::new(TestBackend::new(80, 6)).unwrap();
            terminal
                .draw(|frame| crate::ui::draw(frame, &mut app))
                .unwrap();
            let footer: String = (0..80)
                .map(|x| terminal.backend().buffer()[(x, 5)].symbol())
                .collect();
            assert!(
                footer.contains("check your keyboard layout"),
                "{mode:?}: {footer}"
            );
            assert!(!app.poll_keyboard_layout_hint(since + Duration::from_millis(100)));
            let flashed = terminal.backend().buffer().clone();
            assert!(app.poll_keyboard_layout_hint(since + Duration::from_millis(150)));
            terminal
                .draw(|frame| crate::ui::draw(frame, &mut app))
                .unwrap();
            // The visual bell inverts every cell, including the footer, and
            // restores its colors without changing the rendered text.
            for (flashed, restored) in flashed
                .content
                .iter()
                .zip(&terminal.backend().buffer().content)
            {
                assert_eq!(flashed.symbol(), restored.symbol());
                assert_eq!(flashed.fg, restored.fg);
                assert_eq!(flashed.bg, restored.bg);
                assert_eq!(
                    flashed.modifier ^ ratatui::style::Modifier::REVERSED,
                    restored.modifier
                );
            }
            assert!(!app.poll_keyboard_layout_hint(since + Duration::from_secs(2)));
            assert!(app.poll_keyboard_layout_hint(since + Duration::from_secs(3)));
            assert_eq!(app.status.as_deref(), Some("Existing error"));
            assert!(app.keyboard_layout_hint.is_none());
        }
    }

    #[test]
    fn search_accepts_altgr_characters() {
        let mut app = App::new(Vec::new());
        app.begin_search(false);
        let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
        for c in ['@', '{'] {
            handle(Event::Key(KeyEvent::new(KeyCode::Char(c), altgr)), &mut app);
        }
        assert_eq!(app.search_query(), Some("@{"));
        // Plain Alt is a readline word motion, not AltGr.
        handle(
            Event::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT)),
            &mut app,
        );
        assert_eq!(app.search_query(), Some("@{"));
        assert_eq!(app.search_input.as_ref().unwrap().cursor(), 0);
    }

    #[test]
    fn search_editing_keys_work_while_shift_is_held() {
        let mut app = App::new(Vec::new());
        app.begin_search(false);
        app.search_input = Some("abc".into());
        let shifted = |code| Event::Key(KeyEvent::new(code, KeyModifiers::SHIFT));
        handle(shifted(KeyCode::Backspace), &mut app);
        assert_eq!(app.search_query(), Some("ab"));
        handle(shifted(KeyCode::Home), &mut app);
        handle(shifted(KeyCode::Right), &mut app);
        handle(shifted(KeyCode::Delete), &mut app);
        assert_eq!(app.search_query(), Some("a"));
    }

    #[test]
    fn search_accepts_printable_alt_characters_without_shortcuts() {
        let mut app = App::new(Vec::new());
        app.begin_search(false);
        for (c, modifiers) in [
            ('é', KeyModifiers::ALT),
            ('É', KeyModifiers::ALT | KeyModifiers::SHIFT),
        ] {
            handle(
                Event::Key(KeyEvent::new(KeyCode::Char(c), modifiers)),
                &mut app,
            );
        }
        assert_eq!(app.search_query(), Some("éÉ"));
    }

    #[test]
    fn search_forward_word_bindings_stop_at_word_ends() {
        let mut app = App::new(Vec::new());
        app.begin_search(false);
        app.search_input = Some("one two three".into());
        handle(key(KeyCode::Home), &mut app);

        let alt = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT));
        handle(alt('f'), &mut app);
        assert_eq!(app.search_input.as_ref().unwrap().cursor(), 3);
        handle(alt('d'), &mut app);
        assert_eq!(app.search_query(), Some("one three"));
        handle(alt('f'), &mut app);
        assert_eq!(app.search_input.as_ref().unwrap().cursor(), 9);
    }

    #[test]
    fn search_moves_and_deletes_whole_graphemes() {
        let mut app = App::new(Vec::new());
        app.begin_search(false);
        app.search_input = Some("e\u{301}👩‍💻x".into());

        handle(key(KeyCode::Left), &mut app);
        handle(key(KeyCode::Left), &mut app);
        assert_eq!(app.search_input.as_ref().unwrap().cursor(), 2);
        handle(key(KeyCode::Right), &mut app);
        assert_eq!(app.search_input.as_ref().unwrap().cursor(), 5);
        handle(key(KeyCode::Backspace), &mut app);
        assert_eq!(app.search_query(), Some("e\u{301}x"));
        handle(key(KeyCode::Left), &mut app);
        assert_eq!(app.search_input.as_ref().unwrap().cursor(), 0);
        handle(key(KeyCode::Delete), &mut app);
        assert_eq!(app.search_query(), Some("x"));
    }

    #[test]
    fn search_word_editing_keeps_combining_marks_with_their_letters() {
        let mut app = App::new(Vec::new());
        app.begin_search(false);
        app.search_input = Some("one e\u{301}te".into());
        handle(
            Event::Key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL)),
            &mut app,
        );
        assert_eq!(app.search_query(), Some("one "));
    }

    #[test]
    fn search_control_backspace_deletes_the_previous_word_in_place() {
        let mut app = App::new(Vec::new());
        app.begin_search(false);
        app.search_input = Some("one two three".into());
        handle(key(KeyCode::Home), &mut app);
        let next_word = Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::ALT));
        handle(next_word.clone(), &mut app);
        handle(next_word, &mut app);
        handle(
            Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL)),
            &mut app,
        );
        assert_eq!(app.search_query(), Some("one  three"));
        assert_eq!(app.search_input.as_ref().unwrap().cursor(), 4);
    }

    #[test]
    fn search_backspace_encoded_as_control_h_deletes_one_grapheme() {
        let mut app = App::new(Vec::new());
        app.begin_search(false);
        app.search_input = Some("one cafe\u{301}".into());
        // Crossterm decodes the 0x08 byte sent by some Backspace keys as Ctrl+H.
        handle(
            Event::Key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL)),
            &mut app,
        );
        assert_eq!(app.search_query(), Some("one caf"));
    }

    #[test]
    fn search_alt_backspace_deletes_the_previous_word_with_either_encoding() {
        let mut app = App::new(Vec::new());
        for (code, modifiers) in [
            (KeyCode::Backspace, KeyModifiers::ALT),
            (
                KeyCode::Char('h'),
                KeyModifiers::ALT | KeyModifiers::CONTROL,
            ),
        ] {
            app.begin_search(false);
            app.search_input = Some("one two".into());
            handle(Event::Key(KeyEvent::new(code, modifiers)), &mut app);
            assert_eq!(app.search_query(), Some("one "));
        }
    }

    #[test]
    fn layout_hint_clears_on_the_next_key_and_search_keeps_unicode() {
        let mut app = App::new(Vec::new());
        handle(key(KeyCode::Char('ש')), &mut app);
        let mut release = KeyEvent::new(KeyCode::Char('ש'), KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        assert!(!handle(Event::Key(release), &mut app));
        assert!(app.keyboard_layout_hint.is_some());
        handle(key(KeyCode::Char('/')), &mut app);
        assert!(app.keyboard_layout_hint.is_none());
        for c in "שלום 界".chars() {
            handle(key(KeyCode::Char(c)), &mut app);
            assert!(app.keyboard_layout_hint.is_none());
        }
        assert_eq!(app.search_query(), Some("שלום 界"));
        handle(key(KeyCode::Esc), &mut app);
        handle(key(KeyCode::Char('ש')), &mut app);
        handle(key(KeyCode::Down), &mut app);
        assert!(app.keyboard_layout_hint.is_none());
    }

    #[test]
    fn field_keys_toggle_log_rendering_but_do_not_edit_show_or_search() {
        let commit = crate::log_format::tests::commit();
        let mut app = App::new(vec![commit.clone()]);
        handle(key(KeyCode::Char('a')), &mut app);
        assert!(!app.log_format.text(&commit).contains("Alice"));
        app.mode = Mode::Show;
        handle(key(KeyCode::Char('a')), &mut app);
        assert!(!app.log_format.text(&commit).contains("Alice"));
        app.mode = Mode::Log;
        app.begin_search(false);
        handle(key(KeyCode::Char('a')), &mut app);
        assert_eq!(app.search_query(), Some("a"));
        handle(key(KeyCode::Esc), &mut app);
        handle(key(KeyCode::Char('a')), &mut app);
        assert!(app.log_format.text(&commit).contains(" Alice "));
    }

    #[test]
    fn enter_opens_show_and_escape_returns_to_log() {
        let mut app = App::new(Vec::new());
        handle(key(KeyCode::Enter), &mut app);
        assert_eq!(app.mode, Mode::Show);
        handle(key(KeyCode::Esc), &mut app);
        assert_eq!(app.mode, Mode::Log);
        handle(key(KeyCode::Esc), &mut app);
        assert!(!app.quit);

        app.exit_on_esc = true;
        handle(key(KeyCode::Enter), &mut app);
        handle(key(KeyCode::Esc), &mut app);
        assert_eq!(app.mode, Mode::Log);
        assert!(!app.quit);
        app.begin_search(false);
        handle(key(KeyCode::Esc), &mut app);
        assert!(app.search_input.is_none());
        assert!(!app.quit);
        app.open_help();
        handle(key(KeyCode::Esc), &mut app);
        assert!(app.help.is_none());
        assert!(!app.quit);
        app.mode = Mode::Status;
        handle(key(KeyCode::Esc), &mut app);
        assert_eq!(app.mode, Mode::Log);
        assert!(!app.quit);
        handle(key(KeyCode::Esc), &mut app);
        assert!(app.quit);
    }

    #[test]
    fn escape_can_quit_standalone_pagers_and_patches() {
        for mode in [Mode::Grep, Mode::RangeDiff, Mode::GithubFile, Mode::Show] {
            let mut commit = crate::log_format::tests::commit();
            commit.kind = crate::git::CommitKind::Staged;
            let mut app = App::new(vec![commit]);
            app.mode = mode;
            handle(key(KeyCode::Esc), &mut app);
            assert!(!app.quit, "{mode:?} without the option");

            app.exit_on_esc = true;
            handle(key(KeyCode::Esc), &mut app);
            assert!(app.quit, "{mode:?} with the option");
        }
    }

    #[test]
    fn regex_search_repeats_in_both_directions_and_rejects_invalid_patterns() {
        let commits = ["start", "Foo1", "foo[0-9]", "foo2"].map(|subject| {
            let mut commit = crate::log_format::tests::commit();
            commit.subject = subject.into();
            commit
        });
        let mut app = App::new(Vec::from(commits));
        let toggle_regex = || Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        let type_query = |app: &mut App, query: &str| {
            for c in query.chars() {
                handle(key(KeyCode::Char(c)), app);
            }
        };

        handle(key(KeyCode::Char('/')), &mut app);
        type_query(&mut app, "foo[0-9]");
        handle(key(KeyCode::Enter), &mut app);
        assert_eq!(app.selected, 2);

        handle(key(KeyCode::Char('?')), &mut app);
        handle(toggle_regex(), &mut app);
        type_query(&mut app, "foo[0-9]");
        handle(key(KeyCode::Enter), &mut app);
        assert_eq!(app.selected, 1);
        handle(key(KeyCode::Char('n')), &mut app);
        assert_eq!(app.selected, 3);
        handle(key(KeyCode::Char('N')), &mut app);
        assert_eq!(app.selected, 1);

        handle(key(KeyCode::Char('/')), &mut app);
        handle(toggle_regex(), &mut app);
        type_query(&mut app, "[");
        handle(key(KeyCode::Enter), &mut app);
        assert_eq!(app.search_query(), Some("["), "the prompt stays open");
        use ratatui::{backend::TestBackend, Terminal};
        let mut terminal = Terminal::new(TestBackend::new(40, 6)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let above_prompt: String = (0..40)
            .map(|x| terminal.backend().buffer()[(x, 4)].symbol())
            .collect();
        assert!(
            above_prompt.starts_with("Invalid regex: "),
            "{above_prompt}"
        );

        // Recalling a search restores its kind, and the draft keeps its own.
        handle(key(KeyCode::Up), &mut app);
        assert_eq!(app.search_query(), Some("foo[0-9]"));
        assert!(app.search_input_regex);
        handle(key(KeyCode::Up), &mut app);
        assert!(!app.search_input_regex);
        handle(key(KeyCode::Down), &mut app);
        handle(key(KeyCode::Down), &mut app);
        assert_eq!(app.search_query(), Some("["));
        assert!(app.search_input_regex);
        handle(key(KeyCode::Esc), &mut app);
        handle(key(KeyCode::Char('n')), &mut app);
        assert_eq!(app.selected, 3);
    }

    #[test]
    fn search_history_can_be_recalled_edited_and_shared_between_views() {
        let mut app = App::new(Vec::new());
        handle(key(KeyCode::Char('/')), &mut app);
        for c in "first".chars() {
            handle(key(KeyCode::Char(c)), &mut app);
        }
        handle(key(KeyCode::Enter), &mut app);
        app.mode = Mode::Show;
        handle(key(KeyCode::Char('?')), &mut app);
        handle(key(KeyCode::Up), &mut app);
        assert_eq!(app.search_query(), Some("first"));
        assert!(app.search_input_reverse);
        handle(key(KeyCode::Backspace), &mut app);
        handle(key(KeyCode::Char('!')), &mut app);
        handle(key(KeyCode::Enter), &mut app);
        assert_eq!(app.search.as_ref().map(AsRef::as_ref), Some("firs!"));
        handle(key(KeyCode::Char('/')), &mut app);
        handle(key(KeyCode::Char('d')), &mut app);
        handle(key(KeyCode::Left), &mut app);
        handle(key(KeyCode::Up), &mut app);
        assert_eq!(app.search_query(), Some("firs!"));
        handle(key(KeyCode::Up), &mut app);
        handle(key(KeyCode::Up), &mut app);
        assert_eq!(app.search_query(), Some("first"));
        handle(key(KeyCode::Down), &mut app);
        assert_eq!(app.search_query(), Some("firs!"));
        handle(key(KeyCode::Down), &mut app);
        handle(key(KeyCode::Down), &mut app);
        assert_eq!(app.search_query(), Some("d"));
        assert_eq!(app.search_input.as_ref().unwrap().cursor(), 0);
        handle(key(KeyCode::Esc), &mut app);
        handle(key(KeyCode::Char('/')), &mut app);
        handle(key(KeyCode::Up), &mut app);
        assert_eq!(app.search_query(), Some("firs!"));
    }

    #[test]
    fn search_history_ignores_empty_cancelled_and_consecutive_duplicate_queries() {
        let mut app = App::new(Vec::new());
        handle(key(KeyCode::Char('/')), &mut app);
        handle(key(KeyCode::Up), &mut app);
        handle(key(KeyCode::Down), &mut app);
        assert_eq!(app.search_query(), Some(""));
        handle(key(KeyCode::Enter), &mut app);
        for query in ["older", "newer", "newer"] {
            app.begin_search(false);
            app.search_input = Some(query.into());
            handle(key(KeyCode::Enter), &mut app);
        }
        app.begin_search(false);
        app.search_input = Some("cancelled".into());
        handle(key(KeyCode::Esc), &mut app);
        app.begin_search(false);
        handle(key(KeyCode::Enter), &mut app);
        app.begin_search(false);
        handle(key(KeyCode::Up), &mut app);
        assert_eq!(app.search_query(), Some("newer"));
        handle(key(KeyCode::Up), &mut app);
        assert_eq!(app.search_query(), Some("older"));
    }

    #[test]
    fn question_mark_starts_reverse_search() {
        let mut app = App::new(Vec::new());
        handle(key(KeyCode::Char('?')), &mut app);
        assert_eq!(app.search_query(), Some(""));
        assert!(app.search_input_reverse);
    }

    #[test]
    fn help_captures_escape() {
        let mut app = App::new(Vec::new());
        handle(key(KeyCode::Char('h')), &mut app);
        assert!(app.help.is_some());
        handle(key(KeyCode::Esc), &mut app);
        assert!(app.help.is_none());
    }

    #[test]
    fn header_tabs_are_clickable() {
        let mut app = App::new(Vec::new());
        let click = |column| {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row: 0,
                modifiers: KeyModifiers::NONE,
            })
        };
        handle(click(app.show_tab_start), &mut app);
        assert_eq!(app.mode, Mode::Show);
        handle(click(app.log_tab_start), &mut app);
        assert_eq!(app.mode, Mode::Log);
    }

    #[test]
    fn clicking_a_log_row_selects_then_opens_its_commit() {
        let mut app = App::new(Vec::new());
        app.log_row_origin = 1;
        app.visible_log_rows = vec![Some(4), Some(5), Some(6)];
        handle(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 20,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }),
            &mut app,
        );
        assert_eq!(app.selected, 5);
        assert_eq!(app.mode, Mode::Log);
        handle(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 20,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }),
            &mut app,
        );
        assert_eq!(app.mode, Mode::Show);
    }

    #[test]
    fn help_and_search_prompt_shield_the_view_but_tabs_close_help() {
        let click = |column, row| {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        let wheel = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 20,
            row: 2,
            modifiers: KeyModifiers::NONE,
        });
        let commits: Vec<_> = (0..8)
            .map(|i| {
                let mut commit = crate::log_format::tests::commit();
                commit.hash = i.to_string();
                commit
            })
            .collect();
        let mut app = App::new(commits);
        app.log_row_origin = 1;
        app.visible_log_rows = vec![Some(4), Some(5), Some(6)];
        app.open_help();
        handle(click(20, 2), &mut app);
        handle(wheel.clone(), &mut app);
        assert_eq!(app.selected, 0);
        assert!(app.help.is_some());
        handle(click(app.show_tab_start, 0), &mut app);
        assert_eq!(app.mode, Mode::Show);
        assert!(app.help.is_none());

        app.mode = Mode::Log;
        app.begin_search(false);
        handle(click(20, 2), &mut app);
        handle(wheel, &mut app);
        handle(click(app.show_tab_start, 0), &mut app);
        assert_eq!(app.selected, 0);
        assert_eq!(app.mode, Mode::Log);
        assert_eq!(app.search_query(), Some(""));
    }

    #[test]
    fn log_forward_page_keys_skip_filtered_commits() {
        for code in [KeyCode::Char('f'), KeyCode::Char(' '), KeyCode::PageDown] {
            let commits: Vec<_> = (0..60)
                .map(|i| {
                    let mut commit = crate::log_format::tests::commit();
                    commit.hash = i.to_string();
                    commit.subject = if i % 2 == 0 {
                        "feat: visible"
                    } else {
                        "test: hidden"
                    }
                    .into();
                    commit.parents.clear();
                    commit.decorations.clear();
                    commit
                })
                .collect();
            let mut app = App::new(commits);
            app.apply_log_action(LogAction::Type("test".into()));
            handle(key(code), &mut app);
            assert_eq!(app.selected, 40, "{code:?}");
            handle(key(code), &mut app);
            assert_eq!(app.selected, 58, "{code:?}");
        }
    }

    #[test]
    fn show_page_keys_scroll_the_viewport_and_keep_the_cursor_visible() {
        let app = || {
            let mut app = App::new(Vec::new());
            app.mode = Mode::Show;
            app.show_rows = (0..30)
                .map(|source| crate::app::ShowRow {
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
            app.show_offset = 10;
            app.show_cursor = 12;
            app
        };

        for code in [KeyCode::Char('f'), KeyCode::Char(' '), KeyCode::PageDown] {
            let mut app = app();
            handle(key(code), &mut app);
            assert_eq!(app.show_offset, 15, "wrong offset for {code:?}");
            assert_eq!(app.show_cursor, 15, "hidden cursor for {code:?}");
        }
        for code in [KeyCode::PageUp, KeyCode::Char('b')] {
            let mut app = app();
            handle(key(code), &mut app);
            assert_eq!(app.mode, Mode::Show, "left Show for {code:?}");
            assert_eq!(app.show_offset, 5, "wrong offset for {code:?}");
            assert_eq!(app.show_cursor, 9, "hidden cursor for {code:?}");
        }
    }

    #[test]
    fn show_mouse_wheel_scrolls_immediately_and_keeps_cursor_visible() {
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_rows = (0..30)
            .map(|source| crate::app::ShowRow {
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
        app.show_offset = 10;
        app.show_cursor = 14;

        let wheel_down = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        handle(wheel_down.clone(), &mut app);
        assert_eq!(app.show_offset, 13);
        assert_eq!(app.show_cursor, 14);

        handle(wheel_down, &mut app);
        assert_eq!(app.show_offset, 16);
        assert_eq!(app.show_cursor, 16);
    }

    #[test]
    fn control_c_quits_even_during_search() {
        let mut app = App::new(Vec::new());
        app.begin_search(false);
        handle(
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            &mut app,
        );
        assert!(app.quit);
    }

    #[test]
    fn control_l_requests_a_redraw_even_during_search() {
        let mut app = App::new(Vec::new());
        app.begin_search(false);
        handle(
            Event::Key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL)),
            &mut app,
        );
        assert!(app.redraw);
        assert_eq!(app.search_query(), Some(""));
    }
}
