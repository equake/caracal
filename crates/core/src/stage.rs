//! Which channels are on screen, and which of their streams that takes.
//!
//! It knows of positions only: whoever draws the pictures starts and stops what this asks
//! for. Channels are told by their position in the list of the device.

use crate::page;

/// How the large picture of the enlarged channel is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Large {
    /// It may still need a decoder.
    Starting,
    /// It got one, or will not need one for now.
    Settled,
    /// There is a picture.
    Shown,
}

#[derive(Debug, Clone, Default)]
pub struct Stage {
    /// Channels that the user wants, in order.
    wanted: Vec<usize>,
    per_page: usize,
    number: usize,
    /// Position in `wanted` of the first one of the page.
    first: usize,
    /// The channels of the page.
    page: Vec<usize>,
    /// Position in `wanted`.
    enlarged: Option<usize>,
    /// Nothing but pictures: the others are hidden while one is enlarged.
    pub immersive: bool,
}

impl Stage {
    /// At most how many channels are beside the enlarged one. The same as in viewer.slint.
    pub const BESIDE: usize = 6;

    /// With other channels, or other pages. None is enlarged, and the page is still the one
    /// before until [`Self::show_page`].
    pub fn arrange(&mut self, wanted: Vec<usize>, per_page: usize) {
        (self.wanted, self.per_page, self.enlarged) = (wanted, per_page, None);
    }

    /// Those of another device, which have nothing to do with the ones before.
    pub fn clear(&mut self) {
        *self = Self { immersive: self.immersive, ..Self::default() };
    }

    /// How many the user wants.
    pub fn count(&self) -> usize {
        self.wanted.len()
    }

    /// With a single channel there is nothing to list: it is always enlarged.
    pub fn single(&self) -> bool {
        self.wanted.len() == 1
    }

    pub fn wants(&self, channel: usize) -> bool {
        self.wanted.contains(&channel)
    }

    /// The channels of the page, one for each tile.
    pub fn page(&self) -> &[usize] {
        &self.page
    }

    /// Its number, and how many there are.
    pub fn pages(&self) -> (usize, usize) {
        let (_, number, pages) = page(self.wanted.len(), self.page_size(), self.number);
        (number, pages)
    }

    /// The position of the enlarged channel among all.
    pub fn position(&self) -> Option<usize> {
        self.enlarged
    }

    pub fn enlarged(&self) -> Option<usize> {
        self.wanted.get(self.enlarged?).copied()
    }

    /// The tile of the enlarged channel, if it is in this page.
    pub fn enlarged_tile(&self) -> Option<usize> {
        self.enlarged?.checked_sub(self.first).filter(|i| *i < self.page.len())
    }

    /// The position of a tile among all.
    pub fn slot(&self, tile: usize) -> usize {
        self.first + tile
    }

    /// Where a channel is among all.
    pub fn find(&self, channel: usize) -> Option<usize> {
        self.wanted.iter().position(|c| *c == channel)
    }

    /// The position to enlarge when asked for `slot`.
    pub fn choice(&self, slot: Option<usize>) -> Option<usize> {
        if self.single() { Some(0) } else { slot.filter(|s| *s < self.wanted.len()) }
    }

    /// Returns the page to show now, if it is another one.
    pub fn enlarge(&mut self, slot: Option<usize>) -> Option<usize> {
        let before = self.enlarged;
        self.enlarged = self.choice(slot);
        // Going back, to the page where that channel was.
        let number = self.enlarged.or(before)? / self.page_size();
        let (range, ..) = page(self.wanted.len(), self.page_size(), number);
        let there = (self.number, self.first, self.page.len());
        (there != (number, range.start, range.len())).then_some(number)
    }

    /// Where the next or previous channel is, if one is enlarged.
    pub fn next(&self, forward: bool) -> Option<usize> {
        Some(step(self.enlarged?, forward)).filter(|s| *s < self.wanted.len())
    }

    /// The next or previous page. It may not be there.
    pub fn next_page(&self, forward: bool) -> Option<usize> {
        Some(step(self.number, forward)).filter(|n| *n != self.number)
    }

