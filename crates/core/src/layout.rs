//! What the user chose for the channels of a device.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Refers to channels by id. Those it does not mention, such as a camera installed
/// later, are shown after the others.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Layout {
    pub order: Vec<u16>,
    pub hidden: Vec<u16>,
    /// 0 shows every channel in one page.
    pub per_page: u16,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub motors: BTreeMap<u16, Motor>,
}

/// What a camera can do, as the user says.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Motor {
    /// `None` goes by what the device tells.
    pub moves: Option<bool>,
    /// Has motors for zoom and focus. Devices do not tell.
    pub lens: bool,
    /// Whether the controls are open when the camera is enlarged.
    pub open: bool,
}

impl Layout {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Positions in `channels`, in the chosen order, and whether each one is shown.
    pub fn arrange(&self, channels: &[u16]) -> Vec<(usize, bool)> {
        let mut all: Vec<usize> = (0..channels.len()).collect();
        // Stable, so the ones not mentioned stay as they are, at the end.
        all.sort_by_key(|i| {
            self.order.iter().position(|id| *id == channels[*i]).unwrap_or(usize::MAX)
        });
        all.into_iter().map(|i| (i, !self.hidden.contains(&channels[i]))).collect()
    }

    pub fn toggle(&mut self, id: u16) {
        match self.hidden.iter().position(|h| *h == id) {
            Some(i) => drop(self.hidden.remove(i)),
            None => self.hidden.push(id),
        }
    }

    pub fn motor(&self, id: u16) -> Motor {
        self.motors.get(&id).copied().unwrap_or_default()
    }

    /// Exchanges a channel with its neighbour, shown or not.
    pub fn shift(&mut self, channels: &[u16], id: u16, later: bool) {
        let mut order: Vec<u16> =
            self.arrange(channels).into_iter().map(|(i, _)| channels[i]).collect();
        let Some(from) = order.iter().position(|o| *o == id) else { return };
        let to = if later { from + 1 } else { from.wrapping_sub(1) };
        if to < order.len() {
            order.swap(from, to);
            self.order = order;
        }
    }
}

/// Splits `count` items in pages. Returns the items of `page`, or of the last page
/// if there are not so many, with its number and how many pages there are.
pub fn page(count: usize, per_page: usize, page: usize) -> (std::ops::Range<usize>, usize, usize) {
    let per_page = if per_page == 0 { count.max(1) } else { per_page };
    let pages = count.div_ceil(per_page).max(1);
    let page = page.min(pages - 1);
    (page * per_page..((page + 1) * per_page).min(count), page, pages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arranges_channels() {
        let mut layout = Layout::default();
        assert_eq!(layout.arrange(&[0, 1, 2]), [(0, true), (1, true), (2, true)]);
        layout.shift(&[0, 1, 2], 2, false);
        layout.toggle(1);
        assert_eq!(layout.arrange(&[0, 1, 2]), [(0, true), (2, true), (1, false)]);
        // One channel more, one less.
        assert_eq!(layout.arrange(&[0, 1, 2, 3])[3], (3, true));
        assert_eq!(layout.arrange(&[1, 2]), [(1, true), (0, false)]);

        let before = layout.clone();
        layout.shift(&[0, 1, 2], 0, false);
        layout.shift(&[0, 1, 2], 1, true);
        layout.shift(&[0, 1, 2], 9, true);
        assert_eq!(layout, before, "nowhere to go");
        layout.toggle(1);
        assert_eq!(layout.arrange(&[0, 1, 2])[2], (1, true));
    }

    #[test]
    fn splits_pages() {
        assert_eq!(page(9, 4, 1), (4..8, 1, 3));
        assert_eq!(page(9, 4, 7), (8..9, 2, 3));
        assert_eq!(page(9, 0, 3), (0..9, 0, 1));
        assert_eq!(page(0, 4, 0), (0..0, 0, 1));
        assert_eq!(page(0, 0, 0), (0..0, 0, 1));
    }
}
