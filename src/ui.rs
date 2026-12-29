use crate::{
    ansi,
    app::{App, History, LogAction, Mode, ShowScroll, Title},
    key_help::{self, KeyHelp},
    keys::{self, Action, HelpPane, HelpRow, HelpView, Keymap, Mark},
    log_format::Field,
};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Clear, List, ListItem, ListState, Padding, Paragraph, Tabs, Wrap},
    Frame,
};
use unicode_segmentation::UnicodeSegmentation;

pub fn draw(frame: &mut Frame, app: &mut App) {
    app.images.begin_frame();
    app.type_buttons.clear();
    app.file_filter_buttons.clear();
    app.code_stats_button = None;
    app.stat_unit_button = None;
    app.branch_diff_button = None;
    app.visible_show_links.clear();
    app.visible_log_urls.clear();
    app.visible_log_forks.clear();
    app.visible_show_paths.clear();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(frame.area());
    let has_log = app.has_log_view();
    let selected = match app.mode {
        Mode::Log | Mode::Grep | Mode::RangeDiff | Mode::GithubFile => 0,
        Mode::Show => 1,
        Mode::Status => 1,
    };
    let header_style = Style::default().fg(Color::White).bg(dark_gray_background());
    let detail = if app.mode == Mode::Status
        || app
            .commits
            .get(app.selected)
            .is_some_and(|commit| commit.kind == crate::git::CommitKind::WorkingTree)
    {
        "Status"
    } else {
        "Show"
    };
    let file_view = app.file_view();
    let log_label = match app.history {
        History::Log => "Log",
        History::Reflog => "Reflog",
        History::Blame if file_view => "File",
        History::Blame => "Blame",
        History::Stash => "Stash",
        History::Branches => "Branches",
        History::Bisect => "Bisect",
        // These views have no tabs.
        History::RangeDiff | History::Grep | History::GithubSearch => "",
    };
    // File and Branches have no detail tab; branches open a separate Log.
    let labels: &[&str] = match (has_log, file_view || app.history == History::Branches) {
        (false, _) => &[],
        (true, true) => &[log_label],
        (true, false) => &[log_label, detail],
    };
    // Tabs pads each label with a space on either side and separates them
    // with a one-cell divider.
    let width = |label: &&str| label.len() as u16 + 2;
    let log_width = labels.first().map_or(0, width);
    let detail_width = labels.get(1).map_or(0, width);
    let tab_width: u16 = labels.iter().map(|label| width(label) + 1).sum();
    let tab_width = tab_width.min(chunks[0].width);
    let tabs = Tabs::new(labels.to_vec())
        .select(selected)
        .style(header_style)
        .highlight_style(
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
    frame.render_widget(Block::default().style(header_style), chunks[0]);
    let command = match &app.context {
        Title::Command(command) if command.is_empty() => " glog ".to_owned(),
        Title::Command(command) => format!(" glog {command} "),
        Title::Path(path) => format!(" {path} "),
    };
    let live = app.watch || app.mode == Mode::Status;
    let watch_width = if live {
        8.min(chunks[0].width.saturating_sub(tab_width))
    } else {
        0
    };
    // The footer is where the user was just typing. Leave it to prompts
    // and menu controls while an overlay is open.
    let activity_in_footer =
        app.loading_command() && !app.overlay_open() && app.keyboard_layout_hint.is_none();
    let header_activity = if activity_in_footer {
        ""
    } else {
        app.activity.text().unwrap_or("")
    };
    let activity_width = Span::raw(header_activity)
        .width()
        .min(chunks[0].width.saturating_sub(tab_width + watch_width) as usize)
        as u16;
    let reserved = tab_width + watch_width + activity_width;
    let command_width = Span::raw(&command)
        .width()
        .min(chunks[0].width.saturating_sub(reserved) as usize) as u16;
    let header = Layout::horizontal([
        Constraint::Length(command_width),
        Constraint::Length(tab_width),
        Constraint::Min(0),
        Constraint::Length(activity_width),
        Constraint::Length(watch_width),
    ])
    .split(chunks[0]);
    app.log_tab_start = header[1].x;
    app.log_tab_end = header[1].x.saturating_add(log_width).min(header[1].right());
    app.show_tab_start = header[1]
        .x
        .saturating_add(if has_log { log_width + 1 } else { 0 })
        .min(header[1].right());
    app.show_tab_end = app
        .show_tab_start
        .saturating_add(detail_width)
        .min(header[1].right());
    frame.render_widget(
        Paragraph::new(command).style(header_style.add_modifier(Modifier::BOLD)),
        header[0],
    );
    if has_log {
        frame.render_widget(tabs, header[1]);
    }
    frame.render_widget(
        Paragraph::new(header_activity).style(header_style.fg(Color::Yellow)),
        header[3],
    );
    if app.mode == Mode::Log && app.history == History::Log {
        draw_type_controls(frame, app, header[2]);
    } else if app.mode == Mode::Log && app.history == History::Branches {
        if let Some(remote) = app
            .selected_branch_for_diff()
            .ok()
            .and_then(|branch| branch.remote_name())
        {
            let label = format!(" r Range-diff with {remote} ");
            let width = Span::raw(&label).width().min(header[2].width as usize) as u16;
            if width > 0 {
                let rect = Rect::new(header[2].x, header[2].y, width, 1);
                frame.render_widget(
                    Paragraph::new(label).style(
                        header_style
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::UNDERLINED),
                    ),
                    rect,
                );
                app.branch_diff_button = Some(rect);
            }
        }
    } else if app.mode == Mode::Log && app.history == History::Bisect {
        if let Some(steps) = app
            .bisect_graph
            .as_ref()
            .and_then(|graph| graph.remaining_steps)
        {
            frame.render_widget(
                Paragraph::new(format!(
                    " ~{steps} step{} after this test",
                    if steps == 1 { "" } else { "s" }
                ))
                .style(header_style),
                header[2],
            );
        }
    } else if app.mode == Mode::Show {
        app.ensure_show_rows();
        let counts = app.file_filter_counts();
        if !counts.is_empty() {
            draw_file_filters(frame, app, header[2], counts);
        }
    }
    if live {
        frame.render_widget(
            Paragraph::new(" WATCH  ").style(
                header_style
                    .fg(Color::LightGreen)
                    .add_modifier(Modifier::BOLD),
            ),
            header[4],
        );
    }
    match app.mode {
        Mode::Status => {
            if let Some(view) = &mut app.status_view {
                view.draw_with_images(frame, chunks[1], &mut app.images, &app.keys);
            }
        }
        Mode::Grep | Mode::RangeDiff | Mode::GithubFile => {
            let current = app
                .search_match
                .filter(|(mode, _)| *mode == app.mode)
                .map(|(_, index)| index);
            let search = app.search.clone();
            if let Some(view) = &mut app.grep_view {
                view.clear_button = app.keys.button(Action::ClearFilters, "all");
            }
            if let Some(view) = app.pager_view() {
                view.draw(frame, chunks[1], search.as_ref(), current);
            }
        }
        Mode::Log => draw_log(frame, app, chunks[1]),
        Mode::Show => draw_show(frame, app, chunks[1]),
    }
    if let Some(input) = &app.command_input {
        let placeholder = if app.prompt_jumps_to_lines() {
            "line number, command such as grep TODO, file, or GitHub link · help lists commands"
        } else {
            "a command such as grep TODO, a file, or a GitHub link · help lists commands"
        };
        draw_input_prompt(frame, chunks[2], input, ":", placeholder);
        if let Some((completions, selected)) = app.prompt_completions() {
            draw_completions(
                frame,
                chunks[2],
                &app.prompt_usage(),
                &completions,
                selected,
            );
        }
        return;
    }
    if let Some(input) = &app.search_input {
        let prefix = match (app.search_input_reverse, app.search_input_regex) {
            (false, false) => "/",
            (true, false) => "?",
            (false, true) => "/[regex] ",
            (true, true) => "?[regex] ",
        };
        draw_input_prompt(frame, chunks[2], input, prefix, "Ctrl-R toggles regex");
        let error = app
            .search_input_regex
            .then(|| {
                crate::search::Query::compile(
                    input.value().to_owned(),
                    true,
                    crate::search::Case::Smart,
                )
                .err()
            })
            .flatten();
        if let Some(error) = error.filter(|_| chunks[2].y > frame.area().y) {
            let above = Rect {
                y: chunks[2].y - 1,
                ..chunks[2]
            };
            frame.render_widget(Clear, above);
            frame.render_widget(
                Paragraph::new(error).style(Style::default().fg(Color::Red)),
                above,
            );
        }
        return;
    }
    if let Some(activity) = app.activity.text().filter(|_| activity_in_footer) {
        frame.render_widget(
            Paragraph::new(activity).style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            chunks[2],
        );
        return;
    }
    let status_error = (app.mode == Mode::Status)
        .then(|| {
            app.notice
                .clone()
                .or_else(|| app.status_view.as_ref()?.error.clone())
                .or_else(|| app.status.clone())
        })
        .flatten();
    let busy = if app.mode == Mode::Status {
        status_error
    } else {
        app.message().map(str::to_owned)
    };
    let mut help = if app.show_link_menu.is_some() {
        hints(
            app,
            &[
                (MOVE, "choose"),
                (&[], "Enter open"),
                (&[Action::Cancel], "cancel"),
            ],
        )
    } else if app.item_menu.is_some() {
        hints(
            app,
            &[
                (MOVE, "choose"),
                (&[], "Enter or the listed key acts"),
                (&[Action::Cancel], "cancel"),
            ],
        )
    } else if app.view_menu.is_some() {
        hints(
            app,
            &[
                (MOVE, "choose"),
                (&[], "Enter switch"),
                (&[Action::Cancel], "cancel"),
            ],
        )
    } else if let Some(help) = &app.help {
        let closing: Hint = (&[Action::Cancel, Action::Help, Action::Quit], "close");
        match help {
            Help::Keys(keys) => match &keys.message {
                Some(message) => message.clone(),
                None if keys.details => hints(app, &[(MOVE, "other actions"), closing]),
                None => {
                    let free = |code| !key_help::is_bound(KeyEvent::from(code), app);
                    let mut line: Vec<Hint> = vec![(MOVE, "select")];
                    if free(KeyCode::Char('?')) {
                        line.push((&[], "? explain"));
                    }
                    line.push((&[], "←/→ key  Enter change"));
                    if free(KeyCode::Char('+')) {
                        line.push((&[], "+ add"));
                    }
                    match (free(KeyCode::Delete), free(KeyCode::Char('-'))) {
                        (true, true) => line.push((&[], "Del/- remove")),
                        (true, false) => line.push((&[], "Del remove")),
                        (false, true) => line.push((&[], "- remove")),
                        (false, false) => {}
                    }
                    if free(KeyCode::Backspace) {
                        line.push((&[], "Backspace default"));
                    }
                    line.extend([(PAGE, "page"), closing]);
                    hints(app, &line)
                }
            },
            Help::Command(_) => {
                let ends: Hint = (&[], "Home/End  wheel scroll");
                hints(app, &[(MOVE, "scroll"), (PAGE, "page"), ends, closing])
            }
        }
    } else if let Some(message) = busy {
        message
    } else {
        view_hints(app, has_log, file_view)
    };
    if let Some(hint) = app.keyboard_layout_hint {
        help = format!(
            "Unrecognized key ‘{}’ — check your keyboard layout",
            hint.letter
        );
    }
    frame.render_widget(
        Paragraph::new(help).style(Style::default().fg(Color::Gray)),
        chunks[2],
    );
    let focus = keys::focus(app);
    match &mut app.help {
        Some(Help::Keys(help)) => {
            let rows = app.keys.help_rows(focus.0, focus.1);
            draw_key_help(frame, &app.keys, rows, focus, help, &mut app.help_scroll);
        }
        Some(Help::Command(text)) => {
            let lines: Vec<_> = text.lines().map(Line::raw).collect();
            let width = help_width(frame, lines.iter().cloned(), 0);
            let height = wrapped_height(&lines, usize::from(width.saturating_sub(2)));
            let area = help_area(frame, width, height, &mut app.help_scroll);
            draw_help(frame, area, lines, height, &app.help_scroll);
        }
        None => {}
    }
    if let Some(menu) = &app.show_link_menu {
        let items: Vec<_> = menu
            .options
            .iter()
            .enumerate()
            .map(|(index, (label, _))| {
                let item = ListItem::new(Line::from(ansi::display_spans(vec![Span::raw(
                    label.clone(),
                )])));
                if menu.disabled(index) {
                    item.style(Style::default().fg(Color::DarkGray))
                } else {
                    item
                }
            })
            .collect();
        let width = items.iter().map(ListItem::width).max().unwrap_or(0) + 4;
        draw_choice_menu(frame, " Open link ", items, width.max(16), menu.selected);
    } else if let Some(menu) = &mut app.item_menu {
        draw_item_menu(frame, menu, &app.keys);
    } else if let Some(selected) = app.view_menu {
        draw_view_menu(frame, app, selected);
    }
    if app.keyboard_layout_hint.is_some_and(|hint| hint.flashing) {
        for cell in &mut frame.buffer_mut().content {
            cell.modifier.toggle(Modifier::REVERSED);
        }
    }
}

/// The placeholder shows while the input is empty.
fn draw_input_prompt(
    frame: &mut Frame,
    area: Rect,
    input: &tui_input::Input,
    prefix: &str,
    placeholder: &str,
) {
    if area.is_empty() {
        return;
    }
    let style = Style::default().fg(Color::Gray);
    let prefix_width = (prefix.len() as u16).min(area.width);
    frame.render_widget(
        Span::styled(prefix, style),
        Rect {
            width: prefix_width,
            ..area
        },
    );
    let field = Rect::new(area.x + prefix_width, area.y, area.width - prefix_width, 1);
    if field.is_empty() {
        return;
    }

    let width = usize::from(field.width);
    let value = input.value();
    if value.is_empty() && width > 1 {
        // Leave the cursor's cell blank so it does not cover the hint.
        frame.buffer_mut().set_stringn(
            field.x + 1,
            field.y,
            placeholder,
            width - 1,
            Style::default().fg(Color::DarkGray),
        );
    }
    let cursor_byte = value
        .char_indices()
        .nth(input.cursor())
        .map_or(value.len(), |(index, _)| index);
    // Ratatui measures each rendered grapheme separately. Measuring the
    // entire prefix can give a different width for ligatures such as لا.
    let graphemes = value
        .grapheme_indices(true)
        .filter(|(_, symbol)| !symbol.contains(char::is_control))
        .map(|(index, symbol)| (index, Span::raw(symbol).width()))
        .filter(|(_, width)| *width > 0);
    let mut remaining = graphemes.clone().peekable();
    let mut cursor = 0;
    while let Some((_, grapheme_width)) = remaining.next_if(|(index, _)| *index < cursor_byte) {
        cursor += grapheme_width;
    }
    let cursor_width = remaining.peek().map_or(1, |(_, width)| *width);
    let scroll = cursor.saturating_sub(width.saturating_sub(cursor_width));
    let mut left = 0;
    let mut start = value.len();
    // Scroll whole graphemes so the viewport never starts inside a wide glyph.
    for (index, width) in graphemes {
        if left >= scroll {
            start = index;
            break;
        }
        left += width;
    }
    frame
        .buffer_mut()
        .set_stringn(field.x, field.y, &value[start..], width, style);
    let cursor = cursor.saturating_sub(left).min(width - 1) as u16;
    frame.set_cursor_position((field.x + cursor, field.y));
}

/// Show the command's usage and completions just above the colon prompt.
fn draw_completions(
    frame: &mut Frame,
    prompt: Rect,
    usage: &[&str],
    completions: &[crate::help::Completion],
    selected: Option<usize>,
) {
    let screen = frame.area();
    let labels = completions
        .iter()
        .map(|completion| Span::raw(completion.label.as_ref()).width())
        .max()
        .unwrap_or(0);
    let summaries = completions
        .iter()
        .map(|completion| Span::raw(completion.summary.as_ref()).width())
        .max()
        .unwrap_or(0);
    // The highlight symbol, the gap between columns, and a margin; usage
    // lines align with the labels.
    let content = usage
        .iter()
        .map(|line| Span::raw(*line).width() + 3)
        .chain((!completions.is_empty()).then_some(labels + summaries + 5))
        .max();
    let Some(content) = content else {
        return;
    };
    let width = (content + 2).min(usize::from(prompt.width)) as u16;
    let above = usize::from(prompt.y - screen.y);
    // Enough for every command, leaving the view visible on tall screens.
    let rows = completions.len().min(crate::help::COMMANDS.len());
    let height = (usage.len() + rows + 2).min(above) as u16;
    if height < 3 || width < 8 {
        return;
    }
    let area = Rect::new(prompt.x, prompt.y - height, width, height);
    let title = if completions.is_empty() {
        " Usage "
    } else {
        " Tab completes "
    };
    let block = Block::bordered()
        .title(title)
        .style(Style::default().fg(Color::White).bg(Color::Black));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    let usage_rows = (usage.len() as u16).min(inner.height);
    frame.render_widget(
        Paragraph::new(
            usage
                .iter()
                .map(|line| {
                    Line::from(format!("  {line}")).style(Style::default().fg(Color::Yellow))
                })
                .collect::<Vec<_>>(),
        ),
        Rect {
            height: usage_rows,
            ..inner
        },
    );
    let items: Vec<_> = completions
        .iter()
        .map(|completion| {
            let label = Span::raw(completion.label.as_ref());
            // Padding counts columns, which differ from characters in wide scripts.
            let gap = " ".repeat(labels - label.width() + 2);
            ListItem::new(Line::from(vec![
                label,
                Span::raw(gap),
                Span::styled(
                    completion.summary.as_ref(),
                    Style::default().fg(Color::Gray),
                ),
            ]))
        })
        .collect();
    frame.render_stateful_widget(
        List::new(items)
            .highlight_style(Style::default().fg(Color::Black).bg(Color::Cyan))
            .highlight_symbol("› ")
            .highlight_spacing(ratatui::widgets::HighlightSpacing::Always),
        Rect {
            y: inner.y + usage_rows,
            height: inner.height - usage_rows,
            ..inner
        },
        &mut ListState::default().with_selected(selected),
    );
}

fn draw_view_menu(frame: &mut Frame, app: &App, selected: usize) {
    // Borders, the highlight symbol, and the active view's mark.
    const CHROME: usize = 6;
    let options = app.views.options();
    let trails: Vec<_> = options.iter().map(|view| app.view_trail(*view)).collect();
    let width = trails
        .iter()
        .map(|trail| Span::raw(trail.join(TRAIL_SEPARATOR)).width() + CHROME)
        .fold(32, usize::max)
        .min(usize::from(frame.area().width));
    let items = options.iter().zip(&trails).map(|(view, trail)| {
        ListItem::new(Line::from(format!(
            "{} {}",
            fit_trail(trail, width.saturating_sub(CHROME)),
            if *view == app.views.active() {
                "•"
            } else {
                ""
            }
        )))
    });
    draw_choice_menu(frame, " Views ", items.collect(), width, selected);
}

const TRAIL_SEPARATOR: &str = " › ";

/// Shorten a trail from the middle, keeping where it starts and ends.
fn fit_trail(trail: &[&str], width: usize) -> String {
    let full = trail.join(TRAIL_SEPARATOR);
    let ([start, middle @ .., _], Some(end)) = (trail, trail.get(1..).and_then(<[_]>::last)) else {
        return crate::log_format::truncate(&full, width);
    };
    if Span::raw(&full).width() <= width {
        return full;
    }
    let end = if middle.is_empty() {
        format!("{TRAIL_SEPARATOR}{end}")
    } else {
        format!("{TRAIL_SEPARATOR}…{TRAIL_SEPARATOR}{end}")
    };
    let start_width = width.saturating_sub(Span::raw(&end).width());
    let shortened = format!("{}{end}", crate::log_format::truncate(start, start_width));
    crate::log_format::truncate(&shortened, width)
}

fn draw_item_menu(frame: &mut Frame, menu: &mut crate::item_actions::Menu, keys: &Keymap) {
    // Borders, the highlight symbol, and a trailing space.
    const CHROME: usize = 5;
    let label_width = menu
        .entries
        .iter()
        .map(|entry| Span::raw(&entry.label).width())
        .max()
        .unwrap_or(0);
    let items: Vec<_> = menu
        .entries
        .iter()
        .map(|entry| {
            let label = &entry.label;
            let padding = label_width - Span::raw(label).width() + 2;
            let key = entry.action().map(|item| keys.hint(&[item.action]));
            let key = format!("{:>5}", key.unwrap_or_default());
            ListItem::new(Line::from(vec![
                Span::raw(label.clone()),
                Span::raw(" ".repeat(padding)),
                Span::styled(key, Style::default().add_modifier(Modifier::DIM)),
            ]))
        })
        .collect();
    let content = items.iter().map(ListItem::width).max().unwrap_or(0) + CHROME;
    let title = Span::raw(menu.title()).width() + 4;
    let width = content.max(title).min(usize::from(frame.area().width));
    // The end of a path says more than its start.
    let title = truncate_start(menu.title(), width.saturating_sub(4));
    let drawn = draw_choice_menu_at(
        frame,
        &format!(" {title} "),
        items,
        width,
        menu.selected,
        menu.anchor,
    );
    menu.drawn = Some(drawn);
}

fn truncate_start(text: &str, width: usize) -> String {
    if Span::raw(text).width() <= width {
        return text.to_owned();
    }
    let kept = text
        .char_indices()
        .map(|(index, _)| &text[index..])
        .find(|rest| Span::raw(*rest).width() < width)
        .unwrap_or_default();
    format!("…{kept}")
}

fn draw_choice_menu(
    frame: &mut Frame,
    title: &str,
    items: Vec<ListItem<'_>>,
    width: usize,
    selected: usize,
) {
    draw_choice_menu_at(frame, title, items, width, selected, None);
}

/// Draw a menu beside `anchor`, or centered. Returns where its items are and
/// the first one shown.
fn draw_choice_menu_at(
    frame: &mut Frame,
    title: &str,
    items: Vec<ListItem<'_>>,
    width: usize,
    selected: usize,
    anchor: Option<ratatui::layout::Position>,
) -> (Rect, usize) {
    let screen = frame.area();
    let width = usize::from(screen.width).min(width) as u16;
    let height = usize::from(screen.height).min(items.len() + 2) as u16;
    let (left, top) = (screen.width - width, screen.height - height);
    let (x, y) = match anchor {
        Some(anchor) => (anchor.x.min(left), (anchor.y + 1).min(top)),
        None => (left / 2, top / 2),
    };
    let area = Rect::new(screen.x + x, screen.y + y, width, height);
    let block = Block::bordered().title(title);
    let inner = block.inner(area);
    let mut state = ListState::default().with_selected(Some(selected));
    frame.render_widget(Clear, area);
    frame.render_stateful_widget(
        List::new(items)
            .block(block)
            .style(Style::default().fg(Color::White).bg(Color::Black))
            .highlight_style(Style::default().fg(Color::Black).bg(Color::Cyan))
            .highlight_symbol("› "),
        area,
        &mut state,
    );
    (inner, state.offset())
}

/// What a fold hides, with the key for its next step if `hint`.
fn fold_label(app: &App, index: usize, hint: bool) -> String {
    let mut label = app.log_folds.label(index);
    if let Some(next) = app.log_folds.next_fold(index).filter(|_| hint) {
        let key = app.keys.hint(&[Action::Fold]);
        if !key.is_empty() {
            label.push_str(&format!(" · {key}: {next}"));
        }
    }
    label
}

/// Actions and what to say of their keys, or without actions, the hint itself.
type Hint = (&'static [Action], &'static str);

const MOVE: &[Action] = &[Action::Up, Action::Down];
const PAGE: &[Action] = &[Action::PageDown, Action::PageUp];
const SIDEWAYS: &[Action] = &[Action::Left, Action::Right];
const ENTRIES: &[Action] = &[Action::PreviousEntry, Action::NextEntry];
const FILES: &[Action] = &[Action::PreviousFile, Action::NextFile];
const AUTHOR: Hint = (&[Action::Toggle(Field::Author)], "author");
const DATE: Hint = (&[Action::Toggle(Field::Date)], "date");
const HASH: Hint = (&[Action::Toggle(Field::Hash)], "hash");
const SEARCH: Hint = (&[Action::Search, Action::SearchBackward], "search");
const LINE_NUMBER: Hint = (&[Action::Command], "line number");
const ACTIONS: Hint = (&[Action::Menu], "actions");
const CLEAR_FILTERS: Hint = (&[Action::ClearFilters], "reset");