    /// Or the last one, if there are not so many. Returns the channels there were.
    pub fn show_page(&mut self, number: usize) -> Vec<usize> {
        let (range, number, _) = page(self.wanted.len(), self.page_size(), number);
        (self.number, self.first) = (number, range.start);
        std::mem::replace(&mut self.page, self.wanted[range].to_vec())
    }

    /// Whether a tile takes the small stream of its channel. `few_decoders` is for phones,
    /// where the large picture may take the only one there is.
    pub fn takes_small(&self, tile: usize, large: Option<Large>, few_decoders: bool) -> bool {
        match large {
            None => true,
            // Shown by the large one as soon as it delivers.
            Some(large) if Some(tile) == self.enlarged_tile() => {
                large != Large::Shown && !few_decoders && !self.single()
            }
            Some(large) => !self.immersive && (large != Large::Starting || !few_decoders),
        }
    }

    fn page_size(&self) -> usize {
        let size = if self.enlarged.is_some() { Self::BESIDE } else { usize::MAX };
        self.per_page.min(size).max(1)
    }
}

fn step(from: usize, forward: bool) -> usize {
    if forward { from + 1 } else { from.saturating_sub(1) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Channels 10, 11 and so on.
    fn stage(count: usize, per_page: usize) -> Stage {
        let mut stage = Stage::default();
        stage.arrange((10..10 + count).collect(), per_page);
        assert!(stage.show_page(0).is_empty());
        stage
    }

    #[test]
    fn turns_to_the_enlarged_channel_and_back() {
        let mut stage = stage(20, 9);
        assert_eq!((stage.page().len(), stage.pages()), (9, (0, 3)));
        // Fewer fit beside it, and it is in the second of those pages.
        assert_eq!(stage.enlarge(Some(8)), Some(1));
        assert_eq!(stage.show_page(1), (10..19).collect::<Vec<_>>());
        assert_eq!((stage.page(), stage.pages()), (&[16, 17, 18, 19, 20, 21][..], (1, 4)));
        assert_eq!((stage.enlarged(), stage.enlarged_tile()), (Some(18), Some(2)));
        assert_eq!(stage.enlarge(Some(9)), None, "in the same page");
        assert_eq!(stage.next(true), Some(10));
        stage.show_page(3);
        assert_eq!((stage.enlarged(), stage.enlarged_tile()), (Some(19), None), "elsewhere");
        assert_eq!(stage.enlarge(None), Some(1));
        stage.show_page(1);
        assert!(stage.page().contains(&19));
    }

    #[test]
    fn stays_within_what_there_is() {
        let mut stage = stage(3, 2);
        assert_eq!((stage.next_page(false), stage.next(true)), (None, None));
        stage.show_page(7);
        assert_eq!((stage.page(), stage.pages()), (&[12][..], (1, 2)));
        stage.enlarge(Some(9));
        assert_eq!(stage.enlarged(), None);
        stage.enlarge(Some(2));
        assert_eq!(stage.next(true), None);
        let none = self::stage(0, 6);
        assert_eq!((none.page(), none.pages()), (&[][..], (0, 1)));
        let mut one = self::stage(1, 6);
        one.enlarge(None);
        assert_eq!(one.enlarged(), Some(10), "nothing to go back to");
    }

    #[test]
    fn receives_only_what_is_seen() {
        let mut stage = stage(4, 6);
        let small = |stage: &Stage, large, few| {
            (0..4).filter(|i| stage.takes_small(*i, large, few)).collect::<Vec<_>>()
        };
        assert_eq!(small(&stage, None, true), [0, 1, 2, 3]);
        stage.enlarge(Some(1));
        assert_eq!(small(&stage, Some(Large::Starting), false), [0, 1, 2, 3]);
        assert_eq!(small(&stage, Some(Large::Shown), false), [0, 2, 3]);
        assert_eq!(small(&stage, Some(Large::Starting), true), [0; 0], "it needs the decoder");
        assert_eq!(small(&stage, Some(Large::Settled), true), [0, 2, 3]);
        stage.immersive = true;
        assert_eq!(small(&stage, Some(Large::Starting), false), [1], "until the large one");
        assert_eq!(small(&stage, Some(Large::Shown), false), [0; 0]);
    }
}
