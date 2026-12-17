//! Full-screen text views paged with the shared pager keys.
use ratatui::{layout::Rect, Frame};

/// A view that `App` pages, searches, and draws without knowing its kind.
pub trait PagerView {
    /// Whether there is nothing to browse.
    fn is_empty(&self) -> bool;
    /// The line that search matches and the help mark refer to.
    fn cursor(&self) -> usize;
    fn move_by(&mut self, delta: isize);
    /// Move one screen in the direction of `delta`.
    fn page(&mut self, delta: isize);
    /// Follow the mouse wheel.
    fn wheel(&mut self, delta: isize);
    fn top(&mut self);
    fn bottom(&mut self);
    /// Move the cursor to the next line matching `query`.
    fn find(&mut self, query: &crate::search::Query, reverse: bool) -> bool;
    fn draw(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        query: Option<&crate::search::Query>,
        current: Option<usize>,
    );
}

/// Horizontal position in an unwrapped text viewport.
#[derive(Default)]
pub(crate) struct Pan {
    pub offset: u16,
    pub max: u16,
}

impl Pan {
    pub fn measure(&mut self, widest: usize, width: u16) {
        self.max = widest
            .saturating_sub(usize::from(width))
            .min(u16::MAX as usize) as u16;
        self.offset = self.offset.min(self.max);
    }

    pub fn step(&mut self, right: bool) {
        self.offset = if right {
            self.offset.saturating_add(4).min(self.max)
        } else {
            self.offset.saturating_sub(4)
        };
    }

    pub fn reveal(&mut self, columns: std::ops::Range<usize>, width: u16) {
        let offset = usize::from(self.offset);
        let width = usize::from(width);
        self.offset = offset
            .clamp(
                columns.end.saturating_sub(width).min(columns.start),
                columns.start,
            )
            .min(usize::from(self.max)) as u16;
    }
}

/// The indices of `n` lines in search order: those after `start`, or before
/// it in reverse, wrapping around to end with `start` itself.
pub fn search_order(n: usize, start: usize, reverse: bool) -> impl Iterator<Item = usize> {
    (1..=n).map(move |step| {
        if reverse {
            (start + n - step) % n
        } else {
            (start + step) % n
        }
    })
}