fn hints(app: &App, hints: &[Hint]) -> String {
    hints
        .iter()
        .filter_map(|&(actions, text)| {
            if actions.is_empty() {
                return Some(text.to_owned());
            }
            // Actions can be left without keys.
            let keys = app.keys.hint(actions);
            (!keys.is_empty()).then(|| format!("{keys} {text}").trim_end().to_owned())
        })
        .collect::<Vec<_>>()
        .join("  ")
}

/// The keys to remember in the current view, most important first, as narrow
/// terminals cut the line short. The help screen lists every key.
fn view_hints(app: &App, has_log: bool, file_view: bool) -> String {
    let mut line: Vec<Hint> = vec![
        (&[Action::ViewMenu], "views"),
        (&[Action::Help], "help"),
        (&[Action::Quit], "quit"),
    ];
    const BOTH: Hint = (&[Action::Cancel, Action::Back], "back");
    const ESCAPE: Hint = (&[Action::Cancel], "back");
    if app.mode == Mode::Show && app.has_log_view() && !app.has_show_reference_back() {
        line.push(ESCAPE);
        if app.has_reference_back() {
            line.push((&[Action::Back], "return"));
        }
    } else if app.mode == Mode::Status && app.has_reference_back() {
        line.push(if app.status_escape_goes_back() {
            BOTH
        } else {
            (&[Action::Back], "back")
        });
    } else if app.has_reference_back() || (app.history == History::Blame && app.has_blame_back()) {
        line.push(BOTH);
    } else if app.views.in_command() && app.mode != Mode::Status {
        line.push(ESCAPE);
    }
    line.push((&[Action::Command], "command"));
    if app.mode == Mode::Show
        && app
            .show_rows
            .get(app.show_cursor)
            .is_some_and(|row| row.message_entry(&app.show_links).is_some())
    {
        line.push((&[Action::Open], "open link"));
    }
    match app.mode {
        Mode::Status => {
            line.extend_from_slice(&[
                (MOVE, ""),
                ACTIONS,
                (&[Action::Edit], "edit"),
                (&[Action::Open], "show/fold"),
                (&[Action::Summary], "summary"),
                (&[Action::StatUnit], "stats unit"),
                (&[Action::CodeStats], "code stats"),
                (ENTRIES, "commit"),
            ]);
            if app.status_view.as_ref().is_some_and(|view| view.can_pan()) {
                line.push((SIDEWAYS, "pan"));
            }
            line.push(if app.status_escape_goes_back() {
                (&[Action::Switch], "Log")
            } else {
                (&[Action::Switch, Action::Cancel], "Log")
            });
            line.push((&[Action::Redraw], "redraw"));
            line.push((&[], "· WATCH"));
        }
        Mode::GithubFile => {
            line.extend_from_slice(&[(MOVE, ""), (&[Action::Edit], "GitHub"), LINE_NUMBER, SEARCH])
        }
        Mode::Grep if app.history == History::GithubSearch => line.extend_from_slice(&[
            (SIDEWAYS, "path/pan"),
            (&[Action::Open], "file/fold"),
            (&[Action::Edit], "GitHub"),
            (&[Action::Fold], "fold"),
            (&[Action::FoldAll], "fold all"),
            (&[Action::Hide], "hide extension"),
            CLEAR_FILTERS,
            SEARCH,
        ]),
        Mode::Grep if app.is_file_list() => line.extend_from_slice(&[
            (SIDEWAYS, "pan"),
            (&[Action::Open], "open/fold"),
            ACTIONS,
            (&[Action::Blame], "blame"),
            (&[Action::FileHistory], "history"),
            (&[Action::Edit], "edit"),
            (&[Action::Fold], "fold"),
            SEARCH,
        ]),
        Mode::Grep => line.extend_from_slice(&[
            (SIDEWAYS, "path/pan"),
            (&[Action::Open], "open/fold"),
            ACTIONS,
            (&[Action::Blame], "blame"),
            (&[Action::Fold], "fold"),
            (&[Action::FoldAll], "fold all"),
            (&[Action::Hide], "hide extension"),
            CLEAR_FILTERS,
            SEARCH,
        ]),
        Mode::RangeDiff => line.extend_from_slice(&[
            (MOVE, ""),
            (ENTRIES, "commit"),
            (&[Action::Open], "or click show"),
            ACTIONS,
            (&[Action::Fold], "fold"),
            (&[Action::FoldAll], "fold all"),
            SEARCH,
        ]),
        Mode::Log | Mode::Show if app.history == History::Branches => {
            line.extend_from_slice(&[(MOVE, ""), (&[Action::Open], "or click branch log")]);
            if app.selected_branch_for_diff().is_ok() {
                line.push((&[Action::RemoteDiff], "remote range-diff"));
            }
            line.extend_from_slice(&[ACTIONS, (&[Action::Edit], "PR"), DATE, SEARCH]);
        }
        Mode::Log => {
            line.push((
                MOVE,
                if app.history == History::Bisect {
                    "select"
                } else {
                    ""
                },
            ));
            match app.history {
                History::Bisect => line.extend_from_slice(&[
                    (SIDEWAYS, "gap"),
                    (ENTRIES, "commit"),
                    (&[Action::Open], "show/expand"),
                    (&[Action::Fold], "expand/fold"),
                ]),
                History::Reflog => line.extend_from_slice(&[
                    (ENTRIES, "entry"),
                    (&[Action::Open], "show"),
                    (&[Action::Fold], "fold"),
                ]),
                History::Stash => line.extend_from_slice(&[
                    (ENTRIES, "stash"),
                    (&[Action::Open], "show"),
                    AUTHOR,
                    DATE,
                ]),
                History::Blame => {
                    line.extend_from_slice(&[
                        (SIDEWAYS, "pan"),
                        (&[Action::Wrap], "wrap"),
                        (&[Action::LineNumbers], "numbers"),
                        LINE_NUMBER,
                    ]);
                    if file_view {
                        line.extend_from_slice(&[ACTIONS, (&[Action::BlameColumns], "blame")]);
                    } else {
                        line.extend_from_slice(&[
                            (ENTRIES, "chunk"),
                            (&[Action::Open], "show"),
                            ACTIONS,
                            (&[Action::BlameParent], "blame parent"),
                        ]);
                    }
                    line.extend_from_slice(&[AUTHOR, DATE, HASH]);
                }
                // Keep the hint short by omitting the hash and subject toggles.
                _ => line.extend_from_slice(&[
                    (ENTRIES, "commit"),
                    (&[Action::Open], "show"),
                    ACTIONS,
                    (&[Action::Hide], "hide type"),
                    (&[Action::Fold], "fold merge"),
                    (&[Action::FoldAll], "fold all"),
                    AUTHOR,
                    DATE,
                    (&[Action::Toggle(Field::Refs)], "refs"),
                ]),
            }
            line.push(SEARCH);
        }
        Mode::Show => {
            line.push((MOVE, ""));
            let stash = app.history == History::Stash;
            if has_log {
                line.push((ENTRIES, if stash { "stash" } else { "commit" }));
            }
            line.extend_from_slice(&[
                (SIDEWAYS, "pan"),
                (&[Action::Wrap], "wrap"),
                (FILES, "file"),
                ACTIONS,
                (&[Action::Blame], "blame"),
                (&[Action::Edit], "edit"),
                (&[Action::Open, Action::Fold], "fold"),
                (&[Action::Hide], "hide type"),
                CLEAR_FILTERS,
                (&[Action::Summary], "summary"),
            ]);
            if stash && has_log {
                line.push((&[Action::Switch], "Stash"));
            }
            line.push(SEARCH);
        }
    }
    hints(app, &line)
}

/// The help shown over the current view.
pub enum Help {
    /// Boxed as it is much larger than the other variant.
    Keys(Box<KeyHelp>),
    /// Command-line help requested from the colon prompt.
    Command(String),
}

#[derive(Default)]
pub struct HelpScroll {
    offset: usize,
    maximum: usize,
    height: usize,
}

impl HelpScroll {
    pub fn move_by(&mut self, delta: isize) {
        self.offset = self.offset.saturating_add_signed(delta).min(self.maximum);
    }

    pub fn page(&mut self, delta: isize) {
        self.move_by(delta * self.height.max(1) as isize);
    }

    pub fn top(&mut self) {
        self.offset = 0;
    }

    pub fn bottom(&mut self) {
        self.offset = self.maximum;
    }

    /// The lines in view.
    pub fn window(&self) -> std::ops::Range<usize> {
        self.offset..self.offset + self.height
    }

    /// Scroll as little as needed to show the lines, or at least the first.
    pub fn reveal(&mut self, lines: std::ops::Range<usize>) {
        self.offset = self
            .offset
            .max(lines.end.saturating_sub(self.height))
            .min(lines.start);
    }

    fn viewport(&mut self, lines: usize, height: usize) {
        self.height = height;
        self.maximum = lines.saturating_sub(height);
        self.offset = self.offset.min(self.maximum);
    }
}

fn draw_key_help(
    frame: &mut Frame,
    keys: &Keymap,
    mut rows: Vec<HelpRow>,
    focus: (HelpView, HelpPane),
    help: &mut KeyHelp,
    scroll: &mut HelpScroll,
) {
    // Leave room for what the cursor adds, so that moving it shifts nothing.
    let column = rows.iter().map(cell_width).max().unwrap_or(0) + 6;
    let count = help.arrange(&mut rows).unwrap_or(1);
    let unwrapped = rows
        .iter()
        .flat_map(|row| help_lines(row, column, usize::MAX));
    // Every row leaves room for the mark that follows the selected one.
    const MARK: &str = "  ?";
    let width = help_width(frame, unwrapped, MARK.len());
    let inner = usize::from(width.saturating_sub(2));
    let text_width = inner.saturating_sub(MARK.len());
    let mut lines: Vec<_> = rows
        .iter()
        .map(|row| help_lines(row, column, text_width))
        .collect();
    let heights: Vec<_> = lines
        .iter()
        .map(|lines| wrapped_height(lines, inner))
        .collect();
    let area = help_area(frame, width, heights.iter().sum(), scroll);
    let cursor = help.follow(&rows, count, &heights, scroll);
    if let Some(cursor) = cursor {
        if let Some(choices) = help.choices(keys) {
            rows[cursor].cell = Some(choices);
            lines[cursor] = help_lines(&rows[cursor], column, text_width);
        }
        // Remind that the action can be explained.
        if let Some(line) = lines[cursor].last_mut().filter(|_| help.idle()) {
            if line.width() + MARK.len() <= inner {
                line.push_span(Span::styled(MARK, Style::default().fg(Color::Gray)));
            }
        }
        for (index, row) in lines[cursor..cursor + count].iter_mut().enumerate() {
            // Tie the other actions of a change to the selected one.
            if index > 0 {
                row[0].spans[0] = Span::raw("↳ ");
            }
            for line in row {
                line.style = Style::default().fg(Color::White).bg(dark_gray_background());
                let blank = inner.saturating_sub(line.width());
                line.push_span(" ".repeat(blank));
            }
        }
    }
    draw_help(frame, area, lines.concat(), heights.iter().sum(), scroll);
    if let Some(cursor) = cursor.filter(|_| help.details) {
        let above = heights[..cursor].iter().sum::<usize>();
        let row = Rect {
            y: area.y + 1 + above.saturating_sub(scroll.offset) as u16,
            height: heights[cursor] as u16,
            ..area
        };
        draw_details(frame, &rows[cursor], focus, row, area);
    }
}

/// Explain an action in a window below its row of the help, or above it,
/// whichever stays within the help's borders. When neither does, it takes
/// the side with more room, as far as the screen allows.
fn draw_details(
    frame: &mut Frame,
    row: &HelpRow,
    (view, pane): (HelpView, HelpPane),
    row_area: Rect,
    help_area: Rect,
) {
    let Some(action) = row.action else {
        return;
    };
    let screen = frame.area();
    let text = keys::details(action, view, pane);
    let width = row_area.width.saturating_sub(6).min(66);
    if width < 10 {
        return;
    }
    let paragraph = Paragraph::new(text).wrap(Wrap { trim: true });
    // Borders, and a blank column beside each.
    let height = paragraph.line_count(width - 4) as u16 + 2;
    let room_above = row_area.y.saturating_sub(help_area.y + 1);
    let room_below = (help_area.bottom().saturating_sub(1)).saturating_sub(row_area.bottom());
    let below = height <= room_below || (height > room_above && room_below >= room_above);
    let y = if below {
        row_area
            .bottom()
            .min(screen.bottom().saturating_sub(height))
    } else {
        row_area.y.saturating_sub(height)
    };
    let area =
        Rect::new(row_area.x + (row_area.width - width) / 2, y, width, height).intersection(screen);
    frame.render_widget(Clear, area);
    frame.render_widget(
        paragraph.block(
            Block::bordered()
                .border_style(Style::default().fg(Color::Cyan))
                .title(format!(" {} ", row.text))
                .padding(Padding::horizontal(1)),
        ),
        area,
    );
}

fn cell_width(row: &HelpRow) -> usize {
    let parts = row.cell.iter().flatten();
    parts.map(|part| Span::raw(&part.text).width()).sum()
}

/// A row's text, starting at the given column after its keys, and wrapped to
/// continue there.
fn help_lines(row: &HelpRow, column: usize, width: usize) -> Vec<Line<'static>> {
    let Some(cell) = &row.cell else {
        let text = row.text.trim_start();
        let indent = row.text.len() - text.len();
        let mut lines = hang(vec![Span::raw(" ".repeat(indent))], text, indent, width);
        if row.heading {
            for line in &mut lines {
                line.style = Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
            }
        }
        return lines;
    };
    let mut spans = vec![Span::raw("  ")];
    for part in cell {
        let color = match part.mark {
            Mark::None => {
                spans.push(Span::raw(part.text.clone()));
                continue;
            }
            Mark::Cursor => Color::Cyan,
            Mark::Choice => Color::Gray,
            Mark::Done => Color::Yellow,
        };
        // Fonts can draw arrows past their cell, where the next one's
        // background would cut them off.
        let room = if part.text.ends_with(['←', '→']) {
            " "
        } else {
            ""
        };
        spans.push(Span::styled(
            format!("{}{room}", part.text),
            Style::default().fg(Color::Black).bg(color),
        ));
    }
    let used: usize = spans.iter().map(Span::width).sum();
    spans.push(Span::raw(" ".repeat(column.saturating_sub(used).max(2))));
    hang(spans, row.text, column, width)
}

/// Break text following `start` between words, indenting its later lines.
fn hang(
    start: Vec<Span<'static>>,
    text: &'static str,
    indent: usize,
    width: usize,
) -> Vec<Line<'static>> {
    let used: usize = start.iter().map(Span::width).sum();
    let mut lines = vec![Line::from(start)];
    // Too narrow a column would be harder to read than no indentation.
    if width.saturating_sub(used.max(indent)) < 16 {
        lines[0].push_span(text);
        return lines;
    }
    let mut used = used;
    let mut line = String::new();
    for word in text.split_inclusive(' ') {
        let word_width = Span::raw(word.trim_end()).width();
        if !line.is_empty() && used + Span::raw(&line).width() + word_width > width {
            let full = std::mem::take(&mut line);
            if let Some(last) = lines.last_mut() {
                last.push_span(full.trim_end().to_owned());
            }
            lines.push(Line::raw(" ".repeat(indent)));
            used = indent;
        }
        line.push_str(word);
    }
    if let Some(last) = lines.last_mut() {
        last.push_span(line);
    }
    lines
}

/// The width of a window that fits the lines, with a margin beside them, as
/// far as the screen allows.
fn help_width<'a>(frame: &Frame, lines: impl Iterator<Item = Line<'a>>, margin: usize) -> u16 {
    let screen = frame.area();
    let desired_width = lines.map(|line| line.width()).max().unwrap_or(0) + margin + 2;
    desired_width.min(usize::from(
        screen
            .width
            .saturating_sub(if screen.width >= 20 { 4 } else { 0 }),
    )) as u16
}

/// How many lines the given ones wrap to.
fn wrapped_height(lines: &[Line], width: usize) -> usize {
    if width == 0 {
        return 0;
    }
    Paragraph::new(lines.to_vec())
        .wrap(Wrap { trim: false })
        .line_count(width as u16)
}

/// Where to draw help with the given number of lines.
fn help_area(frame: &Frame, width: u16, lines: usize, scroll: &mut HelpScroll) -> Rect {
    let screen = frame.area();
    let height = (lines.saturating_add(2)).min(usize::from(
        screen
            .height
            .saturating_sub(if screen.height >= 6 { 2 } else { 0 }),
    )) as u16;
    scroll.viewport(lines, usize::from(height.saturating_sub(2)));
    Rect::new(
        screen.x + screen.width.saturating_sub(width) / 2,
        screen.y + screen.height.saturating_sub(height) / 2,
        width,
        height,
    )
}

fn draw_help(frame: &mut Frame, area: Rect, text: Vec<Line>, lines: usize, scroll: &HelpScroll) {
    let title = if scroll.maximum > 0 {
        format!(
            " Help {}–{}/{} ",
            scroll.offset + 1,
            (scroll.offset + scroll.height).min(lines),
            lines
        )
    } else {
        " Help ".to_owned()
    };
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .scroll((scroll.offset.min(u16::MAX as usize) as u16, 0))
            .block(Block::bordered().title(title)),
        area,
    );
}

fn draw_type_controls(frame: &mut Frame, app: &mut App, area: Rect) {
    let mut items = Vec::new();
    if !app.log_folds.hidden_types.is_empty() || app.log_folds.hide_merges {
        let count = app.log_folds.hidden_count();
        items.push((
            format!(
                "Hiding {count} commit{} · ",
                if count == 1 { "" } else { "s" }
            ),
            LogAction::Reset,
            false,
        ));
        items.push((
            app.keys.button(Action::ClearFilters, "show all"),
            LogAction::Reset,
            true,
        ));
        for kind in &app.log_folds.hidden_types {
            items.push((format!("[{kind} ×] "), LogAction::Type(kind.clone()), true));
        }
    }
    if let Some(kind) = app.selected_hideable_type() {
        items.push((
            app.keys.button(Action::Hide, &format!("hide {kind}")),
            LogAction::Type(kind.into_owned()),
            true,
        ));
    }
    if app.log_folds.hide_merges
        || app.commits.get(app.selected).is_some_and(|commit| {
            app.log_folds.visible(app.selected)
                && commit.kind == crate::git::CommitKind::Revision
                && commit.parents.len() > 1
        })
    {
        items.push((
            app.keys.button(
                Action::Merges,
                if app.log_folds.hide_merges {
                    "show merges"
                } else {
                    "hide merges"
                },
            ),
            LogAction::Merges,
            true,
        ));
    }
    if area.is_empty() {
        return;
    }
    let mut x = area.x;
    for (label, kind, clickable) in items {
        let width = (Line::from(label.as_str()).width() as u16).min(area.right() - x);
        if width == 0 {
            break;
        }
        let rect = Rect::new(x, area.y, width, 1);
        frame.render_widget(
            Paragraph::new(label).style(Style::default().bg(dark_gray_background()).fg(
                if clickable {
                    Color::LightBlue
                } else {
                    Color::Yellow
                },
            )),
            rect,
        );
        if clickable {
            app.type_buttons.push((rect, kind));
        }
        x += width;
    }
}

/// Bisect ranges are display-only graph vertices, selectable like commit rows.
fn draw_bisect_log(frame: &mut Frame, app: &mut App, area: Rect) {
    use crate::bisect::Target;
    app.log_row_origin = area.y;
    app.visible_log_rows.clear();
    app.visible_log_links.clear();
    app.visible_bisect_gaps.clear();
    let date_column = app.log_date_column();
    let focus = app.focused_bisect_gap();
    let display = &app.bisect_graph.as_ref().expect("bisect graph").display;
    let selected = display.selected(app.selected, focus.as_ref());
    let start: usize = (0..selected).map(|index| display.height(index)).sum();
    let cursor = start
        + display
            .rows
            .get(selected)
            .map_or(0, |_| display.height(selected).saturating_sub(1));
    let height = usize::from(area.height);
    if std::mem::take(&mut app.center_selection) {
        app.log_offset = cursor.saturating_sub(height / 2);
    } else if cursor < app.log_offset {
        app.log_offset = start;
    } else if cursor >= app.log_offset + height.max(1) {
        app.log_offset = cursor + 1 - height.max(1);
    }
    // Measure only visible graph blocks, as in Log, retaining lazy lane drawing.
    let mut visible = Vec::new();
    let mut physical = 0;
    'rows: for index in 0..display.rows.len() {
        let rows = display.height(index);
        if physical + rows <= app.log_offset {
            physical += rows;
            continue;
        }
        for part in 0..rows {
            if physical >= app.log_offset {
                if visible.len() >= height {
                    break 'rows;
                }
                visible.push((index, part));
            }
            physical += 1;
        }
    }
    let graph_width = visible
        .iter()
        .map(|&(index, part)| ansi::parse_line(&display.graph(index)[part]).width())
        .max()
        .unwrap_or(0);
    let commits: Vec<_> = visible
        .iter()
        .filter_map(|&(index, part)| {
            if !display.node_part(index, part) {
                return None;
            }
            match display.rows[index].target {
                Target::Commit(source) => Some(&app.commits[source]),
                _ => None,
            }
        })
        .collect();
    let hash = commits
        .iter()
        .map(|commit| Span::raw(&commit.short_hash).width())
        .max()
        .unwrap_or(0);
    let columns = date_column.map(|date| {
        date.columns(
            hash,
            crate::log_format::author_column(commits.iter().copied()),
        )
        .with_bisect(crate::bisect::Columns::measure(&app.commits))
    });
    let mut lines = Vec::new();
    for (index, part) in visible {
        let row = &display.rows[index];
        let mut line = ansi::parse_line(&display.graph(index)[part]);
        let last = display.node_part(index, part);
        let mut commit = None;
        if last {
            line.spans.push(Span::raw(
                " ".repeat(graph_width.saturating_sub(line.width())),
            ));
            match &row.target {
                Target::Commit(source) => {
                    let metadata = app.log_format.row_with_fixup(
                        &app.commits[*source],
                        columns.as_ref(),
                        Style::default(),
                        None,
                        false,
                    );
                    let offset = line.spans.iter().map(|span| span.content.len()).sum();
                    line.spans.extend(metadata.spans);
                    if let Some(query) = &app.search {
                        line = metadata.stand_ins.shifted(offset).highlight(
                            line,
                            query,
                            app.search_match == Some((Mode::Log, *source)),
                        );
                    }
                    commit = Some(*source);
                }
                Target::Gap { source, control } => {
                    line.spans.push(Span::styled(
                        control.label(),
                        Style::default().fg(Color::Yellow),
                    ));
                    app.visible_bisect_gaps.push((
                        Rect::new(area.x, area.y + lines.len() as u16, area.width, 1),
                        *source,
                        control.edge.clone(),
                    ));
                }
            }
            if index == selected {
                line.style = Style::default()
                    .bg(dark_gray_background())
                    .add_modifier(Modifier::BOLD);
            }
        }
        lines.push(line);
        app.visible_log_rows.push(commit);
    }
    frame.render_widget(Paragraph::new(Text::from(lines)), area);
}

#[derive(Default)]
pub(crate) struct BlameWrap {
    pub enabled: bool,
    pub cursor: (usize, usize),
    pub reveal_search: bool,
    top: (usize, usize),
    width: u16,
    pub height: usize,
}

impl BlameWrap {
    /// The first source line whose gutter is visible names its chunk's commit.
    fn first_gutter(&self) -> usize {
        self.top.0 + usize::from(self.top.1 > 0)
    }

    pub(crate) fn toggle(&mut self) {
        self.enabled = !self.enabled;
        self.forget_position();
    }

    /// Positions refer to the current lines, so drop them when those change.
    pub(crate) fn forget_position(&mut self) {
        self.cursor = Default::default();
        self.top = Default::default();
    }
}

fn blame_line(app: &App, index: usize, first_visible: bool) -> (Line<'static>, usize) {
    let commit = &app.commits[index];
    let blame = commit.blame().expect("Blame history contains file lines");
    let (mut spans, stand_ins) = crate::blame::gutter(
        commit,
        blame,
        blame.starts_chunk || first_visible,
        &app.log_format,
        !app.hide_blame_line_numbers,
    );
    let gutter_len = spans.iter().map(|span| span.content.len()).sum();
    spans.extend(blame.text(&app.log_format));
    let mut line = Line::from(spans);
    if let Some(query) = &app.search {
        let current = app.search_match == Some((Mode::Log, index));
        line = stand_ins.highlight(line, query, current);
    }
    (line, gutter_len)
}

