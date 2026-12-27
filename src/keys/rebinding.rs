//! Changing an action's keys along with those of actions that used them.

use super::{join, Action, Bound, HelpRow, Key, Keymap, Mark, Part};
use crossterm::event::{KeyCode, KeyEvent};

/// A change in progress. It only takes effect once every action that lost a
/// key to it has been seen to.
pub struct Rebinding {
    original: Keymap,
    keys: Keymap,
    /// The actions given keys so far.
    given: Vec<Action>,
    /// The action to give a key now, followed by others that lost theirs.
    waiting: Vec<Action>,
    /// Where the key goes among those of the first action.
    slot: usize,
    /// Keys that the first action gave up, to offer to the others.
    spare: Vec<Key>,
    choice: Choice,
}

/// What Enter does for the first waiting action.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Choice {
    /// Settle for the offer.
    Offer,
    /// Go on to `Key`, as Enter itself can only be given there.
    PressKey,
    /// Be the action's new key.
    Key,
}

impl Rebinding {
    /// Replace one of an action's keys, or add one. Any key pressed first is
    /// the new one, even Esc.
    pub fn new(keys: &Keymap, action: Action, replaced: Option<usize>) -> Self {
        let mut rebinding = Self {
            original: keys.clone(),
            keys: keys.clone(),
            given: Vec::new(),
            waiting: vec![action],
            slot: replaced.unwrap_or(keys.count(action)),
            spare: Vec::new(),
            choice: Choice::Key,
        };
        if let Some(index) = replaced {
            rebinding.keys.bound_mut(action).keys.remove(index);
        }
        rebinding
    }

    /// Give an action its default keys, unless it has them already.
    pub fn reset(keys: &Keymap, action: Action) -> Option<Self> {
        let bound = keys.bound(action);
        let default = bound.binding.keys;
        (bound.keys != default).then(|| {
            let mut rebinding = Self::new(keys, action, None);
            rebinding.give(default.to_vec());
            rebinding
        })
    }

