use std::time::{Duration, Instant};

/// When to next check the repository for changes. Checks run every second
/// while glog's terminal has focus. Without focus, each check that finds no
/// change doubles the wait, so idle sessions in background tabs cost little,
/// and regaining focus checks right away.
pub struct Recheck {
    at: Instant,
    interval: Duration,
    focused: bool,
}

impl Recheck {
    const BASE: Duration = Duration::from_secs(1);
    const MAX: Duration = Duration::from_secs(30);

    pub fn new(now: Instant) -> Self {
        Self {
            at: now + Self::BASE,
            interval: Self::BASE,
            focused: true,
        }
    }

    /// Whether a check is due, given whether the terminal has focus.
    pub fn due(&mut self, focused: bool, now: Instant) -> bool {
        if focused && !self.focused {
            self.interval = Self::BASE;
            self.at = now;
        }
        self.focused = focused;
        now >= self.at
    }

    /// Schedule the next check after one that found whether anything changed.
    pub fn checked(&mut self, changed: bool, now: Instant) {
        self.interval = if self.focused || changed {
            Self::BASE
        } else {
            (self.interval * 2).min(Self::MAX)
        };
        self.at = now + self.interval;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unfocused_checks_back_off_until_a_change_or_focus() {
        let start = Instant::now();
        let mut recheck = Recheck::new(start);
        let mut now = start;
        let mut waits = Vec::new();
        for changed in [false, false, false, true, false] {
            let wait = (1..=60)
                .map(Duration::from_secs)
                .find(|wait| recheck.due(false, now + *wait))
                .unwrap();
            waits.push(wait.as_secs());
            now += wait;
            recheck.checked(changed, now);
        }
        assert_eq!(waits, [1, 2, 4, 8, 1]);
        assert!(!recheck.due(false, now + Duration::from_secs(1)));
        assert!(recheck.due(true, now + Duration::from_millis(1)));
    }
}