fn blame_height(app: &App, index: usize) -> usize {
    paragraph(wrapped_blame_line(app, index), true, 0, 0)
        .line_count(app.blame_wrap.width)
        .max(1)
}

fn wrapped_blame_line(app: &App, index: usize) -> Line<'static> {
    blame_line(app, index, index == app.blame_wrap.first_gutter()).0
}

/// Move in screen rows while retaining the source line that owns each row.
fn step_blame(app: &App, mut at: (usize, usize), delta: isize) -> (usize, usize) {
    let mut remaining = delta.unsigned_abs();
    if delta < 0 {
        while remaining > at.1 && at.0 > 0 {
            remaining -= at.1 + 1;
            at.0 -= 1;
            at.1 = blame_height(app, at.0) - 1;
        }
        at.1 = at.1.saturating_sub(remaining);
    } else {
        let mut height = blame_height(app, at.0);
        while remaining >= height - at.1 && at.0 + 1 < app.commits.len() {
            remaining -= height - at.1;
            at = (at.0 + 1, 0);
            height = blame_height(app, at.0);
        }
        at.1 = (at.1 + remaining).min(height - 1);
    }
    at
}

fn blame_cursor(app: &App) -> (usize, usize) {
    let (index, continuation) = app.blame_wrap.cursor;
    let continuation = if index == app.selected {
        continuation.min(blame_height(app, index) - 1)
    } else {
        0
    };
    (app.selected, continuation)
}

pub(crate) fn move_wrapped_blame(app: &mut App, delta: isize) {
    app.blame_wrap.cursor = step_blame(app, blame_cursor(app), delta);
    app.selected = app.blame_wrap.cursor.0;
    app.blame_wrap.reveal_search = false;
}

pub(crate) fn focus_wrapped_blame(app: &mut App, row: usize, index: usize) -> bool {
    // Use the rendered rows: showing attribution can change where text wraps.
    let continuation = app.visible_log_rows[..row]
        .iter()
        .rev()
        .take_while(|&&visible| visible == Some(index))
        .count();
    let (top_index, skipped) = app.blame_wrap.top;
    let at = (
        index,
        continuation + if index == top_index { skipped } else { 0 },
    );
    let already_focused = at == blame_cursor(app);
    app.blame_wrap.cursor = at;
    app.selected = at.0;
    app.blame_wrap.reveal_search = false;
    already_focused
}

fn draw_wrapped_blame(frame: &mut Frame, app: &mut App, area: Rect) {
    if area.is_empty() {
        return;
    }
    let mut cursor = blame_cursor(app);
    let reveal_search = std::mem::take(&mut app.blame_wrap.reveal_search);
    let match_row = |app: &App, first_visible| {
        let query = app.search.as_ref()?;
        let (line, _) = blame_line(app, app.selected, first_visible);
        let height = paragraph(line.clone(), true, 0, 0).line_count(area.width);
        wrapped_match_rows(&line, query, area.width, height).map(|rows| rows.start)
    };
    let mut first_visible = app.selected == app.blame_wrap.first_gutter();
    if reveal_search {
        cursor.1 = match_row(app, first_visible).unwrap_or(0);
    }
    let height = area.height as isize;
    let last = app.commits.len() - 1;
    let end = (last, blame_height(app, last) - 1);
    let max_top = step_blame(app, end, 1 - height);
    let min_top = step_blame(app, cursor, 1 - height);
    let top = if std::mem::take(&mut app.center_selection) {
        step_blame(app, cursor, -(height / 2))
    } else {
        let mut top = app.blame_wrap.top;
        if top.0 != app.log_offset {
            top = (app.log_offset.min(last), 0);
        }
        top.1 = top.1.min(blame_height(app, top.0) - 1);
        top.clamp(min_top, cursor)
    }
    .min(max_top);
    app.blame_wrap.top = top;
    // Moving the viewport can change which gutter shows attribution and
    // therefore the number of rows in that source line. Fit the cursor using
    // the same gutters that will actually be drawn.
    loop {
        if reveal_search {
            let now_first_visible = app.selected == app.blame_wrap.first_gutter();
            if first_visible != now_first_visible {
                first_visible = now_first_visible;
                if let Some(row) = match_row(app, first_visible) {
                    cursor.1 = row;
                    // When scrolling into the matching line hides attribution,
                    // the hit may move earlier within that same continuation.
                    let top = &mut app.blame_wrap.top;
                    if top.0 == cursor.0 && row > 0 {
                        top.1 = top.1.min(row);
                    }
                }
            }
        }
        let top = app.blame_wrap.top;
        let top_height = blame_height(app, top.0);
        if top.1 >= top_height {
            if top.0 < cursor.0 {
                app.blame_wrap.top = (top.0 + 1, 0);
                continue;
            }
            app.blame_wrap.top.1 = top_height - 1;
            cursor.1 = top_height - 1;
        } else {
            cursor.1 = cursor.1.min(blame_height(app, cursor.0) - 1);
            let min_top = step_blame(app, cursor, 1 - height);
            if min_top > top {
                app.blame_wrap.top = min_top;
                continue;
            }
        }
        break;
    }
    app.blame_wrap.cursor = cursor;
    let top = app.blame_wrap.top;
    app.log_offset = top.0;
    let mut widest = 0;
    let mut y = area.y;
    for index in top.0..app.commits.len() {
        let line = wrapped_blame_line(app, index);
        widest = widest.max(line.width());
        let skip = if index == top.0 { top.1 } else { 0 };
        let row = paragraph(line, true, skip, 0);
        let height = row
            .line_count(area.width)
            .max(1)
            .saturating_sub(skip)
            .min(usize::from(area.bottom() - y));
        frame.render_widget(row, Rect::new(area.x, y, area.width, height as u16));
        if index == cursor.0 && (skip..skip + height).contains(&cursor.1) {
            let cursor_y = y + (cursor.1 - skip) as u16;
            for x in area.x..area.right() {
                let cell = &mut frame.buffer_mut()[(x, cursor_y)];
                if cell.bg == Color::Reset {
                    cell.bg = dark_gray_background();
                }
                cell.modifier.insert(Modifier::BOLD);
            }
        }
        app.visible_log_rows
            .extend(std::iter::repeat_n(Some(index), height));
        y += height as u16;
        if y == area.bottom() {
            break;
        }
    }
    app.blame_pan.measure(widest, area.width);
}

/// Split after the gutter's source bytes, even when search highlighting
/// has changed the number of styled spans on either side.
fn split_blame_line(line: Line<'static>, mut gutter_len: usize) -> (Line<'static>, Line<'static>) {
    let mut gutter = Vec::new();
    let mut code = Vec::new();
    for span in line.spans {
        if gutter_len == 0 {
            code.push(span);
        } else if span.content.len() <= gutter_len {
            gutter_len -= span.content.len();
            gutter.push(span);
        } else {
            let (left, right) = span.content.split_at(gutter_len);
            gutter.push(Span::styled(left.to_owned(), span.style));
            code.push(Span::styled(right.to_owned(), span.style));
            gutter_len = 0;
        }
    }
    (Line::from(gutter), Line::from(code))
}

fn draw_unwrapped_blame(frame: &mut Frame, app: &mut App, area: Rect) {
    if area.is_empty() {
        return;
    }
    let height = usize::from(area.height);
    let selected = app.selected;
    if std::mem::take(&mut app.center_selection) {
        app.log_offset = selected.saturating_sub(height / 2);
    } else {
        app.log_offset = app
            .log_offset
            .clamp((selected + 1).saturating_sub(height), selected);
    }
    app.log_offset = app.log_offset.min(app.commits.len().saturating_sub(height));

    let reveal = std::mem::take(&mut app.blame_wrap.reveal_search);
    let mut widest = 0;
    let mut gutter_width = 0;
    let mut matched = None;
    let mut gutters = Vec::new();
    let mut code = Vec::new();
    for index in app.log_offset..app.commits.len().min(app.log_offset + height) {
        let (line, gutter_len) = blame_line(app, index, index == app.log_offset);
        let (mut gutter, mut body) = split_blame_line(line, gutter_len);
        gutter_width = gutter_width.max(gutter.width());
        widest = widest.max(body.width());
        if index == selected {
            let selection = Style::default()
                .bg(dark_gray_background())
                .add_modifier(Modifier::BOLD);
            gutter.style = selection;
            body.style = selection;
            if reveal {
                // Blame source text is already expanded for display.
                let text = line_text(&body);
                matched = app.search.as_ref().and_then(|query| {
                    first_match(&text, query).map(|bytes| {
                        Span::raw(&text[..bytes.start]).width()
                            ..Span::raw(&text[..bytes.end]).width()
                    })
                });
            }
        }
        gutters.push(gutter);
        code.push(body);
        app.visible_log_rows.push(Some(index));
    }
    let gutter_width = gutter_width.min(usize::from(area.width)) as u16;
    let gutter_area = Rect::new(area.x, area.y, gutter_width, area.height);
    let body_area = Rect::new(
        gutter_area.right(),
        area.y,
        area.width - gutter_width,
        area.height,
    );
    app.blame_pan.measure(
        if body_area.is_empty() { 0 } else { widest },
        body_area.width,
    );
    if let Some(columns) = matched {
        app.blame_pan.reveal(columns, body_area.width);
    }
    frame.render_widget(Paragraph::new(Text::from(gutters)), gutter_area);
    frame.render_widget(
        Paragraph::new(Text::from(code)).scroll((0, app.blame_pan.offset)),
        body_area,
    );
}

fn draw_log(frame: &mut Frame, app: &mut App, area: Rect) {
    if app.history == History::Bisect && app.bisect_graph.is_some() {
        draw_bisect_log(frame, app, area);
        return;
    }
    let height = area.height as usize;
    app.log_row_origin = area.y;
    app.visible_log_rows.clear();
    app.visible_log_links.clear();
    app.visible_bisect_gaps.clear();
    if app.commits.is_empty() {
        frame.render_widget(
            Paragraph::new(if app.pending_reflog.is_some() {
                "Reading recent reflog entries…"
            } else if app.history == History::Bisect {
                "No bisect session in progress."
            } else {
                "No commits matched the supplied arguments."
            }),
            area,
        );
        return;
    }
    if app.history == History::Blame {
        app.blame_wrap.width = area.width;
        app.blame_wrap.height = height;
        if app.blame_wrap.enabled {
            draw_wrapped_blame(frame, app, area);
        } else {
            draw_unwrapped_blame(frame, app, area);
        }
        return;
    }
    let separator_before = log_separator(app);
    let selected_start_row: usize = app
        .commits
        .iter()
        .enumerate()
        .take(app.selected)
        .filter(|(i, _)| app.log_folds.graph_visible(*i))
        .map(|(i, commit)| app.log_folds.display_height(i, commit))
        .sum::<usize>()
        + usize::from(separator_before.is_some_and(|index| app.selected >= index));
    let selected = &app.commits[app.selected];
    let selected_height = app.log_folds.display_height(app.selected, selected);
    let selected_subject_row = selected_start_row
        + (0..selected_height)
            .find(|&part| app.log_folds.node_part(part, selected_height))
            .unwrap_or(0);
    if !app.log_folds.visible(app.selected) {
        app.log_offset = 0;
    } else if std::mem::take(&mut app.center_selection) {
        app.log_offset = selected_subject_row.saturating_sub(height / 2);
    } else if selected_subject_row < app.log_offset {
        app.log_offset = selected_start_row;
    } else if selected_subject_row >= app.log_offset + height.max(1) {
        app.log_offset = selected_subject_row + 1 - height.max(1);
    }
    let date_column = app.log_date_column();
    let rows = log_rows(
        app,
        date_column,
        Some(app.selected),
        app.log_offset,
        height,
        area.width as usize,
    );
    app.visible_log_rows = rows.owners;
    for (row, range, link) in rows.links {
        if let Some(rect) = log_link_rect(&rows.lines[row], row, range, area) {
            app.visible_log_links.push((rect, link));
        }
    }
    for (row, range, url) in rows.urls {
        if let Some(rect) = log_link_rect(&rows.lines[row], row, range, area) {
            app.visible_log_urls.push((rect, url));
        }
    }
    for (row, range, fork) in rows.forks {
        if let Some(rect) = log_link_rect(&rows.lines[row], row, range, area) {
            app.visible_log_forks.push((rect, fork));
        }
    }
    frame.render_widget(Paragraph::new(Text::from(rows.lines)), area);
}

/// Every row of a Log-like list, without its cursor or key hints.
pub fn printed_log(app: &mut App) -> Vec<Line<'static>> {
    const SEPARATOR_WIDTH: usize = 40;
    let date_column = app.log_date_column();
    log_rows(app, date_column, None, 0, usize::MAX, SEPARATOR_WIDTH).lines
}

/// The first commit, when it follows the working tree's entries.
fn log_separator(app: &App) -> Option<usize> {
    app.commits
        .iter()
        .enumerate()
        .filter(|_| app.history == History::Log)
        .find(|(i, commit)| {
            app.log_folds.graph_visible(*i) && commit.kind == crate::git::CommitKind::Revision
        })
        .map(|(i, _)| i)
        .filter(|index| {
            app.commits[..*index]
                .iter()
                .any(|c| c.kind != crate::git::CommitKind::Revision)
        })
}

/// Drawn rows of a Log-like list. Links are given by their line and the
/// bytes they span.
struct LogRows {
    lines: Vec<Line<'static>>,
    /// The commit each line belongs to.
    owners: Vec<Option<usize>>,
    links: Vec<(usize, std::ops::Range<usize>, crate::app::LogLink)>,
    urls: Vec<(usize, std::ops::Range<usize>, String)>,
    forks: Vec<(usize, std::ops::Range<usize>, crate::git::Fork)>,
}

/// Up to `height` rows from `offset`. Without a `selection` they are for
/// printing, leaving out what only helps when browsing.
fn log_rows(
    app: &App,
    date_column: Option<crate::log_format::DateColumn>,
    selection: Option<usize>,
    offset: usize,
    height: usize,
    width: usize,
) -> LogRows {
    let separator_before = log_separator(app);
    let fixups = &app.fixups;
    let fixup = |index: usize| fixups.get(index).copied().flatten();
    let label =
        |index: usize| fixup(index).map(|target| target.label(&app.commits[index], &app.commits));
    let related = |index: usize| {
        selection.is_some_and(|selection| {
            fixup(selection) == Some(crate::fixups::Target::Commit(index))
                || fixup(index) == Some(crate::fixups::Target::Commit(selection))
        })
    };
    let mut log_links = Vec::new();
    let mut log_urls = Vec::new();
    let mut log_forks = Vec::new();
    let mut lines = Vec::new();
    let mut owners = Vec::new();
    let show_hash = app.log_format.shows(crate::log_format::Field::Hash);
    let hash_style = |index: usize| {
        if app.history == History::Reflog
            && selection
                .is_some_and(|selection| app.commits[index].hash == app.commits[selection].hash)
        {
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD)
        } else if related(index) {
            Style::default()
                .fg(Color::LightCyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        }
    };
    // Collect actual on-screen commit rows before measuring their combined
    // graph/hash column. Routing lines and off-screen history reserve no space.
    let mut metadata_rows = Vec::new();
    let mut graph_row = 0;
    let mut preceding_commit = None;
    'commits: for (index, commit) in app.commits.iter().enumerate() {
        let graph_only = !app.log_folds.visible(index);
        // Routing rows are stored before their destination, but the
        // preceding commit generates the outgoing edges they draw.
        let routing_owner = if matches!(app.history, History::Log | History::Branches) {
            preceding_commit
        } else {
            (!graph_only).then_some(index)
        };
        if app.log_folds.hidden_junction(index) {
            preceding_commit = None;
        } else if !graph_only {
            preceding_commit = Some(index);
        }
        if !app.log_folds.graph_visible(index) {
            continue;
        }
        if separator_before == Some(index) {
            if graph_row >= offset {
                if lines.len() >= height {
                    break;
                }
                let label = " committed history ";
                let suffix = "─".repeat(width.saturating_sub(label.len() + 2));
                lines.push(
                    ratatui::text::Line::from(format!("──{label}{suffix}"))
                        .style(Style::default().fg(Color::DarkGray)),
                );
                owners.push(None);
            }
            graph_row += 1;
        }
        // Rows above the screen are counted without drawing them.
        let rows = app.log_folds.display_height(index, commit);
        if graph_row + rows <= offset {
            graph_row += rows;
            continue;
        }
        // Upside down, they follow their destination instead, drawing the
        // next commit's edges to its parents.
        let routing_owner = if app.log_folds.reversed() {
            (index + 1..app.commits.len())
                .find(|&next| app.log_folds.visible(next) || app.log_folds.hidden_junction(next))
                .filter(|&next| app.log_folds.visible(next))
        } else {
            routing_owner
        };
        let graph_rows = app.log_folds.display_graph(index, commit);
        for (part, graph) in graph_rows.iter().enumerate() {
            if graph_row < offset {
                graph_row += 1;
                continue;
            }
            if lines.len() >= height {
                break 'commits;
            }
            let mut line = ansi::parse_line(graph);
            let mut deferred_metadata = false;
            let mut stand_ins = StandIns::default();
            let commit_row = !graph_only && app.log_folds.node_part(part, graph_rows.len());
            let owner = if commit_row {
                Some(index)
            } else {
                routing_owner
            };
            if commit_row {
                let deferred =
                    date_column.is_some() && commit.kind == crate::git::CommitKind::Revision;
                // Printed rows only mark what a fold hides.
                let marker = app
                    .log_folds
                    .marker(index)
                    .filter(|_| app.history != History::Bisect)
                    .filter(|_| selection.is_some() || app.log_folds.folded(index));
                // Reflog keeps its own nodes. Its fold control follows the
                // hash in aligned columns, otherwise it leads the row.
                let reflog = commit.reflog().is_some();
                let reflog_marker = marker.filter(|_| reflog);
                let hash_marker = reflog_marker.filter(|_| deferred && show_hash);
                if let Some(node) = commit.branch() {
                    line = node.style_graph(line, commit.graph_node, Some(index) == selection);
                } else if reflog && !(deferred && show_hash) {
                    // Every row reserves the control's slot to keep text aligned.
                    line.spans.push(Span::styled(
                        format!("{} ", reflog_marker.unwrap_or(" ")),
                        Style::default().fg(Color::Yellow),
                    ));
                } else if let Some(marker) = marker.filter(|_| !reflog) {
                    // Git's graph and the ASCII fallback keep Git's node marker.
                    let nodes = [
                        commit.graph_node,
                        crate::log_folds::unicode_node(commit.graph_node),
                    ];
                    if let Some(span) = line
                        .spans
                        .iter_mut()
                        .find(|span| span.content.contains(nodes))
                    {
                        span.content = span.content.replacen(nodes, marker, 1).into();
                    }
                }
                if deferred {
                    metadata_rows.push((lines.len(), index, hash_marker));
                    deferred_metadata = true;
                } else {
                    let start: usize = line.spans.iter().map(|span| span.content.len()).sum();
                    let row = app.log_format.row_with_fixup(
                        commit,
                        None,
                        hash_style(index),
                        label(index).as_ref(),
                        Some(index) == selection,
                    );
                    log_links.extend(placed_links(row.links, index, lines.len(), start));
                    log_forks.extend(row.forks.into_iter().map(|(range, fork)| {
                        (lines.len(), range.start + start..range.end + start, fork)
                    }));
                    log_urls.extend(row.urls.into_iter().map(|(range, url)| {
                        (lines.len(), range.start + start..range.end + start, url)
                    }));
                    line.spans.extend(row.spans);
                    stand_ins = row.stand_ins.shifted(start);
                    line.spans.push(Span::styled(
                        fold_label(app, index, selection.is_some()),
                        Style::default().fg(Color::Yellow),
                    ));
                }
            }
            if let Some(query) = app.search.as_ref().filter(|_| !deferred_metadata) {
                let current = app.search_match == Some((Mode::Log, index));
                line = stand_ins.highlight(line, query, current);
            }
            if owner.is_some() && owner == selection {
                line.style = Style::default()
                    .bg(dark_gray_background())
                    .add_modifier(Modifier::BOLD);
            }
            lines.push(line);
            owners.push(owner);
            graph_row += 1;
        }
    }
    if let Some(date_column) = date_column {
        let author = crate::log_format::author_column(
            metadata_rows
                .iter()
                .map(|&(_, index, _)| &app.commits[index]),
        );
        let width = metadata_rows
            .iter()
            .map(|&(row, index, marker)| {
                lines[row].width()
                    + if show_hash {
                        Span::raw(&app.commits[index].short_hash).width()
                            + marker
                                .map_or(0, |marker| crate::log_format::hash_marker(marker).width())
                    } else {
                        0
                    }
            })
            .max()
            .unwrap_or(0);
        for (row, index, marker) in metadata_rows {
            let line = &mut lines[row];
            let hash_width = width.saturating_sub(line.width());
            if !show_hash && hash_width > 0 {
                line.spans.push(Span::raw(" ".repeat(hash_width)));
            }
            // The hash touches its graph; any fold control precedes the padding.
            let columns = date_column
                .columns(hash_width, author)
                .with_hash_marker(marker);
            let start: usize = line.spans.iter().map(|span| span.content.len()).sum();
            let metadata = app.log_format.row_with_fixup(
                &app.commits[index],
                Some(&columns),
                hash_style(index),
                label(index).as_ref(),
                Some(index) == selection,
            );
            log_links.extend(placed_links(metadata.links, index, row, start));
            log_forks.extend(
                metadata
                    .forks
                    .into_iter()
                    .map(|(range, fork)| (row, range.start + start..range.end + start, fork)),
            );
            line.spans.extend(metadata.spans);
            line.spans.push(Span::styled(
                fold_label(app, index, selection.is_some()),
                Style::default().fg(Color::Yellow),
            ));
            if let Some(query) = &app.search {
                let current = app.search_match == Some((Mode::Log, index));
                let stand_ins = metadata.stand_ins.shifted(start);
                *line = stand_ins.highlight(std::mem::take(line), query, current);
            }
        }
    }
    LogRows {
        lines,
        owners,
        links: log_links,
        urls: log_urls,
        forks: log_forks,
    }
}

fn log_link_rect(
    line: &Line<'_>,
    row: usize,
    range: std::ops::Range<usize>,
    area: Rect,
) -> Option<Rect> {
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    let x = Span::raw(&text[..range.start]).width();
    let width = Span::raw(&text[range]).width();
    let visible = width.min((area.width as usize).saturating_sub(x));
    (visible > 0).then(|| Rect::new(area.x + x as u16, area.y + row as u16, visible as u16, 1))
}

fn draw_file_filters(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    counts: std::collections::BTreeMap<crate::file_filters::Category, usize>,
) {
    let label = if app.code_stats && app.counting_code() {
        "code stats…"
    } else if app.code_stats {
        "code stats"
    } else {
        "code"
    };
    let label = app.keys.button(Action::CodeStats, label);
    let width = Span::raw(&label).width().min(usize::from(area.width)) as u16;
    let button = Rect::new(area.x, area.y, width, area.height.min(1));
    frame.render_widget(
        Paragraph::new(label).style(Style::default().fg(Color::Cyan).bg(dark_gray_background())),
        button,
    );
    app.code_stats_button = Some(button);
    let area = Rect::new(area.x + width, area.y, area.width - width, area.height);
    let progress = if app.counting_text() { "…" } else { "" };
    let label = format!("{}{progress}", app.stat_unit.label());
    let label = app.keys.button(Action::StatUnit, &label);
    let width = Span::raw(&label).width().min(usize::from(area.width)) as u16;
    let button = Rect::new(area.x, area.y, width, area.height.min(1));
    frame.render_widget(
        Paragraph::new(label).style(Style::default().fg(Color::Cyan).bg(dark_gray_background())),
        button,
    );
    app.stat_unit_button = Some(button);
    let area = Rect::new(area.x + width, area.y, area.width - width, area.height);
    let hidden = app.hidden_file_count();
    let label = if hidden == 0 {
        "Files".to_owned()
    } else {
        format!("Files ({hidden} hidden)")
    };
    let label = format!("{label} {}", app.keys.button(Action::ClearFilters, "all"));
    let mut items = vec![(label, None, false)];
    items.extend(counts.into_iter().map(|(category, count)| {
        let hidden = app.file_filters.hides_category(&category);
        (
            format!(
                "[{} {count}{}] ",
                category.label(),
                if hidden { " ×" } else { "" }
            ),
            Some(category),
            hidden,
        )
    }));
    let mut x = area.x;
    for (label, category, hidden) in items {
        let width = Line::from(label.as_str())
            .width()
            .min(usize::from(area.right() - x)) as u16;
        if width == 0 {
            break;
        }
        let rect = Rect::new(x, area.y, width, 1);
        let style = if hidden {
            Style::default()
                .fg(Color::Gray)
                .add_modifier(Modifier::CROSSED_OUT)
        } else {
            Style::default().fg(Color::Cyan)
        };
        frame.render_widget(
            Paragraph::new(label).style(style.bg(dark_gray_background())),
            rect,
        );
        app.file_filter_buttons.push((rect, category));
        x += width;
    }
}