    /// Remove one of an action's keys, or else say why it has to stay.
    pub fn remove(keys: &Keymap, action: Action, index: usize) -> Result<Self, &'static str> {
        let mut rebinding = Self::new(keys, action, Some(index));
        if rebinding.needs_key(action) {
            return Err("This action needs at least one key");
        }
        let left = rebinding.keys.bound(action).keys.clone();
        rebinding.give(left);
        Ok(rebinding)
    }

    /// Take the pressed key, or else say why it can't be used.
    pub fn press(&mut self, event: KeyEvent) -> Result<(), String> {
        let key = Key::pressed(event);
        if self.choice != Choice::Key && key.modifiers.is_empty() {
            match key.code {
                KeyCode::Enter if self.choice == Choice::Offer => self.accept(),
                KeyCode::Enter => self.choice = Choice::Key,
                KeyCode::Left if self.offer(self.waiting[0]).is_some() => {
                    self.choice = Choice::Offer;
                }
                KeyCode::Left => {}
                KeyCode::Right => self.choice = Choice::PressKey,
                code if super::menu_action(code).is_some() => {
                    return Err(format!("Select “press a key” to use {key}"));
                }
                _ => return self.take(key),
            }
            return Ok(());
        }
        self.take(key)
    }

    fn take(&mut self, key: Key) -> Result<(), String> {
        if !self.given.is_empty() {
            // Have Esc cancel again, should the key be refused.
            self.choice = Choice::PressKey;
        }
        if key.name().is_none() || !key.assignable() {
            return Err("That key can't be used".into());
        }
        let bound = self.keys.bound(self.waiting[0]);
        let mut others = self.given.iter().map(|&action| self.keys.bound(action));
        if others.any(|other| other.clashes(bound.binding, &[key])) {
            return Err(format!("{key} was just given to another action"));
        }
        let mut keys = bound.keys.clone();
        if !keys.contains(&key) {
            let slot = if self.given.is_empty() {
                self.slot
            } else {
                keys.len()
            };
            keys.insert(slot, key);
        }
        self.give(keys);
        Ok(())
    }

    /// Give the first waiting action keys, taking them from any others.
    fn give(&mut self, keys: Vec<Key>) {
        let action = self.waiting.remove(0);
        if self.given.is_empty() {
            self.spare = without(&self.original.bound(action).keys, &keys);
        }
        self.given.push(action);
        let binding = self.keys.bound(action).binding;
        for index in 0..self.keys.bound.len() {
            let bound = &self.keys.bound[index];
            let user = bound.binding.action;
            if user == action {
                self.keys.choose(index, keys.clone());
            } else if bound.clashes(binding, &keys) {
                let left = without(&bound.keys, &keys);
                self.keys.choose(index, left);
                if !self.waiting.contains(&user) {
                    self.waiting.push(user);
                }
            }
        }
        self.keys.settle();
        self.choice = Choice::PressKey;
        // Pressing Enter again shouldn't leave an action without a key.
        let next = self.waiting.first().map(|&action| {
            let keyless = self.keys.bound(action).keys.is_empty();
            keyless && self.offer(action).is_none_or(|spare| spare.is_empty())
        });
        if next == Some(false) {
            self.choice = Choice::Offer;
        }
    }

    /// The keys an action that lost some could take instead. There may be
    /// none, leaving it with its other keys, if any.
    fn offer(&self, action: Action) -> Option<Vec<Key>> {
        let Bound { binding, keys, .. } = self.keys.bound(action);
        let mut spare = without(&self.spare, keys);
        spare.retain(|&key| {
            !self
                .keys
                .bound
                .iter()
                .any(|other| other.clashes(binding, &[key]))
        });
        (!spare.is_empty() || !self.needs_key(action)).then_some(spare)
    }

    /// Whether the action has to be given a key: those to get to where keys
    /// are changed, and out of anywhere.
    fn needs_key(&self, action: Action) -> bool {
        matches!(action, Action::Help | Action::Quit | Action::Cancel)
            && self.keys.bound(action).keys.is_empty()
    }

    /// Whether the next key pressed is taken as is.
    pub fn takes_any_key(&self) -> bool {
        self.choice == Choice::Key
    }

    /// Settle for the offers to all waiting actions, up to one without any.
    fn accept(&mut self) {
        while let Some(&action) = self.waiting.first() {
            let Some(spare) = self.offer(action) else {
                return;
            };
            let mut keys = self.keys.bound(action).keys.clone();
            keys.extend(spare);
            self.give(keys);
        }
    }

    /// The resulting keys, once no action waits for one.
    pub fn finished(&self) -> Option<&Keymap> {
        self.waiting.is_empty().then_some(&self.keys)
    }

    /// Whether the next Esc can't become a key right away, so that another
    /// one cancels.
    fn esc_is_taken(&self, action: Action) -> bool {
        let binding = self.keys.bound(action).binding;
        let esc = [super::key(KeyCode::Esc)];
        let mut bound = self.keys.bound.iter();
        bound.any(|other| other.clashes(binding, &esc))
    }

    pub fn prompt(&self) -> String {
        let enter = match (self.choice, self.waiting.first()) {
            (_, None) => return String::new(),
            (Choice::Key, Some(&action)) => {
                return if self.esc_is_taken(action) {
                    "Press the new key  Esc twice cancel".into()
                } else {
                    "Press the new key, even Esc".into()
                };
            }
            (Choice::PressKey, _) => "press any key, even Enter".into(),
            (Choice::Offer, Some(&action)) => match self.offer(action) {
                Some(spare) if !spare.is_empty() => format!("swap ({})", join(spare)),
                _ if self.keys.bound(action).keys.is_empty() => "leave it without a key".into(),
                _ => "do without".into(),
            },
        };
        format!("Press a new key for the marked action  Enter {enter}  ←/→ choose  Esc cancel")
    }

    /// The actions involved, with the keys they lose and gain.
    pub fn rows(&self) -> Vec<HelpRow> {
        let actions = self.given.iter().chain(&self.waiting);
        let Some(first) = actions.clone().next() else {
            return Vec::new();
        };
        let first = self.keys.bound(*first).binding;
        actions
            .enumerate()
            .map(|(index, &action)| {
                let Bound { binding, keys, .. } = self.keys.bound(action);
                let original = &self.original.bound(action).keys;
                let lost = join(without(original, keys));
                let gained = join(without(keys, original));
                let from = if lost.is_empty() {
                    String::new()
                } else {
                    format!("{lost} ⇒ ")
                };
                let cell = if index < self.given.len() {
                    vec![Part::new(from + or_none(&gained), Mark::Done)]
                } else {
                    let mut cell = vec![Part::new(from, Mark::None)];
                    self.add_choices(&mut cell, action, index == self.given.len());
                    cell
                };
                HelpRow {
                    action: Some(action),
                    cell: Some(cell),
                    text: binding.description_beside(first),
                    heading: false,
                }
            })
            .collect()
    }

    fn add_choices(&self, cell: &mut Vec<Part>, action: Action, next: bool) {
        let mark = |choice| {
            if next && self.choice == choice {
                Mark::Cursor
            } else {
                Mark::Choice
            }
        };
        if self.choice == Choice::Key && next {
            cell.push(Part::new("press a key…", Mark::Cursor));
            return;
        }
        if let Some(spare) = self.offer(action) {
            cell.push(Part::new(or_none(&join(spare)), mark(Choice::Offer)));
            if next {
                cell.push(Part::new(" or ", Mark::None));
            }
        }
        if next {
            cell.push(Part::new("press a key", mark(Choice::PressKey)));
        }
    }
}

fn without(keys: &[Key], others: &[Key]) -> Vec<Key> {
    let keys = keys.iter().copied();
    keys.filter(|key| !others.contains(key)).collect()
}

fn or_none(keys: &str) -> &str {
    if keys.is_empty() {
        "none"
    } else {
        keys
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_action_pressed_a_key_it_still_has_lists_it_once() {
        let press = |rebinding: &mut Rebinding, c| {
            rebinding.press(KeyCode::Char(c).into()).unwrap();
        };
        let mut rebinding = Rebinding::new(&Keymap::default(), Action::Github, Some(0));
        // Page down loses f, but keeps Space.
        press(&mut rebinding, 'f');
        assert!(rebinding.finished().is_none());
        press(&mut rebinding, ' ');
        let keys = rebinding.finished().unwrap();
        assert_eq!(keys.label(Action::Github), "f");
        assert_eq!(keys.label(Action::PageDown), "Page Down/Space");
    }
}
