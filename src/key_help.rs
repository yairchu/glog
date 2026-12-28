//! The interactive key help's cursor, and changing the keys it is on.

use crate::{
    app::App,
    keys::{self, Action, HelpRow, Keymap, Part, Rebinding},
    ui::{Help, HelpScroll},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Default)]
pub struct KeyHelp {
    /// The action whose row the cursor is on, or the first one.
    selected: Option<Action>,
    /// The cursor's place among the action's keys, or after them.
    key: usize,
    /// Whether the window moved last, so that the cursor follows it rather
    /// than the reverse.
    scrolled: bool,
    rebinding: Option<Rebinding>,
    /// Whether to explain the selected action.
    pub details: bool,
    /// What to press while changing keys, or what the last change came to.
    pub message: Option<String>,
}

impl KeyHelp {
    /// Show a change in progress: move the actions involved below the
    /// selected one, or add those that help doesn't list in this view.
    /// Returns how many rows it takes.
    pub fn arrange(&self, rows: &mut Vec<HelpRow>) -> Option<usize> {
        let mut changing = self.rebinding.as_ref()?.rows();
        for row in &mut changing {
            if let Some(index) = rows.iter().position(|other| other.action == row.action) {
                // Help describes what the action does in this view.
                row.text = rows[index].text;
                if row.action != self.selected {
                    rows.remove(index);
                }
            }
        }
        let count = changing.len();
        let index = rows.iter().position(|row| row.action == self.selected)?;
        rows.splice(index..=index, changing);
        Some(count)
    }

    fn start(&mut self, rebinding: Rebinding) {
        self.message = Some(rebinding.prompt());
        self.rebinding = Some(rebinding);
        self.scrolled = false;
    }

    /// The selected action's keys, with the cursor, unless changing them or
    /// explaining the action.
    pub fn choices(&self, keys: &Keymap) -> Option<Vec<Part>> {
        let action = self.selected.filter(|_| self.idle())?;
        Some(keys.choices(action, self.key.min(keys.count(action))))
    }

    /// Whether the keys that act on the selected row are available.
    pub fn idle(&self) -> bool {
        self.rebinding.is_none() && !self.details
    }

    /// Bring the cursor and the window together, given how many lines each
    /// row takes, and return the cursor's row. Keep `count` rows from there
    /// in view.
    pub fn follow(
        &mut self,
        rows: &[HelpRow],
        count: usize,
        heights: &[usize],
        scroll: &mut HelpScroll,
    ) -> Option<usize> {
        let mut end = 0;
        let lines: Vec<_> = heights
            .iter()
            .map(|height| {
                end += height;
                end - height..end
            })
            .collect();
        let actions = || (0..rows.len()).filter(|&row| rows[row].action.is_some());
        let mut row = actions()
            .find(|&row| rows[row].action == self.selected)
            .or_else(|| actions().next())?;
        if self.scrolled {
            let window = scroll.window();
            let mut visible = actions()
                .filter(|&row| window.start <= lines[row].start && lines[row].end <= window.end);
            let nearest = if lines[row].start < window.start {
                visible.next()
            } else if lines[row].end > window.end {
                visible.next_back()
            } else {
                None
            };
            row = nearest.unwrap_or(row);
        } else {
            scroll.reveal(lines[row].start..lines[row + count - 1].end);
        }
        if self.selected != rows[row].action {
            // Also when the action it was on isn't available anymore.
            self.selected = rows[row].action;
            self.key = 0;
            self.rebinding = None;
            self.message = None;
        }
        Some(row)
    }
}

/// Close the explanation of an action, or else help itself.
fn close(app: &mut App) {
    match &mut app.help {
        Some(Help::Keys(help)) if help.details => help.details = false,
        help => *help = None,
    }
}

/// Move the cursor by a row, or scroll past the first and last ones to the
/// text around them.
fn move_by(app: &mut App, delta: isize) {
    let (view, pane) = keys::focus(app);
    let Some(Help::Keys(help)) = &mut app.help else {
        app.help_scroll.move_by(delta);
        return;
    };
    let actions: Vec<_> = app
        .keys
        .help_rows(view, pane)
        .iter()
        .filter_map(|row| row.action)
        .collect();
    let current = actions
        .iter()
        .position(|&action| Some(action) == help.selected)
        .unwrap_or(0);
    let next = current
        .checked_add_signed(delta)
        .and_then(|index| actions.get(index));
    help.scrolled = next.is_none();
    match next {
        Some(&next) => {
            help.selected = Some(next);
            help.key = 0;
        }
        None => app.help_scroll.move_by(delta),
    }
}

/// Move the cursor among the selected action's keys.
fn move_key(app: &mut App, delta: isize) {
    match &mut app.help {
        Some(Help::Keys(help)) if !help.details => {
            let count = help.selected.map_or(0, |action| app.keys.count(action));
            help.key = help.key.min(count).saturating_add_signed(delta).min(count);
            help.scrolled = false;
        }
        _ => {}
    }
}