enum ShowHit {
    Link(crate::commit_links::Target),
    Path(usize, crate::summary_paths::Target),
}

fn hit_style(id: usize) -> Style {
    Style::default().fg(Color::Rgb((id >> 16) as u8, (id >> 8) as u8, id as u8))
}

fn paragraph<'a>(
    text: impl Into<Text<'a>>,
    wrap: bool,
    within: usize,
    horizontal: u16,
) -> Paragraph<'a> {
    let paragraph = Paragraph::new(text).scroll((within.min(u16::MAX as usize) as u16, horizontal));
    if wrap {
        paragraph.wrap(Wrap { trim: false })
    } else {
        paragraph
    }
}

fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// Display columns of `bytes` within `text` once its tabs are expanded.
fn display_columns(text: &str, bytes: std::ops::Range<usize>) -> std::ops::Range<usize> {
    let width = |end: usize| {
        Line::from(ansi::display_spans(vec![Span::raw(text[..end].to_owned())])).width()
    };
    width(bytes.start)..width(bytes.end)
}

/// Measure wrapping for both drawing and navigation between frames.
pub(crate) fn layout_show_rows(app: &mut App, width: u16) {
    app.ensure_show_rows();
    // Rows only change when rebuilt, which clears their starts, so wrap
    // them once per width rather than on every frame.
    if app.show_row_starts.len() != app.show_rows.len() + 1 || app.show_rows_width != width {
        // Use Ratatui's own wrapping rules, including word boundaries and wide glyphs.
        let mut starts = Vec::with_capacity(app.show_rows.len() + 1);
        starts.push(0);
        let mut widest = 0;
        for row in &app.show_rows {
            let mut line = show_row_line(row);
            line.spans = ansi::display_spans(line.spans);
            widest = widest.max(line.width());
            let height = if app.show_wrap {
                paragraph(line, true, 0, 0).line_count(width).max(1)
            } else {
                1
            };
            starts.push(starts.last().unwrap() + height);
        }
        app.show_pan.measure(widest, width);
        app.show_row_starts = starts;
        app.show_rows_width = width;
        app.set_show_cursor_screen(app.show_cursor_screen());
    }
}

fn draw_show(frame: &mut Frame, app: &mut App, area: Rect) {
    app.ensure_show_rows();
    // The cursor stays on screen, so the viewport lies within a screen of it.
    // Reach a page further each way so scrolling finds headers resolved.
    let reach = 2 * usize::from(area.height).max(1);
    let nearby = app.show_cursor.saturating_sub(reach)..app.show_cursor + reach;
    app.resolve_pins(nearby.clone());
    if !app.searching_hunks() && app.resolve_hunk_scopes(nearby) {
        // Longer headers can wrap onto more lines; keep the top line in place.
        let anchor = (app.show_row_starts.len() == app.show_rows.len() + 1).then(|| {
            let first = app
                .show_row_starts
                .partition_point(|&start| start <= app.show_offset)
                .saturating_sub(1);
            (first, app.show_offset - app.show_row_starts[first])
        });
        app.show_row_starts.clear();
        layout_show_rows(app, area.width);
        if let Some((first, within)) = anchor {
            app.show_offset = app.show_row_starts[first] + within;
        }
    }
    layout_show_rows(app, area.width);
    app.show_row_origin = area.y;
    app.visible_show_rows = area.height as usize;
    if area.is_empty() {
        return;
    }
    let rows = app.show_rows.len();
    let cursor_line = (app.show_cursor < rows).then(|| drawn_show_line(app, app.show_cursor, true));
    let cursor_background = cursor_line
        .as_ref()
        .map(|(_, background)| *background)
        .unwrap_or(dark_gray_background());
    let cursor_line = cursor_line.map(|(line, _)| line);
    let cursor_start = app.show_row_starts[app.show_cursor.min(rows)];
    let cursor_end = app
        .show_row_starts
        .get(app.show_cursor + 1)
        .copied()
        .unwrap_or(cursor_start);
    let height = usize::from(area.height).max(1);
    let max = app
        .show_row_starts
        .last()
        .copied()
        .unwrap_or(0)
        .saturating_sub(height);
    let request = app.show_scroll.take();
    let matched_rows = if app.show_wrap && matches!(request, Some(ShowScroll::Search)) {
        app.search.as_ref().and_then(|query| {
            let offset = app.show_search_offset(app.show_cursor, query)?;
            let text = line_text(&show_row_line(app.show_rows.get(app.show_cursor)?));
            let range = first_match_at(&text, query, offset)?;
            wrapped_range_rows(text, range, area.width, cursor_end - cursor_start)
        })
    } else {
        None
    };
    match request {
        Some(ShowScroll::PreserveCursorPosition(position)) => {
            app.show_offset = app.show_cursor_screen().saturating_add_signed(-position);
        }
        Some(ShowScroll::Bottom) => {
            app.set_show_cursor_screen(
                app.show_row_starts
                    .last()
                    .copied()
                    .unwrap_or(1)
                    .saturating_sub(1),
            );
            app.show_offset = max;
        }
        Some(ShowScroll::Cursor) => {
            app.set_show_cursor_screen(cursor_start);
            app.show_offset = cursor_start;
        }
        _ if matched_rows.is_some() => {
            let rows = matched_rows.unwrap();
            let start = cursor_start + rows.start;
            let end = cursor_start + rows.end;
            app.set_show_cursor_screen(start);
            if start < app.show_offset {
                app.show_offset = start;
            } else if end > app.show_offset + height {
                app.show_offset = end.saturating_sub(height).min(start);
            }
        }
        _ if app.show_cursor_screen() < app.show_offset => {
            app.show_offset = app.show_cursor_screen()
        }
        _ if app.show_cursor_screen() >= app.show_offset + height => {
            app.show_offset = app.show_cursor_screen() + 1 - height;
        }
        _ => {}
    }
    app.show_offset = app.show_offset.min(max);
    if !app.show_wrap && app.show_cursor < rows {
        // Reveal the source bytes the request targets, not whatever is styled
        // like them on screen.
        let text = line_text(&show_row_line(&app.show_rows[app.show_cursor]));
        let bytes = match request {
            Some(ShowScroll::Search) => app.search.as_ref().and_then(|query| {
                let offset = app.show_search_offset(app.show_cursor, query)?;
                first_match_at(&text, query, offset)
            }),
            Some(ShowScroll::Cursor) if app.on_summary_path() => {
                focused_path_range(app, app.show_cursor)
            }
            _ => None,
        };
        if let Some(bytes) = bytes {
            app.show_pan
                .reveal(display_columns(&text, bytes), area.width);
        }
    }
    let horizontal = if app.show_wrap {
        0
    } else {
        app.show_pan.offset
    };
    // Skip complete logical rows first so scrolling is not limited to u16::MAX.
    let first = app
        .show_row_starts
        .partition_point(|&start| start <= app.show_offset)
        .saturating_sub(1)
        .min(rows);
    let within = app.show_offset - app.show_row_starts[first];
    // Each row takes at least one screen line, so no later row can be visible.
    let visible = first..rows.min(first + height);
    if visible.clone().any(|index| {
        let row = &app.show_rows[index];
        row.path.is_some()
            || row.message_entry(&app.show_links).is_some()
            || app.pin_links(index).is_some()
    }) {
        // Render an ID mask with exactly the viewport's wrapping and scroll rules.
        // This keeps hit targets correct for wide characters and wrapped hashes.
        use ratatui::{buffer::Buffer, widgets::Widget};
        let mut targets = Vec::new();
        let marker_lines: Vec<_> = visible
            .clone()
            .map(|index| {
                let mut marked =
                    Line::raw(ansi::normalized_line(&app.show_rows[index].text).to_string());
                let links = app.show_rows[index]
                    .message_entry(&app.show_links)
                    .or_else(|| app.pin_links(index));
                if let Some(links) = links {
                    marked = ansi::style_ranges(
                        marked,
                        links.iter().map(|link| {
                            targets.push(ShowHit::Link(link.target.clone()));
                            let style = hit_style(targets.len());
                            (link.range.clone(), style)
                        }),
                    );
                }
                if let Some(path) = &app.show_rows[index].path {
                    marked = ansi::style_ranges(
                        marked,
                        path.ranges().into_iter().enumerate().map(
                            |(component, (mut range, target))| {
                                if component == 0 {
                                    range.start = 0;
                                }
                                targets.push(ShowHit::Path(index, target.clone()));
                                (range, hit_style(targets.len()))
                            },
                        ),
                    );
                }
                marked.spans = ansi::display_spans(marked.spans);
                marked
            })
            .collect();
        let mut mask = Buffer::empty(area);
        paragraph(Text::from(marker_lines), app.show_wrap, within, horizontal)
            .render(area, &mut mask);
        for y in area.y..area.bottom() {
            let mut previous = None;
            let mut x = area.x;
            while x < area.right() {
                let cell = &mask[(x, y)];
                // A wide glyph's trailing cells are reset, so they take the glyph's link.
                let width = (Span::raw(cell.symbol()).width().max(1) as u16).min(area.right() - x);
                let start = x;
                x += width;
                let id = match cell.fg {
                    Color::Rgb(r, g, b) => {
                        (usize::from(r) << 16) | (usize::from(g) << 8) | usize::from(b)
                    }
                    _ => 0,
                };
                let Some(target) = id.checked_sub(1).and_then(|index| targets.get(index)) else {
                    previous = None;
                    continue;
                };
                // Adjacent cells of one link form a single hit target.
                let rect = Rect::new(start, y, width, 1);
                match target {
                    ShowHit::Link(target) => {
                        if previous == Some(id) {
                            app.visible_show_links.last_mut().unwrap().0.width += width;
                        } else {
                            app.visible_show_links.push((rect, target.clone()));
                        }
                    }
                    ShowHit::Path(row, target) => {
                        if previous == Some(id) {
                            app.visible_show_paths.last_mut().unwrap().0.width += width;
                        } else {
                            app.visible_show_paths.push((rect, *row, target.clone()));
                        }
                    }
                }
                previous = Some(id);
            }
        }
    }
    let lines: Vec<_> = visible
        .clone()
        .map(|index| drawn_show_line(app, index, false).0)
        .collect();
    frame.render_widget(
        paragraph(Text::from(lines), app.show_wrap, within, horizontal),
        area,
    );
    // Apply cursor styling only to its visual row, using the same wrapping
    // as the ordinary text. Other continuations retain their diff styles.
    let cursor_screen = app.show_cursor_screen();
    if let Some(line) = cursor_line {
        if cursor_screen >= app.show_offset && cursor_screen < app.show_offset + height {
            frame.render_widget(
                paragraph(
                    line,
                    app.show_wrap,
                    app.show_cursor_continuation(),
                    horizontal,
                ),
                Rect::new(
                    area.x,
                    area.y + (cursor_screen - app.show_offset) as u16,
                    area.width,
                    1,
                ),
            );
        }
    }
    for index in visible {
        if let Some(preview) = &app.show_rows[index].preview {
            let screen = app.show_row_starts[index];
            if screen >= app.show_offset && screen < app.show_offset + usize::from(area.height) {
                app.images.render(
                    frame,
                    preview,
                    Rect::new(
                        area.x,
                        area.y + (screen - app.show_offset) as u16,
                        area.width,
                        1,
                    ),
                    horizontal,
                );
            }
        }
    }
    // Fill unused columns on the single focused screen row.
    if rows > 0 && cursor_screen >= app.show_offset && cursor_screen < app.show_offset + height {
        let screen = cursor_screen;
        let y = area.y + (screen - app.show_offset) as u16;
        for x in area.x..area.right() {
            let cell = &mut frame.buffer_mut()[(x, y)];
            if cell.bg == Color::Reset {
                cell.bg = cursor_background;
            }
        }
    }
}

/// A Show row's text, before styles that depend on the view.
fn show_row_line(row: &crate::app::ShowRow) -> Line<'static> {
    if row.summary {
        summary_line(&row.text)
    } else {
        ansi::normalized_line(&row.text)
    }
}

/// A Show row with the styles of its content and the cursor.
fn styled_show_line(app: &App, index: usize, selected: bool) -> Line<'static> {
    let row = &app.show_rows[index];
    let mut line = show_row_line(row);
    if let Some(ranges) = row.message_entry(&app.show_message_styles) {
        line = ansi::style_ranges(line, ranges.iter().cloned());
    }
    if let Some(links) = row.message_entry(&app.show_links) {
        let style = Style::default()
            .fg(Color::LightCyan)
            .add_modifier(Modifier::UNDERLINED);
        line = ansi::style_ranges(line, links.iter().map(|link| (link.range.clone(), style)));
    }
    if let Some(links) = app.pin_links(index) {
        // Keep the patch's colors.
        let style = Style::default().add_modifier(Modifier::UNDERLINED);
        line = ansi::style_ranges(line, links.iter().map(|link| (link.range.clone(), style)));
    }
    if row.file.is_none() {
        let text = line.to_string();
        if text == "Notes:" || (text.starts_with("Notes (") && text.ends_with("):")) {
            for span in &mut line.spans {
                span.style = span.style.add_modifier(Modifier::BOLD);
            }
        }
    }
    if row.folded || row.summary {
        line.style = Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD);
    }
    if selected {
        line.style = line.style.bg(dark_gray_background());
        if row.folded {
            line.style = line.style.fg(Color::LightYellow);
        }
        for span in &mut line.spans {
            if let Some(bg) = span.style.bg {
                span.style.bg = Some(brighten_background(bg));
            }
        }
    }
    line
}

/// The bytes of the summary path component the cursor focuses on row `index`.
fn focused_path_range(app: &App, index: usize) -> Option<std::ops::Range<usize>> {
    if index != app.show_cursor {
        return None;
    }
    let path = app.show_rows.get(index)?.path.as_ref()?;
    let component = app.summary_cursor.index(path.components.len())?;
    Some(path.ranges()[component].0.clone())
}

/// Highlight search matches in a styled Show row, then expand its tabs.
fn drawn_show_line(app: &App, index: usize, selected: bool) -> (Line<'static>, Color) {
    let mut line = styled_show_line(app, index, selected);
    // Keep the fill colour separate from search and path highlights.
    let background = line
        .spans
        .last()
        .and_then(|span| span.style.bg)
        .unwrap_or(dark_gray_background());
    if let Some(query) = &app.search {
        if let Some(offset) = app.show_search_offset(index, query) {
            let current = app.search_match == Some((Mode::Show, index));
            line = highlight_matches_at(line, query, current, offset);
        }
    }
    // Path focus belongs to the logical summary row, even when its component
    // wraps beyond the screen row carrying the cursor background.
    if let Some(range) = focused_path_range(app, index) {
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
    // Style and search ranges refer to the original bytes; expand only after styling.
    line.spans = ansi::display_spans(std::mem::take(&mut line.spans));
    (line, background)
}

/// Source text before the first character of the focused wrapped row.
/// IDs travel through Ratatui's word wrapping, including expanded tabs and
/// wide/combining graphemes, rather than guessing from the terminal width.
pub(crate) fn show_editor_prefix(app: &App, cursor: usize, patch: &str, row: usize) -> String {
    use ratatui::{buffer::Buffer, widgets::Widget};
    let Some(position) = crate::hunk::position(patch, row) else {
        return String::new();
    };
    if !matches!(position.row, crate::hunk::Row::Line { result: true, .. }) {
        return String::new();
    }
    let continuation = app.show_cursor_continuation();
    if continuation == 0 || app.show_rows_width == 0 {
        return String::new();
    }
    let Some(displayed) = app.show_rows.get(cursor) else {
        return String::new();
    };
    let text = ansi::plain(&displayed.text);
    let line = Line::raw(text.clone());
    let mut offsets = Vec::new();
    let mut bytes = 0;
    let spans = line
        .styled_graphemes(Style::default())
        .map(|grapheme| {
            offsets.push(bytes);
            bytes += grapheme.symbol.len();
            Span::styled(grapheme.symbol.to_owned(), hit_style(offsets.len()))
        })
        .collect();
    let area = Rect::new(0, 0, app.show_rows_width, 1);
    let mut buffer = Buffer::empty(area);
    Paragraph::new(Line::from(ansi::display_spans(spans)))
        .wrap(Wrap { trim: false })
        .scroll((continuation.min(u16::MAX as usize) as u16, 0))
        .render(area, &mut buffer);
    let offset = (0..area.width)
        .find_map(|x| match buffer[(x, 0)].fg {
            Color::Rgb(r, g, b) => {
                let id = (usize::from(r) << 16) | (usize::from(g) << 8) | usize::from(b);
                id.checked_sub(1).and_then(|id| offsets.get(id)).copied()
            }
            _ => None,
        })
        .unwrap_or(0);
    let source = patch.lines().nth(row).map(ansi::plain).unwrap_or_default();
    let Some(indentation) = text.strip_suffix(&source).map(str::len) else {
        return String::new();
    };
    let start = indentation + position.old.len();
    text.get(start..offset.max(start))
        .unwrap_or_default()
        .to_owned()
}

pub(crate) fn summary_line(text: &str) -> Line<'static> {
    if let Some((prefix, stats)) = text.rsplit_once(" | ") {
        if let Some((added, deleted)) = stats.split_once(' ') {
            if added
                .strip_prefix('+')
                .is_some_and(|count| count.parse::<usize>().is_ok())
                && deleted
                    .strip_prefix('−')
                    .is_some_and(|count| count.parse::<usize>().is_ok())
            {
                let mut spans = ansi::normalized_line(prefix).spans;
                spans.extend([
                    Span::raw(" | "),
                    Span::styled(added.to_owned(), Style::default().fg(Color::Green)),
                    Span::raw(" "),
                    Span::styled(deleted.to_owned(), Style::default().fg(Color::Red)),
                ]);
                return Line::from(spans);
            }
        }
    }
    ansi::normalized_line(text)
}

// Render only on a search request, using the same word wrapping as the viewport.
// Probe in small chunks so a long minified line does not allocate a huge buffer.
pub(crate) fn wrapped_match_rows(
    line: &Line<'_>,
    query: &crate::search::Query,
    width: u16,
    height: usize,
) -> Option<std::ops::Range<usize>> {
    let text = line_text(line);
    let range = first_match(&text, query)?;
    wrapped_range_rows(text, range, width, height)
}

fn wrapped_range_rows(
    text: String,
    range: std::ops::Range<usize>,
    width: u16,
    height: usize,
) -> Option<std::ops::Range<usize>> {
    use ratatui::{buffer::Buffer, widgets::Widget};

    if width == 0 {
        return None;
    }
    let marker = Style::default().bg(Color::Yellow);
    let mut marked = ansi::style_ranges(Line::raw(text), std::iter::once((range, marker)));
    marked.spans = ansi::display_spans(marked.spans);
    let paragraph = Paragraph::new(marked).wrap(Wrap { trim: false });
    let mut rows: Option<std::ops::Range<usize>> = None;
    for offset in (0..height.min(usize::from(u16::MAX) + 1)).step_by(64) {
        let area = Rect::new(0, 0, width, (height - offset).min(64) as u16);
        let mut buffer = Buffer::empty(area);
        paragraph
            .clone()
            .scroll((offset as u16, 0))
            .render(area, &mut buffer);
        for y in 0..area.height {
            if (0..width).any(|x| buffer[(x, y)].bg == Color::Yellow) {
                let screen = offset + usize::from(y);
                rows.get_or_insert(screen..screen + 1).end = screen + 1;
            } else if rows.is_some() {
                return rows;
            }
        }
    }
    rows
}

/// Selection, cursor and bar backgrounds. Themes may set ANSI bright black,
/// `Color::DarkGray`, as light as their default text, which then vanishes on
/// it; the 256-colour grey ramp is rarely remapped.
pub(crate) fn dark_gray_background() -> Color {
    static BACKGROUND: std::sync::OnceLock<Color> = std::sync::OnceLock::new();
    *BACKGROUND.get_or_init(|| {
        highlight_background(
            std::env::var("TERM").ok().as_deref(),
            std::env::var("COLORTERM").ok().as_deref(),
        )
    })
}

/// The highlight background for a terminal with the given `TERM` and
/// `COLORTERM`. Terminals limited to 16 colours ignore the 256-colour grey,
/// leaving highlights invisible, so they get ANSI bright black. Without
/// `TERM`, as on Windows, the terminal is assumed to have 256 colours.
fn highlight_background(term: Option<&str>, colorterm: Option<&str>) -> Color {
    let many_colours = colorterm.is_some_and(|colorterm| !colorterm.is_empty())
        || term.is_none_or(|term| {
            [
                "256",
                "direct",
                "kitty",
                "alacritty",
                "wezterm",
                "ghostty",
                "foot",
            ]
            .iter()
            .any(|name| term.contains(name))
        });
    if many_colours {
        Color::Indexed(238)
    } else {
        Color::DarkGray
    }
}

fn brighten_background(color: Color) -> Color {
    match color {
        Color::Reset | Color::Black => dark_gray_background(),
        Color::Red => Color::LightRed,
        Color::Green => Color::LightGreen,
        Color::Yellow => Color::LightYellow,
        Color::Blue => Color::LightBlue,
        Color::Magenta => Color::LightMagenta,
        Color::Cyan => Color::LightCyan,
        Color::Gray => Color::White,
        Color::Rgb(r, g, b) => Color::Rgb(
            r.saturating_add(32),
            g.saturating_add(32),
            b.saturating_add(32),
        ),
        Color::Indexed(index) => match index {
            0..=7 => Color::Indexed(index + 8),
            8..=15 => color,
            16..=231 => {
                let index = index - 16;
                let levels = [0, 95, 135, 175, 215, 255];
                brighten_background(Color::Rgb(
                    levels[usize::from(index / 36)],
                    levels[usize::from(index / 6 % 6)],
                    levels[usize::from(index % 6)],
                ))
            }
            232..=255 => {
                let level = 8 + (index - 232) * 10;
                brighten_background(Color::Rgb(level, level, level))
            }
        },
        _ => color,
    }
}

/// Texts that byte ranges of a drawn row stand for without showing them
/// whole, such as a full author name behind its initials. Search matches
/// them as well as the drawn text.
#[derive(Default)]
pub(crate) struct StandIns(Vec<(std::ops::Range<usize>, String)>);

impl StandIns {
    pub fn push(&mut self, range: std::ops::Range<usize>, text: impl Into<String>) {
        self.0.push((range, text.into()));
    }

    /// A text the row stands for without drawing any part of it, which search
    /// matches but cannot mark.
    pub fn push_undrawn(&mut self, text: impl Into<String>) {
        self.push(0..0, text);
    }

    pub fn append(&mut self, other: StandIns) {
        self.0.extend(other.0);
    }

    /// The same texts, for a row drawn after `start` bytes of other text.
    pub fn shifted(self, start: usize) -> Self {
        Self(
            self.0
                .into_iter()
                .map(|(range, text)| (start + range.start..start + range.end, text))
                .collect(),
        )
    }

    /// Whether a lowercase query matches the drawn text or a text it stands for.
    pub fn matches(&self, drawn: &str, query: &crate::search::Query) -> bool {
        query.matches(drawn) || self.0.iter().any(|(_, text)| query.matches(text))
    }

    /// Mark a range whole when its text matches, as part may be hidden, then
    /// the visible matches.
    pub fn highlight(
        self,
        line: Line<'static>,
        query: &crate::search::Query,
        current: bool,
    ) -> Line<'static> {
        let hidden_matches: Vec<_> = self
            .0
            .into_iter()
            .filter(|(_, text)| query.matches(text))
            .map(|(range, _)| (range, match_style(current)))
            .collect();
        highlight_matches(ansi::style_ranges(line, hidden_matches), query, current)
    }
}

/// The links of Log row `from`, drawn on screen line `line` after `start`
/// bytes of other text.
fn placed_links(
    links: Vec<(std::ops::Range<usize>, usize)>,
    from: usize,
    line: usize,
    start: usize,
) -> impl Iterator<Item = (usize, std::ops::Range<usize>, crate::app::LogLink)> {
    links.into_iter().map(move |(range, target)| {
        let link = crate::app::LogLink { from, target };
        (line, range.start + start..range.end + start, link)
    })
}

pub(crate) fn highlight_matches(
    line: Line<'static>,
    query: &crate::search::Query,
    current: bool,
) -> Line<'static> {
    highlight_matches_at(line, query, current, 0)
}

pub(crate) fn highlight_matches_at(
    line: Line<'static>,
    query: &crate::search::Query,
    current: bool,
    offset: usize,
) -> Line<'static> {
    let text = line_text(&line);
    let ranges = text
        .get(offset..)
        .map_or_else(Vec::new, |body| query.ranges(body));
    if ranges.is_empty() {
        return line;
    }
    let highlight = match_style(current);
    ansi::style_ranges(
        line,
        ranges
            .into_iter()
            .map(|range| (range.start + offset..range.end + offset, highlight)),
    )
}

/// Search navigation selects a logical line; views reveal its first occurrence.
fn first_match(text: &str, query: &crate::search::Query) -> Option<std::ops::Range<usize>> {
    query
        .ranges(text)
        .into_iter()
        .find(|range| !range.is_empty())
}

fn first_match_at(
    text: &str,
    query: &crate::search::Query,
    offset: usize,
) -> Option<std::ops::Range<usize>> {
    let range = first_match(text.get(offset..)?, query)?;
    Some(range.start + offset..range.end + offset)
}

fn match_style(current: bool) -> Style {
    if current {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(Color::LightYellow)
            .add_modifier(Modifier::UNDERLINED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::LogLink;
    use crate::git::{Commit, CommitKind};
    use crate::input::handle;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn highlights_use_ansi_grey_without_256_colours() {
        for term in ["linux", "xterm", "vt100", "screen"] {
            assert_eq!(highlight_background(Some(term), None), Color::DarkGray);
        }
        for (term, colorterm) in [
            (Some("xterm-256color"), None),
            (Some("tmux-256color"), None),
            (Some("xterm-kitty"), None),
            (Some("xterm"), Some("truecolor")),
            // Windows terminals set no TERM.
            (None, None),
        ] {
            assert_eq!(
                highlight_background(term, colorterm),
                Color::Indexed(238),
                "{term:?} {colorterm:?}"
            );
        }
    }

    fn help_text(keys: &keys::Keymap, view: HelpView, pane: HelpPane) -> String {
        let rows = keys.help_rows(view, pane);
        rows.iter()
            .flat_map(|row| help_lines(row, 20, usize::MAX))
            .map(|line| format!("{line}\n"))
            .collect()
    }

    #[test]
    fn every_help_screen_lists_the_command_prompt_and_view_menu() {
        for (name, view) in [
            ("Log", HelpView::Log),
            ("Reflog", HelpView::Reflog),
            ("Bisect", HelpView::Bisect),
            ("Blame", HelpView::Blame),
            ("Stash", HelpView::Stash),
            ("Detail", HelpView::Detail),
            ("File", HelpView::File),
            ("Branches", HelpView::Branches),
            ("Range Diff", HelpView::RangeDiff),
            ("Grep", HelpView::Grep),
            ("GitHub Search", HelpView::GithubSearch),
            ("GitHub File", HelpView::GithubFile),
        ] {
            for (pane_name, pane) in [
                ("List", HelpPane::List),
                ("Show", HelpPane::Show),
                ("Status", HelpPane::Status),
            ] {
                let text = help_text(&Keymap::default(), view, pane);
                for key in [":", "V"] {
                    assert!(
                        text.lines()
                            .any(|line| line.split_whitespace().next() == Some(key)),
                        "{name} {pane_name} help omits {key}"
                    );
                }
            }
        }
    }

    #[test]
    fn help_wraps_and_scrolls_every_description_without_moving_the_underlying_view() {
        use crossterm::event::{MouseEvent, MouseEventKind};
        let mut app = App::new(vec![commit("underlying commit", 1)]);
        let press =
            |code, app: &mut App| handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), app);
        let wheel = |kind, app: &mut App| {
            let event = MouseEvent {
                kind,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            };
            handle(Event::Mouse(event), app);
        };
        press(KeyCode::Char('h'), &mut app);
        let mut terminal = Terminal::new(TestBackend::new(74, 18)).unwrap();
        let mut contents = Vec::new();
        loop {
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            assert!(app.help_scroll.maximum > 0);
            // The popup fills 70x16, centered within this 74x18 terminal.
            // Take the interior rows that earlier offsets didn't show, so
            // every wrapped line is read once.
            for line in contents.len()..app.help_scroll.offset + 14 {
                let y = (2 + line - app.help_scroll.offset) as u16;
                contents.push(
                    (3..71)
                        .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                        .collect::<String>(),
                );
            }
            if app.help_scroll.offset == app.help_scroll.maximum {
                break;
            }
            wheel(MouseEventKind::ScrollDown, &mut app);
        }
        let normalize = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(
            normalize(&contents.join("\n")),
            // The cursor's row also offers to add a key, and to explain.
            normalize(&help_text(&app.keys, HelpView::Log, HelpPane::List)).replacen(
                "↑/k previous",
                "↑/k + previous ?",
                1
            )
        );
        assert_eq!(app.selected, 0);
        assert_eq!(app.mode, Mode::Log);
        let bottom = app.help_scroll.offset;
        wheel(MouseEventKind::ScrollUp, &mut app);
        assert_eq!(app.help_scroll.offset, bottom.saturating_sub(3));
        press(KeyCode::Home, &mut app);
        assert_eq!(app.help_scroll.offset, 0);
        press(KeyCode::PageDown, &mut app);
        assert_eq!(app.help_scroll.offset, app.help_scroll.height);
        press(KeyCode::PageUp, &mut app);
        assert_eq!(app.help_scroll.offset, 0);
        press(KeyCode::End, &mut app);
        assert_eq!(app.help_scroll.offset, bottom);
        press(KeyCode::Esc, &mut app);
        assert!(app.help.is_none());
        press(KeyCode::Char('h'), &mut app);
        assert_eq!(app.help_scroll.offset, 0);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        press(KeyCode::End, &mut app);
        terminal = Terminal::new(TestBackend::new(200, 80)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(
            app.help_scroll.maximum, 0,
            "use available space when everything fits"
        );
        assert_eq!(app.help_scroll.offset, 0);
        for (width, height) in [(12, 4), (1, 2), (0, 0)] {
            terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        }
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn file_help_explains_how_to_enable_line_history() {
        use crate::log_format::Field;

        let mut app = App::new(Vec::new());
        app.history = History::Blame;
        app.open_help();
        for field in Field::ATTRIBUTION {
            app.log_format.toggle(field);
        }
        let mut terminal = Terminal::new(TestBackend::new(100, 32)).unwrap();
        let render = |app: &mut App, terminal: &mut Terminal<TestBackend>| {
            terminal.draw(|frame| draw(frame, app)).unwrap();
            terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };
        let file_help = render(&mut app, &mut terminal);
        assert!(file_help.contains("show author; enable line history"));
        assert!(file_help.contains("previous line"));
        assert!(file_help.contains("pan source text left"));
        assert!(file_help.contains("toggle line wrapping"));
        for unavailable in [
            // As listed, unlike in the footer.
            "Enter  ",
            "Shift-←",
            "Tab",
            "before this commit",
            "(Show)",
            "Show/Status",
        ] {
            assert!(!file_help.contains(unavailable), "{unavailable}");
        }
        for field in Field::ATTRIBUTION {
            app.log_format.toggle(field);
            let blame_help = render(&mut app, &mut terminal);
            assert!(blame_help.contains("previous commit chunk"));
            assert!(blame_help.contains("blame the file before this commit"));
            app.log_format.toggle(field);
            assert_eq!(render(&mut app, &mut terminal), file_help);
        }
    }

    #[test]
    fn filters_that_match_every_commit_keep_the_newest() {
        // Nested merges hidden by the merge filter still draw junctions,
        // but those can't be selected.
        let base = commit("fix: base", 1);
        let mut outer = commit("Merge outer", 1);
        let mut rows = Vec::new();
        for name in ["left", "right"] {
            let first = commit(&format!("fix: {name} first"), 1);
            let second = commit(&format!("fix: {name} second"), 1);
            let mut merge = commit(&format!("Merge {name}"), 1);
            // Separate roots leave no branch point exempt from filtering.
            merge.parents = vec![first.hash.clone(), second.hash.clone()];
            outer.parents.push(merge.hash.clone());
            rows.extend([merge, second, first]);
        }
        rows.insert(0, outer);
        rows.push(base);
        let mut app = App::new(rows);
        app.apply_log_action(LogAction::Merges);
        app.apply_log_action(LogAction::Type("fix".into()));
        let shown: Vec<_> = (0..app.commits.len())
            .filter(|&i| app.log_folds.visible(i))
            .collect();
        assert_eq!(shown, [0]);
        assert_eq!(app.selected, 0);
        let mut terminal = Terminal::new(TestBackend::new(60, 10)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(screen.contains("Merge outer"), "{screen}");
    }

    #[test]
    fn filters_keep_folded_merges_that_stand_in_for_their_history() {
        for action in [LogAction::Merges, LogAction::Type("chore".into())] {
            let mut merge = commit("chore: folded merge", 1);
            let mut side = commit("fix: side", 1);
            let mut main = commit("feat: main", 1);
            let base = commit("base", 1);
            merge.parents = vec![main.hash.clone(), side.hash.clone()];
            main.parents = vec![base.hash.clone()];
            side.parents = vec![base.hash.clone()];
            let mut app = App::new(vec![merge, side, main, base]);
            app.apply_log_action(LogAction::Fold);
            assert!(!app.log_folds.visible(1));
            app.apply_log_action(action);
            assert!(app.log_folds.visible(0));
            assert_eq!(app.log_folds.hidden_count(), 0);
            assert_eq!(app.selected, 0);
            let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            let screen: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect();
            assert!(screen.contains("chore: folded merge"));
            assert!(screen.contains("1 merged commit"));
            // The stand-in's type is already hidden, so `t` has nothing to hide.
            let hidden_types = app.log_folds.hidden_types.clone();
            assert_eq!(
                screen.contains("[t hide chore]"),
                !hidden_types.contains("chore")
            );
            if hidden_types.contains("chore") {
                app.apply_log_action(LogAction::HideSelectedType);
                assert_eq!(app.log_folds.hidden_types, hidden_types);
            }
            // Expanding reveals the side history and applies the filter.
            app.apply_log_action(LogAction::Fold);
            assert!(!app.log_folds.visible(0));
            assert!(app.log_folds.visible(1));
            assert_eq!(app.log_folds.hidden_count(), 1);
            assert_eq!(app.selected, 1);
        }
    }

    #[test]
    fn ascii_routing_rows_belong_to_the_preceding_commit() {
        let mut merge = commit("merge", 1);
        let mut side = commit("side", 1);
        let mut main = commit("main", 1);
        let base = commit("base", 1);
        merge.parents = vec![main.hash.clone(), side.hash.clone()];
        main.parents = vec![base.hash.clone()];
        side.parents = vec![base.hash.clone()];
        side.graph = vec!["|\\".into(), "| * ".into()];
        let mut app = App::new(vec![merge, side, main, base]);
        app.log_folds.ascii_graph = true;
        let mut terminal = Terminal::new(TestBackend::new(60, 10)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert_eq!(app.visible_log_rows[..3], [Some(0), Some(0), Some(1)]);
        let y = app.log_row_origin;
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, y + 1)].bg, dark_gray_background());
        assert_eq!(buffer[(0, y + 2)].bg, Color::Reset);
    }

    #[test]
    fn hidden_merges_keep_noninteractive_graph_junctions_for_both_filters() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        for action in [LogAction::Merges, LogAction::Type("chore".into())] {
            let mut merge = commit("chore: hidden merge text", 1);
            let mut side = commit("fix: side", 1);
            let mut main = commit("feat: main", 1);
            let base = commit("base", 1);
            merge.parents = vec![main.hash.clone(), side.hash.clone()];
            main.parents = vec![base.hash.clone()];
            side.parents = vec![base.hash.clone()];
            let mut app = App::new(vec![merge, side, main, base]);
            app.apply_log_action(action);
            assert_eq!(app.selected, 1);
            assert!(!app.log_folds.visible(0));
            assert!(!app.log_folds.graph_visible(0));
            assert!(app.log_folds.graph(0, &app.commits[0]).is_empty());
            let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            let row = |y| {
                (0..100)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            };
            assert!(row(app.log_row_origin).contains('├'));
            let screen: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect();
            assert!(!screen.contains("hidden merge text"));
            assert!((app.log_row_origin..11).all(|y| !row(y).contains('·')));
            assert!(screen.contains("fix: side") && screen.contains("feat: main"));
            assert!(screen.contains('╯') || screen.contains('╮'));
            assert_eq!(app.visible_log_rows[0], None);
            handle(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 0,
                    row: app.log_row_origin,
                    modifiers: KeyModifiers::NONE,
                }),
                &mut app,
            );
            assert_eq!(app.selected, 1);
            assert_eq!(app.mode, Mode::Log);
            app.top();
            assert_eq!(app.selected, 1);
            app.move_by(1, 1);
            assert_eq!(app.selected, 2);
            terminal.resize(Rect::new(0, 0, 100, 4)).unwrap();
            app.bottom();
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            assert!(app.visible_log_rows.contains(&Some(3)));
            app.apply_log_action(LogAction::Reset);
            assert!(app.log_folds.visible(0));
        }
    }

    #[test]
    fn merge_filter_keeps_branch_history_and_combines_with_types() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut merge = commit("test: merge", 1);
        let mut plain_merge = commit("Merge topic", 1);
        let side = commit("test: side", 1);
        let main = commit("feat: main", 1);
        merge.parents = vec![plain_merge.hash.clone(), side.hash.clone()];
        plain_merge.parents = vec![main.hash.clone(), side.hash.clone()];
        let mut app = App::new(vec![merge, plain_merge, side, main]);
        let mut terminal = Terminal::new(TestBackend::new(120, 10)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let button = app
            .type_buttons
            .iter()
            .find(|(_, a)| *a == LogAction::Merges)
            .unwrap()
            .0;
        handle(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: button.x,
                row: button.y,
                modifiers: KeyModifiers::NONE,
            }),
            &mut app,
        );
        assert!(app.log_folds.hide_merges);
        assert_eq!(app.selected, 2);
        assert_eq!(app.log_folds.hidden_count(), 2);
        assert!(app.log_folds.visible(2) && app.log_folds.visible(3));
        app.search = Some("Merge topic".into());
        app.next_match(false);
        assert_eq!(app.selected, 2);
        app.apply_log_action(LogAction::HideSelectedType);
        // Side forks only into hidden merges, so no shown lanes need it.
        assert_eq!(app.log_folds.hidden_count(), 3);
        assert_eq!(app.selected, 3);
        app.replace_commits(app.commits.clone());
        assert!(app.log_folds.hide_merges);
        assert_eq!(app.log_folds.hidden_count(), 3);
        handle(
            Event::Key(KeyEvent::new(KeyCode::Char('M'), KeyModifiers::NONE)),
            &mut app,
        );
        assert!(!app.log_folds.hide_merges);
        assert!(!app.log_folds.visible(0)); // Type filter still applies.
        assert!(app.log_folds.visible(1));
        assert_eq!(app.log_folds.hidden_count(), 2);
        handle(
            Event::Key(KeyEvent::new(KeyCode::Char('M'), KeyModifiers::NONE)),
            &mut app,
        );
        handle(
            Event::Key(KeyEvent::new(KeyCode::Char('T'), KeyModifiers::NONE)),
            &mut app,
        );
        assert!(!app.log_folds.hide_merges);
        assert_eq!(app.log_folds.hidden_count(), 0);
        assert!((0..4).all(|i| app.log_folds.visible(i)));
    }

    #[test]
    fn type_filter_mouse_keyboard_search_and_refresh() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut app = App::new(vec![
            commit("tests #234(failing): reproduce", 1),
            commit("feat: feature", 1),
            commit("test: coverage", 1),
            commit("ordinary", 1),
        ]);
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let click = |app: &mut App, rect: Rect| {
            handle(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: rect.x,
                    row: rect.y,
                    modifiers: KeyModifiers::NONE,
                }),
                app,
            )
        };
        assert_eq!(app.type_buttons[0].1, LogAction::Type("test".into()));
        let button = app.type_buttons[0].0;
        assert_eq!(button.y, 0);
        let origin = app.log_row_origin;
        let rows = app.visible_log_rows.clone();
        app.selected = 3; // Untyped selection must not move the history.
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert_eq!(app.log_row_origin, origin);
        assert_eq!(app.visible_log_rows, rows);
        assert!(app.type_buttons.is_empty());
        app.selected = 0;
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        click(&mut app, button);
        assert_eq!(app.selected, 1);
        app.move_by(1, 1);
        assert_eq!(app.selected, 3);
        app.top();
        assert_eq!(app.selected, 1);
        app.search = Some("coverage".into());
        app.next_match(false);
        assert_eq!(app.selected, 1);
        let mut refreshed = app.commits.clone();
        refreshed.insert(0, commit("tests #233 #234: newly arrived", 1));
        app.replace_commits(refreshed);
        assert_eq!(app.selected, 2);
        assert!(!app.log_folds.visible(0));
        assert_eq!(app.log_folds.hidden_count(), 3);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(screen.contains("Hiding 3 commits"));
        assert_eq!(app.log_row_origin, origin);
        assert!(app.type_buttons.iter().all(|(rect, _)| rect.y == 0));
        assert!(!screen.contains("newly arrived"));
        let button = app
            .type_buttons
            .iter()
            .find(|(_, kind)| *kind == LogAction::Type("test".into()))
            .unwrap()
            .0;
        click(&mut app, button);
        assert!(app.log_folds.hidden_types.is_empty());
        assert_eq!(app.log_folds.hidden_count(), 0);
        app.top();
        handle(
            Event::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE)),
            &mut app,
        );
        assert!(!app.log_folds.visible(0));
        handle(
            Event::Key(KeyEvent::new(KeyCode::Char('T'), KeyModifiers::NONE)),
            &mut app,
        );
        assert!(app.log_folds.visible(0));
    }

    #[test]
    fn log_hint_keeps_help_and_quit_visible_on_narrow_terminals() {
        let mut app = App::new(vec![commit("subject", 1)]);
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        let hint: String = (0..80).map(|x| buffer[(x, 7)].symbol()).collect();
        assert!(hint.contains("h help") && hint.contains("q quit"), "{hint}");
    }

    #[test]
    fn merge_disclosure_replaces_the_graph_node_without_shifting_fields() {
        for (graph, column) in [("\x1b[32m*\x1b[m ", 0), ("| \x1b[32m*\x1b[m ", 2)] {
            let mut entry = commit("merge subject", 1);
            entry.graph = vec!["|\\ ".into(), graph.into()];
            let side = commit("side", 1);
            let side_hash = side.hash.clone();
            let mut app = App::new(vec![entry, side]);
            app.log_folds.ascii_graph = true;
            let mut terminal = Terminal::new(TestBackend::new(100, 8)).unwrap();
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let before = terminal.backend().buffer().clone();
            // The side commit is the oldest row, so its parent bounds the
            // ancestry and cannot lead back to it.
            app.commits[0].parents = vec!["first".into(), side_hash];
            app.commits[1].parents = vec!["first".into()];
            app.log_folds.refresh(&app.commits).unwrap();
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let after = terminal.backend().buffer();
            assert_eq!(before[(column, 2)].symbol(), "*");
            assert_eq!(after[(column, 2)].symbol(), "▼");
            assert_eq!(before[(column, 2)].style(), after[(column, 2)].style());
            // The header now offers the merge filter; history stays aligned.
            assert!(app
                .type_buttons
                .iter()
                .any(|(_, action)| *action == LogAction::Merges));
            for y in 1..8 {
                for x in 0..100 {
                    if (x, y) != (column, 2) {
                        assert_eq!(before[(x, y)], after[(x, y)], "cell {x},{y}");
                    }
                }
            }
        }
    }

    #[test]
    fn comparison_merges_show_fold_markers() {
        for ascii_graph in [false, true] {
            let mut merge = commit("merge", 1);
            let mut side = commit("side", 1);
            let mut main = commit("main", 1);
            let base = commit("base", 1);
            merge.parents = vec![main.hash.clone(), side.hash.clone()];
            side.parents = vec![base.hash.clone()];
            main.parents = vec![base.hash.clone()];
            merge.graph_node = '<';
            merge.graph = vec!["<   ".into()];
            let mut app = App::new(vec![merge, side, main, base]);
            app.log_folds.ascii_graph = ascii_graph;
            app.log_folds.refresh(&app.commits).unwrap();
            let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            let y = app.log_row_origin;
            assert_eq!(terminal.backend().buffer()[(0, y)].symbol(), "▼");
            app.apply_log_action(LogAction::Fold);
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            assert_eq!(terminal.backend().buffer()[(0, y)].symbol(), "▶");
        }
    }

    #[test]
    fn unicode_merge_nodes_and_routing_rows_keep_selection_and_folds() {
        let mut merge = commit("merge", 1);
        let mut side = commit("side", 1);
        let mut main = commit("main", 1);
        let base = commit("base", 1);
        merge.parents = vec![main.hash.clone(), side.hash.clone()];
        side.parents = vec![base.hash.clone()];
        main.parents = vec![base.hash.clone()];
        let mut app = App::new(vec![merge, side, main, base]);
        app.log_folds.refresh(&app.commits).unwrap();
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let y = app.log_row_origin;
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, y)].symbol(), "▼");
        assert_eq!(buffer[(1, y)].symbol(), "─");
        assert_eq!(buffer[(2, y)].symbol(), "╮");
        assert_eq!(buffer[(2, y + 1)].symbol(), "●");
        assert_eq!(buffer[(0, y + 3)].symbol(), "├");
        assert_eq!(buffer[(2, y + 3)].symbol(), "╯");
        assert_eq!(buffer[(4, y)].symbol(), "m");
        assert_eq!(buffer[(4, y + 1)].symbol(), "s");
        assert_eq!(app.visible_log_rows[1], Some(1));
        handle(
            Event::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: 2,
                row: y + 1,
                modifiers: KeyModifiers::NONE,
            }),
            &mut app,
        );
        assert_eq!(app.selected, 1);
        assert_eq!(app.mode, Mode::Log);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert_eq!(app.visible_log_rows[3], Some(2));
        assert_eq!(terminal.backend().buffer()[(0, y + 3)].bg, Color::Reset);
        handle(
            Event::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: 2,
                row: y + 3,
                modifiers: KeyModifiers::NONE,
            }),
            &mut app,
        );
        assert_eq!(app.selected, 2);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, y + 2)].bg, dark_gray_background());
        assert_eq!(buffer[(0, y + 3)].bg, dark_gray_background());
        assert_eq!(buffer[(0, y + 4)].bg, Color::Reset);
        app.selected = 0;
        app.apply_log_action(LogAction::Fold);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert_eq!(terminal.backend().buffer()[(0, y)].symbol(), "▶");
        assert!(!app.log_folds.visible(1));
        app.apply_log_action(LogAction::Fold);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert_eq!(terminal.backend().buffer()[(2, y + 1)].symbol(), "●");
        terminal.resize(Rect::new(0, 0, 20, 4)).unwrap();
        app.bottom();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert!(app.visible_log_rows.contains(&Some(3)));
    }

    #[test]
    fn reversed_log_draws_the_graph_upside_down() {
        use crate::git::tests::{git, CurrentDirGuard, TestDirectory};
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-qb", "main"]);
        let commit = |subject: &str| git(&["commit", "-q", "--allow-empty", "-m", subject]);
        commit("base");
        git(&["checkout", "-qb", "side"]);
        commit("side one");
        commit("side two");
        git(&["checkout", "-q", "main"]);
        commit("main");
        git(&["merge", "-q", "--no-ff", "-m", "merge", "side"]);
        commit("tip");
        // Git refuses to draw a graph in reverse.
        let mut app = App::new(crate::git::load_log(&["--reverse".into()]).unwrap());
        app.refresh_log_folds();
        let graph = |app: &App| {
            let mut lines = Vec::new();
            for (index, commit) in app.commits.iter().enumerate() {
                let rows = app.log_folds.display_graph(index, commit);
                for (part, row) in rows.iter().enumerate() {
                    let mut line = ansi::plain(row);
                    if app.log_folds.node_part(part, rows.len()) {
                        line.push_str(&commit.subject);
                    }
                    lines.push(line.trim_end().to_owned());
                }
            }
            lines
        };
        assert_eq!(
            graph(&app),
            [
                "• base",
                "├─╮",
                "• │ main",
                "│ • side one",
                "│ • side two",
                "●─╯ merge",
                "• tip"
            ]
        );
        app.log_folds.ascii_graph = true;
        app.refresh_log_folds();
        assert_eq!(
            graph(&app),
            [
                ". base",
                "|\\",
                ". | main",
                "| . side one",
                "| . side two",
                "|/",
                "*   merge",
                ". tip"
            ]
        );
        // Routes lead the commit below them to its parents, so select with it.
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let main = app.commits.iter().position(|c| c.subject == "main");
        assert_eq!(app.visible_log_rows[1..3], [main, main]);
    }

    fn commit(subject: &str, graph_rows: usize) -> Commit {
        Commit {
            kind: CommitKind::Revision,
            annotation: None,
            parents: Vec::new(),
            diff_args: Vec::new(),
            hash: subject.repeat(40).chars().take(40).collect(),
            short_hash: subject.to_owned(),
            decorations: Default::default(),
            author: String::new(),
            author_email: String::new(),
            author_date: String::new(),
            collaborators: crate::git::Collaborators::default(),
            subject: subject.to_owned(),
            graph: vec!["* ".to_owned(); graph_rows],
            traversal: crate::git::Traversal::default(),
            graph_node: '*',
            forks: Vec::new(),
        }
    }

    #[test]
    fn fixup_matching_rejects_ambiguous_newer_and_synthetic_targets() {
        use crate::fixups::{resolve, Target};
        let mut synthetic = commit("working", 1);
        synthetic.kind = CommitKind::WorkingTree;
        let commits = vec![
            commit("fixup! duplicate", 1),
            commit("duplicate", 1),
            commit("duplicate", 1),
            commit("newer", 1),
            commit("fixup! newer", 1),
            commit("squash! feat: 界", 1),
            commit("amend! feat: 界", 1),
            commit("feat: 界", 1),
            commit("fixup! working", 1),
            synthetic,
        ];
        let targets = resolve(&commits, None);
        assert_eq!(targets[0], Some(Target::Ambiguous));
        assert_eq!(targets[4], Some(Target::Missing));
        assert_eq!(targets[5], Some(Target::Commit(7)));
        assert_eq!(targets[6], Some(Target::Commit(7)));
        assert_eq!(targets[8], Some(Target::Missing));
        let mut app = App::new(commits);
        app.refresh_log_folds();
        app.log_format = crate::log_format::LogFormat::parse("%s").unwrap();
        let mut terminal = Terminal::new(TestBackend::new(80, 14)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("fixup! → ambiguous duplicate"));
        assert!(screen.contains("fixup! → missing newer"));
        assert!(app
            .visible_log_links
            .iter()
            .all(|(_, link)| link.target == 7));
    }

    #[test]
    fn fixup_links_follow_display_columns_and_restore_selection_and_filters() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        for format in [None, Some("界 %an (%s) %s")] {
            for width in [30, 120] {
                let mut fixup = commit("fixup! feat: café", 1);
                fixup.short_hash = "1234567".into();
                fixup.author = "界 Alice".into();
                let mut target = commit("feat: café", 1);
                target.short_hash = "abcdef0".into();
                fixup.parents = vec![target.hash.clone()];
                let mut app = App::new(vec![fixup, target]);
                app.refresh_log_folds();
                if let Some(format) = format {
                    app.log_format = crate::log_format::LogFormat::parse(format).unwrap();
                }
                app.apply_log_action(LogAction::Type("feat".into()));
                assert!(!app.log_folds.visible(1));
                let mut terminal = Terminal::new(TestBackend::new(width, 8)).unwrap();
                terminal.draw(|frame| draw(frame, &mut app)).unwrap();
                if app.visible_log_links.is_empty() {
                    assert_eq!(width, 30); // Target hash was clipped entirely.
                    continue;
                }
                for (rect, link) in &app.visible_log_links {
                    assert_eq!(link.target, 1);
                    let visible: String = rect
                        .positions()
                        .map(|position| {
                            let cell = &terminal.backend().buffer()[position];
                            assert!(cell.modifier.contains(Modifier::UNDERLINED));
                            cell.symbol().to_owned()
                        })
                        .collect();
                    assert!("abcdef0".starts_with(&visible), "{visible}");
                }
                if width == 120 {
                    let screen: String = terminal
                        .backend()
                        .buffer()
                        .content
                        .iter()
                        .map(|cell| cell.symbol())
                        .collect();
                    assert!(screen.contains("fixup! → abcdef0 feat: café"));
                }
                let (rect, _) = app.visible_log_links[0];
                handle(
                    Event::Mouse(MouseEvent {
                        kind: MouseEventKind::Down(MouseButton::Left),
                        column: rect.x,
                        row: rect.y,
                        modifiers: KeyModifiers::NONE,
                    }),
                    &mut app,
                );
                assert_eq!(app.mode, Mode::Log);
                assert_eq!(app.selected, 1);
                assert!(app.log_folds.visible(1));
                terminal.draw(|frame| draw(frame, &mut app)).unwrap();
                let source_row = app
                    .visible_log_rows
                    .iter()
                    .position(|index| *index == Some(0))
                    .unwrap();
                assert_eq!(
                    terminal.backend().buffer()[(0, app.log_row_origin + source_row as u16)].bg,
                    Color::Reset
                );
                handle(
                    Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)),
                    &mut app,
                );
                assert_eq!(app.selected, 0);
                assert!(!app.log_folds.visible(1));
                assert!(!app.has_reference_back());
            }
        }
    }

    #[test]
    fn returning_from_a_clicked_fixup_link_selects_its_row() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut app = App::new(vec![
            commit("fixup! feat: x", 1),
            commit("test: y", 1),
            commit("feat: x", 1),
        ]);
        app.refresh_log_folds();
        app.selected = 1;
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let (rect, _) = app.visible_log_links[0];
        handle(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: rect.x,
                row: rect.y,
                modifiers: KeyModifiers::NONE,
            }),
            &mut app,
        );
        assert_eq!(app.selected, 2);
        app.reference_back();
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn returning_from_a_fixup_target_keeps_later_filter_changes() {
        let mut app = App::new(vec![
            commit("fixup! feat: x", 1),
            commit("test: y", 1),
            commit("feat: x", 1),
        ]);
        app.refresh_log_folds();
        app.follow_fixup(LogLink { from: 0, target: 2 });
        app.apply_log_action(LogAction::Type("test".into()));
        assert!(!app.log_folds.visible(1));
        app.reference_back();
        assert_eq!(app.selected, 0);
        assert!(!app.log_folds.visible(1));
    }

    #[test]
    fn returning_from_a_fixup_target_keeps_filters_cleared_since() {
        let mut app = App::new(vec![commit("fixup! feat: x", 1), commit("feat: x", 1)]);
        app.refresh_log_folds();
        app.apply_log_action(LogAction::Type("feat".into()));
        app.follow_fixup(LogLink { from: 0, target: 1 });
        app.apply_log_action(LogAction::Reset);
        app.reference_back();
        assert!(app.log_folds.hidden_types.is_empty());
        assert!(app.log_folds.visible(1));
    }

    #[test]
    fn search_finds_fixup_target_hashes_it_highlights() {
        let mut fixup = commit("fixup! feat: side", 1);
        fixup.hash = "1234567".repeat(6);
        fixup.short_hash = "1234567".into();
        let mut target = commit("feat: side", 1);
        target.short_hash = "abcdef0".into();
        let mut app = App::new(vec![fixup, target]);
        app.refresh_log_folds();
        let key =
            |app: &mut App, code| handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), app);
        key(&mut app, KeyCode::Char('/'));
        for c in "abcdef0".chars() {
            key(&mut app, KeyCode::Char(c));
        }
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.selected, 1);
        key(&mut app, KeyCode::Char('n'));
        assert_eq!(app.selected, 0, "the fixup row shows the target's hash");

        // The inserted hash must not hide the fixup's own subject.
        app.selected = 1;
        app.search_match = None;
        key(&mut app, KeyCode::Char('/'));
        for c in "fixup! feat".chars() {
            key(&mut app, KeyCode::Char(c));
        }
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.selected, 0, "the fixup's subject matches as written");
        let mut terminal = Terminal::new(TestBackend::new(80, 6)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let y = app.log_row_origin
            + app
                .visible_log_rows
                .iter()
                .position(|index| *index == Some(0))
                .unwrap() as u16;
        let marked: String = (0..80)
            .map(|x| &terminal.backend().buffer()[(x, y)])
            .filter(|cell| cell.bg == Color::Yellow)
            .map(|cell| cell.symbol())
            .collect();
        assert_eq!(marked, "fixup! → abcdef0 feat: side");
    }

    #[test]
    fn multiple_fixups_highlight_only_related_hashes_and_reveal_folded_targets() {
        let mut fixup = commit("fixup! feat: side", 1);
        let mut another = commit("fixup! feat: side", 1);
        another.hash = "another".repeat(6);
        let mut merge = commit("merge", 1);
        let mut target = commit("feat: side", 1);
        let mut main = commit("main", 1);
        let base = commit("base", 1);
        fixup.parents = vec![another.hash.clone()];
        another.parents = vec![merge.hash.clone()];
        merge.parents = vec![main.hash.clone(), target.hash.clone()];
        target.parents = vec![base.hash.clone()];
        main.parents = vec![base.hash.clone()];
        let mut commits = vec![fixup, another, merge, target, main, base];
        for (index, commit) in commits.iter_mut().enumerate() {
            commit.short_hash = format!("{:07x}", index + 1);
        }
        let mut app = App::new(commits);
        app.log_folds.start_collapsed = true;
        app.refresh_log_folds();
        assert!(!app.log_folds.visible(3));
        app.follow_fixup(LogLink { from: 0, target: 3 });
        assert!(app.log_folds.visible(3));
        let mut terminal = Terminal::new(TestBackend::new(120, 12)).unwrap();
        for selection in [0, 1, 3] {
            app.selected = selection;
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let buffer = terminal.backend().buffer();
            let mut checked_hashes = 0;
            for (row, index) in app.visible_log_rows.iter().enumerate() {
                let Some(index) = *index else { continue };
                let y = app.log_row_origin + row as u16;
                let selected = index == selection;
                assert_eq!(
                    buffer[(0, y)].bg,
                    if selected {
                        dark_gray_background()
                    } else {
                        Color::Reset
                    }
                );
                assert_eq!(buffer[(0, y)].modifier.contains(Modifier::BOLD), selected);
                let text: String = (0..120).map(|x| buffer[(x, y)].symbol()).collect();
                // Routing rows carry graph edges without commit metadata.
                let Some(start) = text.find(&app.commits[index].short_hash) else {
                    continue;
                };
                checked_hashes += 1;
                let x = Span::raw(&text[..start]).width() as u16;
                let hash = &buffer[(x, y)];
                let related = if selection == 3 {
                    index < 2
                } else {
                    index == 3
                };
                assert_eq!(
                    hash.fg,
                    if related {
                        Color::LightCyan
                    } else {
                        Color::Yellow
                    }
                );
                assert_eq!(hash.modifier.contains(Modifier::BOLD), selected || related);
            }
            assert_eq!(checked_hashes, app.commits.len());
            assert_eq!(app.visible_log_links.len(), 2);
            assert!(app
                .visible_log_links
                .iter()
                .all(|(_, link)| link.target == 3));
        }
    }

    #[test]
    fn status_footer_shows_app_messages() {
        let mut terminal = Terminal::new(TestBackend::new(80, 6)).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Status;
        app.status_view = Some(crate::status::StatusView::default());
        app.status = Some("Watch refresh failed: boom".to_owned());
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let footer: String = (0..80)
            .map(|x| terminal.backend().buffer()[(x, 5)].symbol())
            .collect();
        assert!(footer.starts_with("Watch refresh failed: boom"), "{footer}");
    }
    #[test]
    fn inline_summary_folder_buttons_include_wide_characters_without_extra_rows() {
        use crate::summary_paths::Target;
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_stat = true;
        for path in ["界/test/one.go", "界/test/two.go", "other/three.go"] {
            app.show_text.push_str(&format!(
                "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -0,0 +1 @@\n+added\n"
            ));
        }
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.show_rows.len(), 4);
        assert_eq!(app.show_row_origin, 1);
        handle(
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
            &mut app,
        );
        assert_eq!(
            app.show_rows[app.show_cursor]
                .path
                .as_ref()
                .unwrap()
                .focused(&app.summary_cursor),
            Some(&Target::Directory("界/test/".as_bytes().to_vec()))
        );
        handle(
            Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
            &mut app,
        );
        assert_eq!(
            app.show_rows[app.show_cursor]
                .path
                .as_ref()
                .unwrap()
                .focused(&app.summary_cursor),
            Some(&Target::File)
        );
        let (rect, _, _) = app
            .visible_show_paths
            .iter()
            .find(|(_, index, target)| {
                *index == 1 && *target == Target::Directory("界/test/".as_bytes().to_vec())
            })
            .unwrap();
        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 3,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        });
        handle(click.clone(), &mut app);
        assert_eq!(
            app.show_rows.len(),
            4,
            "the first click only focuses the folder"
        );
        assert_eq!(
            app.show_rows[app.show_cursor]
                .path
                .as_ref()
                .unwrap()
                .focused(&app.summary_cursor),
            Some(&Target::Directory("界/test/".as_bytes().to_vec()))
        );
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.show_cursor, 1);
        assert_eq!(
            app.show_offset, 0,
            "focusing a visible component must not move it away from the pointer"
        );
        handle(click, &mut app);
        assert_eq!(app.show_rows.len(), 3);
        assert_eq!(
            app.show_rows[app.show_cursor].text,
            "▶ 界/test/ (2 files) | +2 −0"
        );
        assert_eq!(
            app.show_rows.last().unwrap().text,
            " 3 files changed, 3 insertions(+)"
        );
        handle(
            Event::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE)),
            &mut app,
        );
        assert_eq!(
            app.show_rows.last().unwrap().text,
            " 1 file changed, 1 insertion(+) (filtered)"
        );
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(app.file_filter_buttons.iter().any(|(_, category)| *category
            == Some(crate::file_filters::Category::Directory(
                "界/test/".as_bytes().to_vec()
            ))));
    }

    #[test]
    fn show_file_filter_buttons_and_keyboard_share_overlapping_categories() {
        use crate::file_filters::Category;
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_stat = true;
        for path in ["one.go", "one_test.go", "file.界"] {
            app.show_text.push_str(&format!(
                "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -0,0 +1 @@\n+added\n"
            ));
        }
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.show_row_origin, 1);
        assert!(!app.file_filter_buttons.is_empty());
        assert!(app
            .file_filter_buttons
            .iter()
            .all(|(rect, _)| rect.y == 0 && rect.x >= app.show_tab_end));
        let click = |app: &mut App, category: Option<Category>| {
            let (rect, _) = app
                .file_filter_buttons
                .iter()
                .find(|(_, current)| *current == category)
                .unwrap();
            // Include the second cell of a wide category label in its hitbox.
            let column = rect.x
                + if category == Some(Category::Extension("界".as_bytes().to_vec())) {
                    3
                } else {
                    rect.width - 1
                };
            let row = rect.y;
            handle(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column,
                    row,
                    modifiers: KeyModifiers::NONE,
                }),
                app,
            );
        };
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.summary && row.text.contains("one_test.go"))
            .unwrap();
        handle(
            Event::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE)),
            &mut app,
        );
        assert_eq!(
            app.show_rows.last().unwrap().text,
            " 2 files changed, 2 insertions(+) (filtered)"
        );
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        click(&mut app, Some(Category::Extension(b"go".to_vec())));
        assert_eq!(
            app.show_rows.last().unwrap().text,
            " 1 file changed, 1 insertion(+) (filtered)"
        );
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        click(&mut app, Some(Category::GoTests));
        // Revealing the subgroup cannot override a hidden extension.
        assert_eq!(
            app.show_rows.last().unwrap().text,
            " 1 file changed, 1 insertion(+) (filtered)"
        );
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        click(
            &mut app,
            Some(Category::Extension("界".as_bytes().to_vec())),
        );
        assert_eq!(
            app.show_rows[app.show_rows.len() - 2].text,
            " 0 files changed, 0 insertions(+), 0 deletions(-) (filtered)"
        );
        assert!(app
            .show_rows
            .last()
            .unwrap()
            .text
            .starts_with("All files hidden."));
        for (width, height) in [(12, 4), (1, 2)] {
            terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            assert!(app
                .file_filter_buttons
                .iter()
                .all(|(rect, _)| rect.right() <= width));
        }
        handle(
            Event::Key(KeyEvent::new(KeyCode::Char('T'), KeyModifiers::NONE)),
            &mut app,
        );
        assert_eq!(
            app.show_rows.last().unwrap().text,
            " 3 files changed, 3 insertions(+)"
        );
        terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let button = app.code_stats_button.unwrap();
        handle(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: button.x,
                row: button.y,
                modifiers: KeyModifiers::NONE,
            }),
            &mut app,
        );
        assert!(app.code_stats);
        assert_eq!(app.hidden_file_count(), 0);
        handle(
            Event::Key(KeyEvent::new(KeyCode::Char('C'), KeyModifiers::NONE)),
            &mut app,
        );
        assert!(!app.code_stats);
    }

    #[test]
    fn show_switches_summary_units_with_the_key_and_button() {
        use crate::diff_stats::Unit;
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_stat = true;
        app.show_text = "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1,2 +1,2 @@\n-the e\u{301} rule\n+the e\u{301} rule!\n context\n".into();
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.show_rows[0].text, "▶ a | +1 −1");
        let press = |app: &mut App| {
            handle(Event::Key(KeyEvent::from(KeyCode::Char('U'))), app);
            app.settle_code_counts();
        };
        press(&mut app);
        assert_eq!(app.stat_unit, Unit::Words);
        assert_eq!(app.show_rows[0].text, "▶ a | +0 −0");
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let button = app.stat_unit_button.unwrap();
        handle(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: button.x,
                row: button.y,
                modifiers: KeyModifiers::NONE,
            }),
            &mut app,
        );
        app.settle_code_counts();
        assert_eq!(app.stat_unit, Unit::Characters);
        assert_eq!(app.show_rows[0].text, "▶ a | +1 −0");
        assert!(app.show_rows.last().unwrap().text.ends_with("(characters)"));
        press(&mut app);
        assert_eq!(app.stat_unit, Unit::Lines);
        assert_eq!(app.show_rows[0].text, "▶ a | +1 −1");
    }

    #[test]
    fn stat_summary_switches_totals_to_net_when_a_file_hits_the_limit() {
        use crate::diff_stats::Unit;
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_stat = true;
        app.show_text = format!(
            "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-{}\n+{}\n\
             diff --git a/b b/b\n--- a/b\n+++ b/b\n@@ -1 +1 @@\n-old!\n+old\n",
            "a".repeat(600),
            "b".repeat(900)
        );
        app.ensure_show_rows();
        app.set_stat_unit(Unit::Characters);
        app.settle_code_counts();
        assert_eq!(app.show_rows[0].text, "▶ a | net +300");
        assert_eq!(app.show_rows[1].text, "▶ b | +0 −1");
        assert_eq!(
            app.show_rows[2].text,
            " 2 files changed, net +299 (characters)"
        );
    }

    #[test]
    fn stat_view_renders_compact_summaries_and_keeps_expanded_header() {
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_stat = true;
        app.show_text = "message\ndiff --git a/one.rs b/one.rs\n--- a/one.rs\n+++ b/one.rs\n-old\n+new\ndiff --git a/image.bin b/image.bin\nBinary files a/image.bin and b/image.bin differ\n".to_owned();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let row_text = |terminal: &Terminal<TestBackend>, y| {
            (0..60)
                .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
        };
        let origin = app.show_row_origin;
        assert!(row_text(&terminal, origin).starts_with("message"));
        assert!(row_text(&terminal, origin + 1).starts_with("▶ one.rs | +1 −1"));
        assert!(row_text(&terminal, origin + 2).starts_with("▶ image.bin | binary"));
        assert!(row_text(&terminal, origin + 3)
            .starts_with(" 2 files changed, 1 insertion(+), 1 deletion(-)"));
        for (x, color) in [
            (11, Color::Green),
            (12, Color::Green),
            (14, Color::Red),
            (15, Color::Red),
        ] {
            assert_eq!(terminal.backend().buffer()[(x, origin + 1)].fg, color);
            assert_eq!(
                terminal.backend().buffer()[(x, origin + 1)].bg,
                Color::Reset
            );
        }
        app.show_cursor = 1;
        handle(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut app,
        );
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(row_text(&terminal, origin + 1).starts_with("▼ one.rs | +1 −1"));
        assert!(row_text(&terminal, origin + 2).contains("diff --git a/one.rs"));
        assert_eq!(
            terminal.backend().buffer()[(11, origin + 1)].fg,
            Color::Green
        );
        assert_eq!(terminal.backend().buffer()[(14, origin + 1)].fg, Color::Red);
        assert_eq!(
            terminal.backend().buffer()[(11, origin + 1)].bg,
            dark_gray_background()
        );
    }

    #[test]
    fn collaborator_badges_have_distinct_colors_on_selected_rows() {
        for (codex, claude, gemini, others, glyph, color) in [
            (true, false, false, 0, "꩜", Color::Reset),
            (false, true, false, 0, "❋", Color::Rgb(215, 119, 87)),
            (false, false, true, 0, "✦", Color::Rgb(66, 133, 244)),
            (false, false, false, 1, "1", Color::Gray),
            (true, true, false, 0, "2", Color::Gray),
            (false, true, false, 1, "2", Color::Gray),
            (false, false, true, 1, "2", Color::Gray),
        ] {
            let mut c = crate::log_format::tests::commit();
            c.collaborators = crate::git::Collaborators {
                codex,
                claude,
                gemini,
                others,
                ..Default::default()
            };
            let mut app = App::new(vec![c]);
            app.log_format = crate::log_format::LogFormat::parse("%an").unwrap();
            let mut terminal = Terminal::new(TestBackend::new(80, 6)).unwrap();
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            for (glyph, color) in [(glyph, color), ("+", Color::Rgb(160, 160, 160))] {
                let cell = (0..80)
                    .map(|x| &terminal.backend().buffer()[(x, app.log_row_origin)])
                    .find(|cell| cell.symbol() == glyph)
                    .unwrap();
                assert_eq!(cell.fg, color);
                assert_eq!(cell.bg, dark_gray_background());
            }
            assert_eq!(
                (0..80)
                    .filter(
                        |&x| terminal.backend().buffer()[(x, app.log_row_origin)].symbol() == "+"
                    )
                    .count(),
                1
            );
        }
    }

    #[test]
    fn cached_log_columns_follow_history_refresh_and_format_changes() {
        let mut short = crate::log_format::tests::commit();
        short.author_date = "Nov 1".into();
        short.author = "Al".into();
        short.decorations.clear();
        let mut long = short.clone();
        long.hash = "other".into();
        long.author_date = "2026-11-01 15:30".into();
        let mut app = App::new(vec![short.clone(), long]);
        let mut terminal = Terminal::new(TestBackend::new(110, 4)).unwrap();
        let author_column = |app: &mut App, terminal: &mut Terminal<TestBackend>| {
            terminal.draw(|frame| draw(frame, app)).unwrap();
            let text: String = (0..110)
                .map(|x| terminal.backend().buffer()[(x, app.log_row_origin)].symbol())
                .collect();
            text.find("Al").unwrap() - text.find(&app.commits[0].author_date).unwrap_or(0)
        };
        let wide = author_column(&mut app, &mut terminal);
        assert_eq!(author_column(&mut app, &mut terminal), wide);
        app.log_format = crate::log_format::LogFormat::parse("%an %s").unwrap();
        assert_eq!(author_column(&mut app, &mut terminal), 2);
        app.log_format = crate::log_format::LogFormat::default();
        assert_eq!(author_column(&mut app, &mut terminal), wide);
        app.replace_commits(vec![short]);
        assert_eq!(author_column(&mut app, &mut terminal), wide - 11);
        let mut longer = app.commits[0].clone();
        longer.author_date = "2026-11-01 15:30 UTC".into();
        app.replace_commits(vec![longer]);
        assert_eq!(author_column(&mut app, &mut terminal), wide + 4);
    }

    fn reflog_event(hash: &str, date: &str, actor: &str, action: &str) -> Commit {
        let mut commit = crate::log_format::tests::commit();
        commit.hash = hash.into();
        commit.short_hash = hash.into();
        // Reflog must measure update metadata, rather than commit metadata.
        commit.author = "Original author, not the ref updater".into();
        commit.author_date = "Original commit date, not the ref update time".into();
        commit.annotation = Some(crate::git::Annotation::Reflog(crate::git::ReflogEntry {
            reference: "HEAD".into(),
            show_reference: false,
            rebasing: false,
            timestamp: date.into(),
            occurrence: 0,
            updated_at: date.into(),
            actor: actor.into(),
            action: action.into(),
        }));
        commit
    }

    #[test]
    fn reflog_columns_align_update_metadata_across_visible_graph_lanes() {
        let mut commits = vec![
            reflog_event("aaaaaaa", "Nov 1", "Al", "commit: event-0"),
            reflog_event(
                "bbbbbbbbb",
                "2026-11-01 15:06:47",
                "李 e\u{301}",
                "commit: event-1",
            ),
            reflog_event(
                "ccccccc",
                "Nov 1",
                "ExtremelyLongUnbrokenActorNameToExerciseTheLimit",
                "commit: event-2",
            ),
            reflog_event(
                "ddddddd",
                "Nov 1",
                "Margaret Hamilton",
                "commit (initial): event-3",
            ),
        ];
        commits[0].parents = vec![commits[2].hash.clone()];
        commits[1].parents = vec![commits[2].hash.clone()];
        commits[2].parents = vec![commits[3].hash.clone()];
        let mut app = App::new(commits);
        let mut terminal = Terminal::new(TestBackend::new(130, 4)).unwrap();
        for (selected, author_width) in [(0, 4), (3, 32), (0, 4)] {
            app.selected = selected;
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let mut date_head = None;
            for (row, index) in app.visible_log_rows.iter().enumerate() {
                let index = index.unwrap();
                let commit = &app.commits[index];
                let entry = commit.reflog().unwrap();
                let y = app.log_row_origin + row as u16;
                // Use cell coordinates so wide and combining characters do
                // not accidentally count as extra author padding.
                let column = |text: &str| {
                    (0..130 - text.len() as u16)
                        .find(|&x| {
                            text.chars().enumerate().all(|(offset, ch)| {
                                terminal.backend().buffer()[(x + offset as u16, y)].symbol()
                                    == ch.to_string()
                            })
                        })
                        .unwrap()
                };
                let date = column(&entry.updated_at);
                assert_eq!(date, *date_head.get_or_insert(date));
                let actor = date + 20; // The history-wide update date width is 19.
                let action = column(entry.action.split_once(": ").unwrap().0);
                assert_eq!(action, actor + author_width + 1);
                assert_eq!(terminal.backend().buffer()[(date, y)].fg, Color::Gray);
                assert_eq!(terminal.backend().buffer()[(actor, y)].fg, Color::Cyan);
                assert_eq!(
                    terminal.backend().buffer()[(action, y)].fg,
                    Color::Rgb(255, 165, 0)
                );
                let graph_width = Span::raw(crate::ansi::plain(
                    &app.log_folds.display_graph(index, commit)[0],
                ))
                .width();
                assert_eq!(column(&commit.short_hash) as usize, graph_width);
            }
        }
        // Replacing the history also invalidates Reflog's cached date width.
        app.replace_commits(vec![reflog_event(
            "eeeeeee",
            "Nov 2",
            "Al",
            "commit: refreshed",
        )]);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let y = app.log_row_origin;
        let text: String = (0..130)
            .map(|x| terminal.backend().buffer()[(x, y)].symbol())
            .collect();
        assert!(text.contains("Nov 2 Al commit: refreshed"), "{text}");
    }

    #[test]
    fn reflog_fold_controls_follow_hashes_before_column_padding() {
        let mut commits = vec![
            reflog_event(
                "aaaaaaa",
                "Nov 1",
                "Margaret Hamilton",
                "commit (amend): amended",
            ),
            reflog_event("bbbbbbbbb", "Nov 1", "Al", "commit: original"),
            reflog_event("ccccccc", "Nov 1", "Al", "commit (initial): base"),
        ];
        commits[0].parents = vec![commits[2].hash.clone()];
        commits[1].parents = vec![commits[2].hash.clone()];
        let mut app = App::new(commits);
        let mut terminal = Terminal::new(TestBackend::new(130, 6)).unwrap();
        for (step, marker, date_column) in [(0, "▶", 12), (1, "▼", 14), (2, "▶", 12)] {
            if step > 0 {
                app.apply_log_action(LogAction::Fold);
            }
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            for (row, index) in app.visible_log_rows.iter().enumerate() {
                let index = index.unwrap();
                let commit = &app.commits[index];
                let graph = crate::ansi::plain(&app.log_folds.display_graph(index, commit)[0]);
                let y = app.log_row_origin + row as u16;
                let text: String = (0..130)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect();
                // No fold slot separates any hash from its graph. Only the
                // fold header gets a marker, immediately after its hash.
                let prefix = if index == 0 {
                    format!("{graph}{} {marker}", commit.short_hash)
                } else {
                    format!("{graph}{} ", commit.short_hash)
                };
                assert!(text.starts_with(&prefix), "{text}");
                let date = text.find("Nov 1").unwrap();
                assert_eq!(Span::raw(&text[..date]).width(), date_column);
                if index == 0 {
                    let column = (Span::raw(&graph).width() + commit.short_hash.len() + 1) as u16;
                    assert_eq!(terminal.backend().buffer()[(column, y)].symbol(), marker);
                    assert_eq!(terminal.backend().buffer()[(column, y)].fg, Color::Yellow);
                    if marker == "▶" {
                        assert!(text.contains("· 1 earlier version"), "{text}");
                    }
                }
            }
        }
        // Inserting the marker must also preserve shortened-actor search ranges.
        app.search = Some("Hamilton".into());
        app.search_match = Some((Mode::Log, 0));
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let y = app.log_row_origin;
        let text: String = (0..130)
            .map(|x| terminal.backend().buffer()[(x, y)].symbol())
            .collect();
        let actor = text.find("Margaret H.").unwrap();
        let actor = Span::raw(&text[..actor]).width() as u16;
        assert_eq!(terminal.backend().buffer()[(actor, y)].bg, Color::Yellow);
    }

    #[test]
    fn reflog_fold_controls_show_in_formats_without_aligned_hashes() {
        for format in ["%s", "%h %s"] {
            let mut commits = vec![
                reflog_event("aaaaaaa", "Nov 1", "Al", "commit (amend): amended"),
                reflog_event("bbbbbbb", "Nov 1", "Al", "commit: original"),
                reflog_event("ccccccc", "Nov 1", "Al", "commit (initial): base"),
            ];
            commits[0].parents = vec!["ccccccc".into()];
            commits[1].parents = vec!["ccccccc".into()];
            let mut app = App::new(commits);
            app.log_format = crate::log_format::LogFormat::parse(format).unwrap();
            let mut terminal = Terminal::new(TestBackend::new(80, 4)).unwrap();
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let row = |y: u16| -> String {
                (0..80)
                    .map(|x| terminal.backend().buffer()[(x, app.log_row_origin + y)].symbol())
                    .collect()
            };
            let (folded, plain) = (row(0), row(1));
            assert!(folded.contains("▶ "), "{format}: {folded}");
            // Rows without a control keep its slot, aligning their text.
            let column = |row: &str, text| row[..row.find(text).unwrap()].chars().count();
            assert_eq!(
                column(&folded, "commit (amend)"),
                column(&plain, "commit (initial)"),
                "{format}:\n{folded}\n{plain}"
            );
        }
    }

    #[test]
    fn search_prompt_scrolls_and_tracks_the_editing_cursor() {
        use ratatui::backend::Backend;

        let mut app = App::new(Vec::new());
        let mut terminal = Terminal::new(TestBackend::new(6, 4)).unwrap();
        let press = |code, modifiers, app: &mut App| {
            handle(Event::Key(KeyEvent::new(code, modifiers)), app);
        };
        for c in "/界abcde".chars() {
            press(KeyCode::Char(c), KeyModifiers::NONE, &mut app);
        }
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(terminal.backend().buffer()[(0, 3)].symbol(), "/");
        assert_eq!(terminal.backend().buffer()[(1, 3)].symbol(), "b");
        assert_eq!(
            terminal.backend_mut().get_cursor_position().unwrap(),
            (5, 3).into()
        );

        press(KeyCode::Char('a'), KeyModifiers::CONTROL, &mut app);
        press(KeyCode::Right, KeyModifiers::NONE, &mut app);
        press(KeyCode::Delete, KeyModifiers::NONE, &mut app);
        press(KeyCode::Char('x'), KeyModifiers::NONE, &mut app);
        press(KeyCode::Left, KeyModifiers::NONE, &mut app);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(terminal.backend().buffer()[(1, 3)].symbol(), "界");
        assert_eq!(terminal.backend().buffer()[(3, 3)].symbol(), "x");
        assert_eq!(
            terminal.backend_mut().get_cursor_position().unwrap(),
            (3, 3).into()
        );

        press(KeyCode::Char('e'), KeyModifiers::CONTROL, &mut app);
        press(KeyCode::Char('!'), KeyModifiers::NONE, &mut app);
        press(KeyCode::Enter, KeyModifiers::NONE, &mut app);
        assert_eq!(app.search.as_ref().map(AsRef::as_ref), Some("界xbcde!"));
    }

    #[test]
    fn search_prompt_keeps_a_wide_character_at_the_cursor_visible() {
        use ratatui::backend::Backend;

        let mut app = App::new(Vec::new());
        let mut terminal = Terminal::new(TestBackend::new(6, 4)).unwrap();
        for c in "/abcd界".chars() {
            handle(Event::Key(KeyEvent::from(KeyCode::Char(c))), &mut app);
        }
        handle(Event::Key(KeyEvent::from(KeyCode::Left)), &mut app);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();

        assert_eq!(terminal.backend().buffer()[(1, 3)].symbol(), "b");
        assert_eq!(terminal.backend().buffer()[(4, 3)].symbol(), "界");
        assert_eq!(
            terminal.backend_mut().get_cursor_position().unwrap(),
            (4, 3).into()
        );
    }

    #[test]
    fn search_prompt_places_the_cursor_after_rendered_arabic_letters() {
        use ratatui::backend::Backend;

        let mut app = App::new(Vec::new());
        app.search_input = Some("لاx".into());
        let mut terminal = Terminal::new(TestBackend::new(8, 4)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(terminal.backend().buffer()[(3, 3)].symbol(), "x");
        assert_eq!(
            terminal.backend_mut().get_cursor_position().unwrap(),
            (4, 3).into()
        );
    }

    #[test]
    fn reflog_search_reveals_and_highlights_a_shortened_actor_in_a_fold() {
        let mut commits = vec![
            reflog_event("aaaaaaa", "Nov 1", "Al", "commit (amend): amended"),
            reflog_event("bbbbbbb", "Nov 1", "Margaret Hamilton", "commit: original"),
            reflog_event("ccccccc", "Nov 1", "Al", "commit (initial): base"),
        ];
        commits[0].parents = vec![commits[2].hash.clone()];
        commits[1].parents = vec![commits[2].hash.clone()];
        let mut app = App::new(commits);
        assert!(!app.log_folds.visible(1));
        app.search_input = Some("Hamilton".into());
        app.submit_search();
        assert_eq!(app.selected, 1);
        assert!(app.log_folds.visible(1));
        let mut terminal = Terminal::new(TestBackend::new(130, 6)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let y = app.log_row_origin
            + app
                .visible_log_rows
                .iter()
                .position(|&row| row == Some(1))
                .unwrap() as u16;
        let text: String = (0..130)
            .map(|x| terminal.backend().buffer()[(x, y)].symbol())
            .collect();
        assert!(!text.contains("Hamilton"), "{text}");
        let actor = text.find("Margaret H.").unwrap();
        assert_eq!(
            terminal.backend().buffer()[(actor as u16, y)].bg,
            Color::Yellow
        );
    }

    #[test]
    fn search_marks_shortened_authors_matched_by_their_full_name() {
        let mut commit = crate::log_format::tests::commit();
        commit.decorations.clear();
        commit.author = "copilot-swe-agent[bot]".into();
        commit.subject = "subject".into();
        let mut app = App::new(vec![commit]);
        app.search = Some("swe-agent".into());
        app.search_match = Some((Mode::Log, 0));
        let mut terminal = Terminal::new(TestBackend::new(110, 4)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        let row: Vec<_> = (0..110).map(|x| &buffer[(x, app.log_row_origin)]).collect();
        let text: String = row.iter().map(|cell| cell.symbol()).collect();
        let author = text.find("Copilot").unwrap();
        assert_eq!(row[author].bg, Color::Yellow);
        assert_ne!(row[text.find("subject").unwrap()].bg, Color::Yellow);
    }

    #[test]
    fn search_marks_cut_off_author_labels_that_match() {
        let mut commit = crate::log_format::tests::commit();
        commit.decorations.clear();
        // Even with initials, the label is too wide for the column.
        commit.author = "Maximilianusvonhabsburgerlothringen Ferdinand".into();
        commit.subject = "subject".into();
        let mut app = App::new(vec![commit]);
        app.search = Some("n F.".into());
        app.search_match = Some((Mode::Log, 0));
        let mut terminal = Terminal::new(TestBackend::new(110, 4)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        let row: Vec<_> = (0..110).map(|x| &buffer[(x, app.log_row_origin)]).collect();
        let text: String = row.iter().map(|cell| cell.symbol()).collect();
        assert!(!text.contains("n F."), "{text}");
        assert_eq!(row[text.find("Maximilianus").unwrap()].bg, Color::Yellow);
    }

    #[test]
    fn default_log_graph_hash_column_uses_visible_commit_rows() {
        let mut commits: Vec<_> = (0..4)
            .map(|index| {
                let mut commit = crate::log_format::tests::commit();
                commit.hash = index.to_string();
                commit.short_hash = if index == 1 { "bbbbbbbbb" } else { "aaaaaaa" }.into();
                commit.subject = format!("subject-{index}");
                commit.decorations.clear();
                commit.author = if index == 3 { "Longest author" } else { "Al" }.into();
                commit.graph = vec![match index {
                    1 => "| * ",
                    3 => "| | | | | * ",
                    _ => "* ",
                }
                .into()];
                commit
            })
            .collect();
        commits[0].decorations = "HEAD -> main".into();
        let mut app = App::new(commits);
        let mut terminal = Terminal::new(TestBackend::new(110, 4)).unwrap();
        for show_hash in [true, false] {
            if !show_hash {
                app.log_format.toggle(crate::log_format::Field::Hash);
            }
            for (selected, graph_width, hash_width) in [(0, 4, 9), (3, 12, 7), (0, 4, 9)] {
                app.selected = selected;
                terminal.draw(|frame| draw(frame, &mut app)).unwrap();
                let mut subject_head = None;
                for (row, index) in app.visible_log_rows.iter().enumerate() {
                    let Some(index) = index else { continue };
                    let commit = &app.commits[*index];
                    let y = app.log_row_origin + row as u16;
                    let text: String = (0..110)
                        .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                        .collect();
                    let column = |start| Span::raw(&text[..start]).width();
                    if show_hash {
                        assert_eq!(
                            column(text.find(&commit.short_hash).unwrap()),
                            Span::raw(&commit.graph[0]).width()
                        );
                    } else {
                        assert!(!text.contains(&commit.short_hash));
                    }
                    assert_eq!(
                        column(text.find(&commit.author_date).unwrap()),
                        graph_width + if show_hash { hash_width + 1 } else { 0 }
                    );
                    let start = text
                        .find(if *index == 0 { "(HEAD" } else { "subject-" })
                        .unwrap();
                    assert_eq!(column(start), *subject_head.get_or_insert(column(start)));
                }
            }
        }
    }

    #[test]
    fn author_columns_follow_visible_labels_and_exclude_filtered_authors() {
        let names = [
            "copilot-swe-agent[bot]",
            "dependabot[bot]",
            "Longer-author-outside-viewport",
            "李 e\u{301}",
        ];
        let commits: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let mut commit = crate::log_format::tests::commit();
                commit.hash = index.to_string();
                commit.author = (*name).into();
                commit.subject = format!(
                    "{}: subject-{index}",
                    if index == 2 { "chore" } else { "feat" }
                );
                commit.decorations.clear();
                commit.collaborators.codex = index == 0 || index == 3;
                commit.collaborators.others = usize::from(index == 1);
                commit
            })
            .collect();
        let mut app = App::new(commits);
        let render = |app: &mut App, terminal: &mut Terminal<TestBackend>, width| {
            terminal.draw(|frame| draw(frame, app)).unwrap();
            for (row, index) in app.visible_log_rows.iter().enumerate() {
                let Some(index) = index else { continue };
                let commit = &app.commits[*index];
                let y = app.log_row_origin + row as u16;
                // Inspect actual cell coordinates: emoji continuation cells
                // must not count as extra spaces in the author column.
                let column = |text: &str| {
                    (0..110 - text.len() as u16)
                        .find(|&x| {
                            text.chars().enumerate().all(|(offset, ch)| {
                                terminal.backend().buffer()[(x + offset as u16, y)].symbol()
                                    == ch.to_string()
                            })
                        })
                        .unwrap()
                };
                let author_start =
                    column(&commit.author_date) + commit.author_date.len() as u16 + 1;
                assert_eq!(column(&commit.subject) - author_start, width + 1);
            }
        };
        let mut small = Terminal::new(TestBackend::new(110, 4)).unwrap();
        render(&mut app, &mut small, 15);
        app.selected = 3;
        let long_width = Span::raw(names[2]).width() as u16;
        render(&mut app, &mut small, long_width);
        app.selected = 0;
        render(&mut app, &mut small, 15);
        let mut large = Terminal::new(TestBackend::new(110, 8)).unwrap();
        render(&mut app, &mut large, long_width);
        app.apply_log_action(LogAction::Type("chore".into()));
        render(&mut app, &mut large, 15);
        assert!(!app.visible_log_rows.contains(&Some(2)));
    }

    #[test]
    fn log_fields_render_with_color_and_toggle_without_changing_selection() {
        let mut app = App::new(vec![crate::log_format::tests::commit()]);
        app.log_format = crate::log_format::LogFormat::parse("%h [%ad] (%an) %s").unwrap();
        let mut terminal = Terminal::new(TestBackend::new(80, 6)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let row = app.log_row_origin;
        let text = |terminal: &Terminal<TestBackend>| {
            (0..80)
                .map(|x| terminal.backend().buffer()[(x, row)].symbol())
                .collect::<String>()
        };
        assert!(text(&terminal).contains("abcdef0 [2026-09-14] (Alice) A subject"));
        assert_eq!(terminal.backend().buffer()[(2, row)].fg, Color::Yellow);
        handle(
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
            &mut app,
        );
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(text(&terminal).contains("abcdef0 [2026-09-14] A subject"));
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn selected_commit_stays_visible_with_multiline_graph_rows() {
        let backend = TestBackend::new(40, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = App::new(vec![
            commit("merge", 3),
            commit("middle", 1),
            commit("selected", 1),
        ]);
        app.selected = 2;

        terminal.draw(|frame| draw(frame, &mut app)).unwrap();

        assert!(
            app.log_offset > 0,
            "viewport did not reveal selected commit"
        );
    }

    #[test]
    fn working_tree_entries_are_separated_from_committed_history() {
        let backend = TestBackend::new(40, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut worktree = commit("Unstaged changes", 1);
        worktree.kind = CommitKind::Unstaged;
        let mut app = App::new(vec![worktree, commit("first commit", 1)]);

        terminal.draw(|frame| draw(frame, &mut app)).unwrap();

        assert_eq!(app.visible_log_rows, [Some(0), None, Some(1)]);
    }

    #[test]
    fn show_renders_indented_blank_message_line_once() {
        let backend = TestBackend::new(40, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = "title\n    \nbody".to_owned();

        terminal.draw(|frame| draw(frame, &mut app)).unwrap();

        let body = (0..4)
            .map(|x| terminal.backend().buffer()[(x, 3)].symbol())
            .collect::<Vec<_>>()
            .concat();
        assert_eq!(body, "body");
    }

    #[test]
    fn keyboard_expands_a_folded_file_in_the_last_screenful() {
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_stat = true;
        app.show_text = "commit metadata\ndiff --git a/new.txt b/new.txt\nnew file mode 100644\n--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+added\ndiff --git a/old.txt b/old.txt\n--- a/old.txt\n+++ b/old.txt\n@@ -1 +1 @@\n-before\n+after\n"
            .to_owned();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(!app.show_rows.iter().any(|row| row.text == "+added"));

        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        handle(key(KeyCode::Char(']')), &mut app);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(app.show_rows[app.show_cursor].folded);
        let cursor_y = usize::from(app.show_row_origin) + app.show_cursor - app.show_offset;
        let cursor = &terminal.backend().buffer()[(0, cursor_y as u16)];
        assert_eq!(cursor.bg, dark_gray_background());
        assert_eq!(cursor.fg, Color::LightYellow);
        assert!(!cursor.modifier.contains(Modifier::REVERSED));
        handle(key(KeyCode::Enter), &mut app);

        assert!(app.show_rows.iter().any(|row| row.text == "+added"));
    }

    #[test]
    fn repeated_show_search_scrolls_only_to_reveal_hidden_matches() {
        let mut terminal = Terminal::new(TestBackend::new(40, 6)).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text =
            "zero\nneedle one\ntwo\nneedle three\nfour\nfive\nneedle six\nseven\neight".to_owned();
        app.ensure_show_rows();
        app.show_cursor = 1;
        app.show_offset = 1;
        app.search = Some("needle".into());
        app.search_match = Some((Mode::Show, 1));
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();

        for (key, cursor, offset) in [
            ('n', 3, 1), // Already visible.
            ('n', 6, 3), // Reveal below the viewport.
            ('N', 3, 3), // Already visible at its top edge.
            ('N', 1, 1), // Reveal above the viewport.
            ('N', 6, 3), // Wrap to the last match.
            ('n', 1, 1), // Wrap to the first match.
        ] {
            handle(
                Event::Key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE)),
                &mut app,
            );
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();

            assert_eq!(app.show_cursor, cursor);
            assert_eq!(app.show_offset, offset);
            let matched_cell = &terminal.backend().buffer()[(0, 1 + (cursor - offset) as u16)];
            assert_eq!(matched_cell.symbol(), "n");
            assert_eq!(matched_cell.bg, Color::Yellow);
        }
    }

    #[test]
    fn show_cursor_fills_row_and_brightens_diff_backgrounds() {
        for (input, expected) in [
            ("plain", dark_gray_background()),
            ("", dark_gray_background()),
            ("\x1b[48;2;0;48;0m+added", Color::Rgb(32, 80, 32)),
            ("\x1b[48;2;48;0;0m-removed", Color::Rgb(80, 32, 32)),
            ("\x1b[48;5;22m+added", Color::Rgb(32, 127, 32)),
        ] {
            let mut terminal = Terminal::new(TestBackend::new(40, 6)).unwrap();
            let mut app = App::new(Vec::new());
            app.mode = Mode::Show;
            app.show_text = format!("{input}\nnext");

            terminal.draw(|frame| draw(frame, &mut app)).unwrap();

            let buffer = terminal.backend().buffer();
            for x in 0..40 {
                assert_eq!(buffer[(x, 1)].bg, expected, "input={input:?}, x={x}");
                assert!(!buffer[(x, 1)].modifier.contains(Modifier::REVERSED));
            }
            assert_eq!(buffer[(39, 2)].bg, Color::Reset);
        }
    }

    #[test]
    fn makefile_tabs_keep_text_and_cursor_rows_aligned() {
        let mut terminal = Terminal::new(TestBackend::new(36, 10)).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = concat!(
            " \x1b[38;2;230;219;116m\tbin/chopi.sh \\\x1b[0m\n",
            "\x1b[48;2;0;40;0m+\x1b[38;2;230;219;116m\t.internal/session-proxy.sh \\\x1b[0m\x1b[48;2;0;40;0m\x1b[0K\x1b[0m\n",
            "after",
        )
        .to_owned();
        app.ensure_show_rows();
        for cursor in 0..3 {
            app.show_cursor = cursor;
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            assert_eq!(app.show_row_starts, vec![0, 1, 2, 3]);
            let row_text = |y| -> String {
                (0..36)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect()
            };
            assert!(row_text(1).starts_with("        bin/chopi.sh"));
            assert!(row_text(2).starts_with("+       .internal/session-proxy.sh"));
            for row in 0..3 {
                assert_eq!(
                    terminal.backend().buffer()[(35, row + 1)].bg,
                    if row as usize == cursor {
                        if cursor == 1 {
                            Color::Rgb(32, 72, 32)
                        } else {
                            dark_gray_background()
                        }
                    } else if row == 1 {
                        Color::Rgb(0, 40, 0)
                    } else {
                        Color::Reset
                    },
                    "cursor={cursor}, row={row}",
                );
            }
        }
    }

    #[test]
    fn tab_expansion_preserves_search_and_link_positions() {
        use crate::commit_links::{Link, Target};
        let mut terminal = Terminal::new(TestBackend::new(16, 8)).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = "\t1234567890123456\n\tlink".to_owned();
        app.ensure_show_rows();
        let target = Target::Url("https://example.com".to_owned());
        app.show_links.insert(
            1,
            vec![Link {
                range: 1..5,
                target: target.clone(),
            }],
        );
        app.search = Some("link".into());
        app.search_match = Some((Mode::Show, 1));
        app.show_cursor = 1;
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.show_row_starts, vec![0, 2, 3]);
        assert_eq!(
            app.visible_show_links,
            vec![(Rect::new(8, 3, 4, 1), target)]
        );
        for x in 8..12 {
            let cell = &terminal.backend().buffer()[(x, 3)];
            assert_eq!(cell.bg, Color::Yellow);
            assert!(cell.modifier.contains(Modifier::UNDERLINED));
        }
    }

    #[test]
    fn show_cursor_preserves_current_search_highlight() {
        let mut terminal = Terminal::new(TestBackend::new(40, 6)).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = "\x1b[48;2;0;48;0m+added".to_owned();
        app.search = Some("added".into());
        app.search_match = Some((Mode::Show, 0));

        terminal.draw(|frame| draw(frame, &mut app)).unwrap();

        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 1)].bg, Color::Rgb(32, 80, 32));
        for x in 1..6 {
            assert_eq!(buffer[(x, 1)].fg, Color::Black);
            assert_eq!(buffer[(x, 1)].bg, Color::Yellow);
            assert!(!buffer[(x, 1)].modifier.contains(Modifier::REVERSED));
        }
        assert_eq!(buffer[(39, 1)].bg, Color::Rgb(32, 80, 32));
    }

    #[test]
    fn search_highlight_crosses_ansi_style_spans() {
        let line = Line::from(vec![
            Span::styled("Nee", Style::default().fg(Color::Red)),
            Span::styled("dle", Style::default().fg(Color::Blue)),
        ]);

        let highlighted = highlight_matches(line, &"needle".into(), true);

        assert_eq!(highlighted.spans.len(), 2);
        assert!(highlighted
            .spans
            .iter()
            .all(|span| span.style.bg == Some(Color::Yellow)));
        assert_eq!(highlighted.spans[0].style.fg, Some(Color::Black));
        assert_eq!(highlighted.spans[1].style.fg, Some(Color::Black));
    }

    #[test]
    fn non_current_search_matches_are_secondary() {
        let highlighted = highlight_matches(Line::from("needle"), &"needle".into(), false);

        assert_eq!(highlighted.spans[0].style.fg, Some(Color::LightYellow));
        assert_eq!(highlighted.spans[0].style.bg, None);
        assert!(highlighted.spans[0]
            .style
            .add_modifier
            .contains(Modifier::UNDERLINED));
    }

    #[test]
    fn comparisons_hide_log_and_ignore_history_navigation() {
        use crossterm::event::{
            Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };

        let mut comparison = commit("Diff A..B", 1);
        comparison.kind = crate::git::CommitKind::Comparison { worktree: false };
        let mut app = App::new(vec![comparison]);
        app.mode = Mode::Show;
        app.context = "diff A..B".into();
        app.show_text = "comparison patch".to_owned();
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let row_text = |terminal: &Terminal<TestBackend>, y| {
            (0..100)
                .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
        };
        assert!(!row_text(&terminal, 0).contains("Log"));
        assert!(!row_text(&terminal, 0).contains("Show"));
        assert_eq!(row_text(&terminal, 0).trim(), "glog diff A..B");
        assert_eq!(app.show_tab_start, app.show_tab_end);
        assert!(!row_text(&terminal, 29).contains("commit"));
        assert_eq!(app.log_tab_start, app.log_tab_end);
        for (code, modifiers) in [
            (KeyCode::Tab, KeyModifiers::NONE),
            (KeyCode::Esc, KeyModifiers::NONE),
            (KeyCode::Left, KeyModifiers::SHIFT),
            (KeyCode::Right, KeyModifiers::SHIFT),
        ] {
            crate::input::handle(Event::Key(KeyEvent::new(code, modifiers)), &mut app);
            assert_eq!(app.mode, Mode::Show);
            assert_eq!(app.show_text, "comparison patch");
        }
        crate::input::handle(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: app.show_tab_start,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            &mut app,
        );
        assert_eq!(app.mode, Mode::Show);
        app.open_help();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let screen = (0..30).map(|y| row_text(&terminal, y)).collect::<String>();
        assert!(!screen.contains("Log"));
        assert!(!screen.contains("previous commit"));
        assert!(screen.contains("toggle section or file"));
    }

    #[test]
    fn header_shows_the_git_log_context() {
        let backend = TestBackend::new(50, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = App::new(Vec::new());
        app.context = "origin/main.. -- src/".into();

        terminal.draw(|frame| draw(frame, &mut app)).unwrap();

        let header = (0..50)
            .map(|x| terminal.backend().buffer()[(x, 0)].symbol())
            .collect::<Vec<_>>()
            .concat();
        assert!(header.contains("origin/main.. -- src/"));
        assert!(app.log_tab_start > 7);
    }

    #[test]
    fn slow_prompt_command_shows_progress_in_the_footer_until_cancelled() {
        use std::time::{Duration, Instant};
        let mut app = App::new(vec![commit("example", 1)]);
        app.command_input = Some(tui_input::Input::new("log -G something".into()));
        app.submit_command();
        let now = Instant::now();
        app.poll_activity(now);
        app.poll_activity(now + Duration::from_millis(200));

        let mut terminal = Terminal::new(TestBackend::new(80, 6)).unwrap();
        let row = |terminal: &Terminal<TestBackend>, y| -> String {
            (0..80)
                .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                .collect()
        };
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(row(&terminal, 5).contains("Loading command… Esc cancels"));
        assert!(!row(&terminal, 0).contains("Loading command"));

        app.search_input = Some(tui_input::Input::default());
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(row(&terminal, 5).starts_with('/'));
        assert!(row(&terminal, 0).contains("Loading command"));

        app.search_input = None;
        app.escape();
        app.poll_activity(now + Duration::from_secs(1));
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(row(&terminal, 5).contains(": command"));
    }

    #[test]
    fn activity_header_preserves_tabs_and_watch_when_resized() {
        use crate::activity::Task;
        use std::time::{Duration, Instant};
        let mut app = App::new(vec![commit("example", 1)]);
        app.context = "log 界 -- a very long path with spaces".into();
        app.watch = true;
        let now = Instant::now();
        app.activity
            .poll(&[Task::PullRequests, Task::History], "", now);
        app.activity.poll(
            &[Task::PullRequests, Task::History],
            "",
            now + Duration::from_millis(200),
        );
        for width in 0..=80 {
            let mut terminal = Terminal::new(TestBackend::new(width, 6)).unwrap();
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let header: String = (0..width)
                .map(|x| terminal.backend().buffer()[(x, 0)].symbol())
                .collect();
            assert!(app.log_tab_end <= width);
            assert!(app.show_tab_end <= width);
            if width >= 21 {
                assert!(header.contains("Log"), "{width}: {header}");
                assert!(header.contains("Show"), "{width}: {header}");
                assert!(header.contains("WATCH"), "{width}: {header}");
            }
            if width >= 50 {
                assert!(header.contains("Loading PRs… +1"), "{width}: {header}");
            }
        }
        app.activity.poll(&[], "", now + Duration::from_secs(1));
        let mut terminal = Terminal::new(TestBackend::new(80, 6)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let header: String = (0..80)
            .map(|x| terminal.backend().buffer()[(x, 0)].symbol())
            .collect();
        assert!(!header.contains("Loading PRs"));
        assert!(header.contains("a very long path with spaces"));
    }
}
#[cfg(test)]
mod show_wrapping_tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};
    #[test]
    fn show_pans_and_reveals_search_hits_then_restores_wrapping() {
        use crossterm::event::{Event, KeyCode, KeyEvent};

        let mut terminal = Terminal::new(TestBackend::new(12, 8)).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = "abcde界hijklmnopqrstneedle\nnext".into();
        let draw_first = |terminal: &mut Terminal<TestBackend>, app: &mut App| {
            terminal.draw(|frame| draw(frame, app)).unwrap();
            (0..12)
                .map(|x| terminal.backend().buffer()[(x, app.show_row_origin)].symbol())
                .collect::<String>()
        };

        assert!(draw_first(&mut terminal, &mut app).starts_with("abcde界"));
        crate::input::handle(Event::Key(KeyEvent::from(KeyCode::Right)), &mut app);
        assert!(draw_first(&mut terminal, &mut app).starts_with("e界"));
        assert_eq!(app.show_row_starts, [0, 1, 2]);

        app.search = Some("needle".into());
        app.next_match(false);
        assert!(draw_first(&mut terminal, &mut app).ends_with("needle"));
        crate::input::handle(Event::Key(KeyEvent::from(KeyCode::Left)), &mut app);
        assert!(!draw_first(&mut terminal, &mut app).contains("needle"));

        crate::input::handle(Event::Key(KeyEvent::from(KeyCode::Char('S'))), &mut app);
        assert!(draw_first(&mut terminal, &mut app).starts_with("abcde界"));
        assert!(app.show_row_starts[1] > 1);
        assert_eq!(app.show_cursor, 0);
    }

    #[test]
    fn wrapped_preceding_line_does_not_get_cursor_background() {
        let mut terminal = Terminal::new(TestBackend::new(10, 8)).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = "abcdefghijklmno\nselected\nafter".to_owned();
        app.ensure_show_rows();
        app.show_cursor = 1;
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(
            terminal.backend().buffer()[(0, 2)].bg,
            Color::Reset,
            "Continuation of unselected first line must not look selected"
        );
    }
    #[test]
    fn regex_search_reveals_and_highlights_the_matching_text_in_show() {
        let mut terminal = Terminal::new(TestBackend::new(14, 6)).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = "start\nabcdefghijklmno Élan42 tail\nend".into();
        app.ensure_show_rows();
        app.search = Some(
            crate::search::Query::compile(r"élan\d+".into(), true, crate::search::Case::Smart)
                .unwrap(),
        );
        app.next_match(false);
        assert_eq!(app.show_cursor, 1);

        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        let highlighted: String = (1..5)
            .flat_map(|y| (0..14).map(move |x| &buffer[(x, y)]))
            .filter(|cell| cell.bg == Color::Yellow)
            .map(|cell| cell.symbol())
            .collect();
        assert_eq!(highlighted, "Élan42");
    }

    #[test]
    fn repeated_search_reveals_match_after_wrapped_lines() {
        let mut terminal = Terminal::new(TestBackend::new(10, 6)).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text =
            "needle 0\nabcdefghijklmno\nabcdefghijklmno\nneedle 3\nfour\nfive\nsix".to_owned();
        app.ensure_show_rows();
        app.search = Some("needle".into());
        app.search_match = Some((Mode::Show, 0));
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        app.repeat_search(false);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = (1..5)
            .map(|y| (0..10).map(|x| buffer[(x, y)].symbol()).collect())
            .collect();
        assert!(
            rows.iter().any(|r| r.contains("needle 3")),
            "Match not visible: {rows:?}"
        );
    }
    #[test]
    fn only_the_focused_wrapped_screen_row_has_cursor_background() {
        for input in [
            "abcdefghijklmno",
            "界界界界界界",
            "one two three four",
            "one\ttwo\tthree\tfour",
            "",
        ] {
            let mut terminal = Terminal::new(TestBackend::new(10, 8)).unwrap();
            let mut app = App::new(Vec::new());
            app.mode = Mode::Show;
            app.show_text = format!("before\n{input}\nafter");
            app.ensure_show_rows();
            app.show_cursor = 1;
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let end = app.show_row_starts[2];
            for selected in 1..end {
                app.set_show_cursor_screen(selected);
                terminal.draw(|frame| draw(frame, &mut app)).unwrap();
                for screen in 0..=end {
                    let mut x = 0;
                    while x < 10 {
                        let cell = &terminal.backend().buffer()[(x, screen as u16 + 1)];
                        assert_eq!(
                            cell.bg,
                            if screen == selected {
                                dark_gray_background()
                            } else {
                                Color::Reset
                            },
                            "input={input:?}, selected={selected}, x={x}, screen={screen}"
                        );
                        x += Span::raw(cell.symbol()).width().max(1) as u16;
                    }
                }
            }
        }
    }

    #[test]
    fn cursor_keys_traverse_every_wrapped_row_and_keep_one_highlight_visible() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let mut terminal = Terminal::new(TestBackend::new(10, 6)).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = format!("{}\n{}", "a".repeat(70), "b".repeat(30));
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let key = |app: &mut App, code| {
            crate::input::handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), app)
        };
        for screen in 0..10 {
            if screen > 0 {
                key(&mut app, KeyCode::Down);
            }
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            assert_eq!(app.show_cursor_screen(), screen);
            assert_eq!(app.show_cursor, usize::from(screen >= 7));
            for y in 1..5 {
                assert_eq!(
                    terminal.backend().buffer()[(9, y)].bg,
                    if usize::from(y - 1) == screen - app.show_offset {
                        dark_gray_background()
                    } else {
                        Color::Reset
                    }
                );
            }
        }
        for screen in (0..9).rev() {
            key(&mut app, KeyCode::Char('k'));
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            assert_eq!(app.show_cursor_screen(), screen);
        }
        key(&mut app, KeyCode::PageDown);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.show_cursor_screen(), 4);
        assert_eq!(app.show_cursor, 0);
        app.click_show_row(2);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.show_cursor_continuation(), 6);
        key(&mut app, KeyCode::End);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.show_cursor_screen(), 9);
        assert_eq!(app.show_cursor_continuation(), 2);
        key(&mut app, KeyCode::Home);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.show_cursor_screen(), 0);
        for (delta, expected) in [(3, 3), (3, 6), (-3, 6), (-3, 3)] {
            app.scroll_show(delta);
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            assert_eq!(app.show_cursor_screen(), expected);
        }
    }

    #[test]
    fn summary_path_navigation_preserves_queued_down_movement() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        let run = |redraw_between| {
            let mut terminal = Terminal::new(TestBackend::new(20, 8)).unwrap();
            let mut app = App::new(Vec::new());
            app.mode = Mode::Show;
            app.show_stat = true;
            app.show_text = "diff --git a/abcdefghijklmnopqrstuvwxyz.txt b/abcdefghijklmnopqrstuvwxyz.txt\n--- a/abcdefghijklmnopqrstuvwxyz.txt\n+++ b/abcdefghijklmnopqrstuvwxyz.txt\n@@ -1 +1 @@\n-old\n+new\n".into();
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            app.show_cursor = app.show_rows.iter().position(|row| row.summary).unwrap();
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let press = |app: &mut App, code| {
                crate::input::handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), app);
            };
            press(&mut app, KeyCode::Right);
            if redraw_between {
                terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            }
            press(&mut app, KeyCode::Down);
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            (app.show_cursor_screen(), app.show_cursor_continuation())
        };

        let separate_frames = run(true);
        assert_eq!(separate_frames, (1, 1));
        assert_eq!(run(false), separate_frames);
    }

    #[test]
    fn code_stats_toggle_preserves_queued_wrapped_navigation() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        for movement in [
            vec![KeyCode::Down],
            vec![KeyCode::PageDown],
            vec![KeyCode::End, KeyCode::Up],
        ] {
            let run = |redraw_between| {
                let mut terminal = Terminal::new(TestBackend::new(10, 6)).unwrap();
                let mut app = App::new(Vec::new());
                app.mode = Mode::Show;
                app.show_text = format!("{}\n{}", "a".repeat(70), "b".repeat(30));
                terminal.draw(|frame| draw(frame, &mut app)).unwrap();
                for code in std::iter::once(&KeyCode::Char('C')).chain(&movement) {
                    crate::input::handle(
                        Event::Key(KeyEvent::new(*code, KeyModifiers::NONE)),
                        &mut app,
                    );
                    if redraw_between {
                        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
                    }
                }
                terminal.draw(|frame| draw(frame, &mut app)).unwrap();
                (app.show_cursor_screen(), app.show_offset)
            };
            assert_eq!(run(false), run(true), "C then {movement:?}");
        }
    }

    #[test]
    fn navigation_after_end_in_a_burst_matches_separate_frames() {
        use crate::input::handle;
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        for next in [KeyCode::Home, KeyCode::Up, KeyCode::PageUp] {
            let run = |redraw_between| {
                let mut terminal = Terminal::new(TestBackend::new(10, 6)).unwrap();
                let mut app = App::new(Vec::new());
                app.mode = Mode::Show;
                app.show_text = format!("{}\n{}", "a".repeat(70), "b".repeat(30));
                terminal.draw(|frame| draw(frame, &mut app)).unwrap();
                let press = |app: &mut App, code| {
                    handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), app);
                };
                press(&mut app, KeyCode::End);
                if redraw_between {
                    terminal.draw(|frame| draw(frame, &mut app)).unwrap();
                }
                press(&mut app, next);
                terminal.draw(|frame| draw(frame, &mut app)).unwrap();
                (app.show_cursor_screen(), app.show_offset)
            };
            assert_eq!(run(false), run(true), "End then {next:?}");
        }
    }

    #[test]
    fn editor_columns_exclude_combined_diff_markers_and_submodule_indentation() {
        let mut terminal = Terminal::new(TestBackend::new(10, 8)).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        let patch = "diff --cc f\nindex aaaa,bbbb..cccc\n@@@ -1 -1 +1 @@@\n++abcdefghijklmnopqrst";
        app.show_text = "  ++abcdefghijklmnopqrst".into();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        app.move_by(1, 1);
        assert_eq!(show_editor_prefix(&app, 0, patch, 3), "abcdef");
    }

    #[test]
    fn clicking_a_wrapped_summary_path_focuses_that_screen_row_before_folding() {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let mut terminal = Terminal::new(TestBackend::new(10, 8)).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_stat = true;
        app.show_text = "diff --git a/abcdefghijklmnopqrstuvwxyz.txt b/abcdefghijklmnopqrstuvwxyz.txt\n--- a/abcdefghijklmnopqrstuvwxyz.txt\n+++ b/abcdefghijklmnopqrstuvwxyz.txt\n@@ -1 +1 @@\n-old\n+new".into();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let (rect, index, _) = app
            .visible_show_paths
            .iter()
            .find(|(rect, _, _)| rect.y > app.show_row_origin)
            .unwrap()
            .clone();
        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        });
        crate::input::handle(click.clone(), &mut app);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(
            app.show_cursor_screen(),
            app.show_offset + usize::from(rect.y - app.show_row_origin)
        );
        assert!(app.show_rows[index].folded);
        crate::input::handle(click, &mut app);
        assert!(app
            .show_rows
            .iter()
            .any(|row| ansi::plain(&row.text) == "+new"));
    }

    #[test]
    fn keyboard_path_focus_highlights_components_across_wrapped_rows() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let mut terminal = Terminal::new(TestBackend::new(16, 12)).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_stat = true;
        app.show_text = "diff --git a/longdirectoryname/file.txt b/longdirectoryname/file.txt\n--- a/longdirectoryname/file.txt\n+++ b/longdirectoryname/file.txt\n@@ -1 +1 @@\n-old\n+new".into();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();

        for (key, expected) in [
            (KeyCode::Left, "longdirectoryname/"),
            (KeyCode::Right, "file.txt"),
        ] {
            crate::input::handle(Event::Key(KeyEvent::new(key, KeyModifiers::NONE)), &mut app);
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let buffer = terminal.backend().buffer();
            let highlighted: String = (app.show_row_origin..11)
                .flat_map(|y| (0..16).map(move |x| &buffer[(x, y)]))
                .filter(|cell| {
                    cell.bg == Color::Cyan && cell.modifier.contains(Modifier::UNDERLINED)
                })
                .map(|cell| cell.symbol())
                .collect();
            assert_eq!(highlighted, expected, "after {key:?}");
        }
    }

    #[test]
    fn wrapped_diff_continuations_keep_their_background_except_at_the_cursor() {
        let mut terminal = Terminal::new(TestBackend::new(10, 6)).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = format!("\x1b[48;2;0;40;0m+{}\x1b[0m\nnext", "a".repeat(24));
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        app.move_by(1, 1);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(terminal.backend().buffer()[(0, 1)].bg, Color::Rgb(0, 40, 0));
        assert_eq!(
            terminal.backend().buffer()[(0, 2)].bg,
            Color::Rgb(32, 72, 32)
        );
        assert_eq!(terminal.backend().buffer()[(0, 3)].bg, Color::Rgb(0, 40, 0));
    }

    #[test]
    fn scrolling_and_clicking_use_wrapped_screen_rows() {
        let mut terminal = Terminal::new(TestBackend::new(10, 6)).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = format!("{}\nsecond\nthird\nfourth", "a".repeat(70));
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        app.scroll_show(4);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.show_offset, 4);
        assert_eq!(app.show_cursor, 0);
        app.click_show_row(2); // Still the first logical line.
        assert_eq!(app.show_cursor, 0);
        app.click_show_row(3);
        assert_eq!(app.show_cursor, 1);
        app.scroll_show(4);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.show_offset, 6);
        assert_eq!(app.show_cursor, 1);
        app.scroll_show(-4);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.show_offset, 2);
        assert_eq!(app.show_cursor, 0);
        app.top();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.show_offset, 0);
    }

    #[test]
    fn show_survives_zero_height_resize_and_restores_the_cursor() {
        let mut terminal = Terminal::new(TestBackend::new(20, 6)).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = "first\nselected\nafter".to_owned();
        app.ensure_show_rows();
        app.show_cursor = 1;
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();

        terminal.backend_mut().resize(20, 0);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.show_cursor, 1);

        terminal.backend_mut().resize(20, 6);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.show_cursor, 1);
        assert_eq!(terminal.backend().buffer()[(0, 2)].symbol(), "s");
        assert_eq!(
            terminal.backend().buffer()[(0, 2)].bg,
            dark_gray_background()
        );
    }

    #[test]
    fn resizing_recomputes_wrapping_and_keeps_cursor_visible() {
        let mut terminal = Terminal::new(TestBackend::new(20, 6)).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = "abcdefghijklmnopqrst\nabcdefghijklmnopqrst\nselected\nafter".to_owned();
        app.ensure_show_rows();
        app.show_cursor = 2;
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.show_offset, 0);
        terminal.backend_mut().resize(10, 6);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.show_offset, 1);
        assert_eq!(terminal.backend().buffer()[(0, 4)].symbol(), "s");
    }
}