/// Scroll by a window, or move the cursor to the end when it is in view.
fn page(app: &mut App, delta: isize) {
    let window = app.help_scroll.window();
    scroll(app, |scroll| scroll.page(delta));
    if app.help_scroll.window() == window {
        if delta < 0 {
            top(app);
        } else {
            bottom(app);
        }
    }
}

pub fn scroll(app: &mut App, change: impl FnOnce(&mut HelpScroll)) {
    if let Some(Help::Keys(help)) = &mut app.help {
        // The cursor would follow to another action.
        if help.rebinding.is_some() {
            return;
        }
        help.scrolled = true;
    }
    change(&mut app.help_scroll);
}

fn top(app: &mut App) {
    app.help_scroll.top();
    if let Some(Help::Keys(help)) = &mut app.help {
        help.selected = None;
        help.key = 0;
        help.scrolled = false;
    }
}

fn bottom(app: &mut App) {
    let (view, pane) = keys::focus(app);
    if let Some(Help::Keys(help)) = &mut app.help {
        let rows = app.keys.help_rows(view, pane);
        help.selected = rows.iter().rev().find_map(|row| row.action);
        help.key = 0;
    }
    scroll(app, HelpScroll::bottom);
}

/// Change the key under the cursor, or add one when it is after them.
/// Close the explanation instead when it covers the keys.
fn change(app: &mut App) {
    if let Some(Help::Keys(help)) = &mut app.help {
        if help.details {
            help.details = false;
            return;
        }
        if let Some(action) = help.selected {
            let replaced = (help.key < app.keys.count(action)).then_some(help.key);
            help.start(Rebinding::new(&app.keys, action, replaced));
        }
    }
}

/// What an action does while help is open, for those that do anything.
pub fn command(action: Action) -> Option<fn(&mut App)> {
    Some(match action {
        Action::Cancel | Action::Help | Action::Quit => close,
        Action::Up => |app| move_by(app, -1),
        Action::Down => |app| move_by(app, 1),
        Action::PageUp => |app| page(app, -1),
        Action::PageDown => |app| page(app, 1),
        Action::Top => top,
        Action::Bottom => bottom,
        Action::Left => |app| move_key(app, -1),
        Action::Right => |app| move_key(app, 1),
        Action::Open => change,
        _ => return None,
    })
}

/// Whether a key is bound to an action that works in help. Such keys take
/// priority over the ones that change keys.
pub fn is_bound(event: KeyEvent, app: &App) -> bool {
    keys::menu_action(event.code)
        .or_else(|| app.keys.action(event, keys::focus(app)))
        .and_then(command)
        .is_some()
}

/// Handle a key that changes keys, returning whether it did.
pub fn handle(event: KeyEvent, app: &mut App) -> bool {
    let bound = is_bound(event, app);
    let Some(Help::Keys(help)) = &mut app.help else {
        return false;
    };
    help.message = None;
    let Some(action) = help.selected else {
        return false;
    };
    let count = app.keys.count(action);
    if let Some(mut rebinding) = help.rebinding.take() {
        if event.code == KeyCode::Esc && !rebinding.takes_any_key() {
            return true;
        }
        let refused = rebinding.press(event).err();
        help.start(rebinding);
        if let Some(reason) = refused {
            help.message = Some(format!("{reason}  Press another key  Esc cancel"));
        }
    } else if !bound && (event.modifiers - KeyModifiers::SHIFT).is_empty() {
        match event.code {
            KeyCode::Char('?') => help.details = !help.details,
            // The explanation covers the keys that these would change.
            KeyCode::Char('+' | '-') | KeyCode::Delete | KeyCode::Backspace if help.details => {}
            KeyCode::Char('+') => {
                help.key = count;
                help.start(Rebinding::new(&app.keys, action, None));
            }
            KeyCode::Delete | KeyCode::Char('-') if help.key < count => {
                match Rebinding::remove(&app.keys, action, help.key) {
                    Ok(rebinding) => help.start(rebinding),
                    Err(reason) => help.message = Some(reason.into()),
                }
            }
            KeyCode::Delete | KeyCode::Char('-') => {}
            KeyCode::Backspace => match Rebinding::reset(&app.keys, action) {
                Some(rebinding) => help.start(rebinding),
                None => help.message = Some("Already the default".into()),
            },
            _ => return false,
        }
    } else {
        return false;
    }
    let finished = help.rebinding.as_ref().and_then(Rebinding::finished);
    if let Some(keys) = finished.cloned() {
        help.rebinding = None;
        help.key = help.key.min(keys.count(action).saturating_sub(1));
        let previous = std::mem::replace(&mut app.keys, keys);
        let same = app.keys.same(&previous);
        help.message = Some(match app.keys.save() {
            Ok(_) if same => "Nothing changed".into(),
            Ok(Some(path)) => format!("Saved in {}", path.display()),
            Ok(None) => "Changed until glog quits".into(),
            Err(error) => format!("Changed until glog quits, as saving failed: {error}"),
        });
    }
    true
}