#[cfg(test)]
mod release_review_tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    fn visible_text(terminal: &Terminal<TestBackend>) -> String {
        let buffer = terminal.backend().buffer();
        (1..5)
            .flat_map(|y| (0..10).map(move |x| buffer[(x, y)].symbol()))
            .collect()
    }

    #[test]
    fn search_reveals_match_in_wrapped_continuation() {
        for prefix in [
            "a".repeat(60),
            "界".repeat(30),
            "one two ".repeat(8),
            "a".repeat(635), // Match crosses a probe chunk boundary.
            format!("\x1b[32m{}\x1b[0m", "a".repeat(60)),
        ] {
            let mut terminal = Terminal::new(TestBackend::new(10, 6)).unwrap();
            let mut app = App::new(Vec::new());
            app.mode = Mode::Show;
            app.show_text = format!("start\n{prefix}needle\nafter");
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            app.search = Some("needle".into());
            app.repeat_search(false);
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            assert!(
                visible_text(&terminal).contains("needle"),
                "match hidden for {prefix:?}"
            );
            let offset = app.show_offset;
            app.repeat_search(true);
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            assert_eq!(app.show_offset, offset);
            app.scroll_show(-100);
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            assert_eq!(
                app.show_offset, 0,
                "manual scrolling must remain possible after searching"
            );
        }
    }

    #[test]
    fn bottom_reveals_end_of_wrapped_last_line() {
        let mut terminal = Terminal::new(TestBackend::new(10, 6)).unwrap();
        let mut app = App::new(Vec::new());
        app.mode = Mode::Show;
        app.show_text = format!("start\n{}END", "a".repeat(60));
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        app.bottom();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(visible_text(&terminal).contains("END"));
        app.scroll_show(-1);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.show_offset, 3);
    }
}
