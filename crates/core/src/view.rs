//! Channels of any of the saved devices, put together by the user.

use std::sync::Arc;

use nvr_device::ChannelId;
use serde::{Deserialize, Serialize};

use crate::{Layout, Member, Place, Registry, SavedDevice, VirtualDevice};

/// A channel of a saved device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    /// The id of the device.
    pub device: String,
    pub channel: u16,
}

/// A place in a view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slot {
    /// What the layout of the view calls it, as it does the channels of a device.
    pub id: u16,
    /// `None` once the device was removed: the place is vacant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    /// What was there, while vacant.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub was: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedView {
    /// Empty until first saved. Never that of a device.
    pub id: String,
    pub name: String,
    pub slots: Vec<Slot>,
    /// Without the choices for each camera, which stay with its device.
    #[serde(default, skip_serializing_if = "Layout::is_default")]
    pub layout: Layout,
}

impl SavedView {
    pub fn ids(&self) -> Vec<u16> {
        self.slots.iter().map(|s| s.id).collect()
    }

    /// The devices it has channels of, each once.
    pub fn devices<'a>(&self, registry: &'a Registry) -> Vec<&'a SavedDevice> {
        let mut all: Vec<&SavedDevice> = vec![];
        for source in self.slots.iter().filter_map(|s| s.source.as_ref()) {
            if all.iter().all(|d| d.id != source.device) {
                all.extend(registry.device(&source.device));
            }
        }
        all
    }

    /// Itself as a device, made of those of [`Self::devices`].
    pub fn device(&self, registry: &Registry, members: Vec<Arc<Member>>) -> VirtualDevice {
        let member = |s: &Source| {
            let i = members.iter().position(|m| m.id == s.device)?;
            Some((i, ChannelId(s.channel)))
        };
        let place = |slot: &Slot| Place {
            id: ChannelId(slot.id),
            name: match &slot.source {
                Some(source) => registry.channel_name(source),
                None => slot.was.clone(),
            },
            from: slot.source.as_ref().and_then(member),
        };
        VirtualDevice::new(self.slots.iter().map(place).collect(), members)
    }

    pub fn has(&self, source: &Source) -> bool {
        self.slots.iter().any(|s| s.source.as_ref() == Some(source))
    }

    /// Takes a channel out, or puts it in the first vacant place, or else at the end.
    pub fn toggle(&mut self, source: Source) {
        if let Some(i) = self.slots.iter().position(|s| s.source.as_ref() == Some(&source)) {
            return self.remove(i);
        }
        let order: Vec<usize> = self.layout.arrange(&self.ids()).iter().map(|(i, _)| *i).collect();
        match order.into_iter().find(|i| self.slots[*i].source.is_none()) {
            Some(i) => {
                let id = self.slots[i].id;
                self.slots[i] = Slot { id, source: Some(source), was: String::new() };
            }
            None => {
                let used = self.ids();
                let Some(id) = (0..=u16::MAX).find(|id| !used.contains(id)) else { return };
                self.slots.push(Slot { id, source: Some(source), was: String::new() });
            }
        }
    }

    /// Without its place.
    pub fn remove(&mut self, i: usize) {
        if i < self.slots.len() {
            let slot = self.slots.remove(i);
            self.layout.forget(slot.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_vacant_places_first() {
        let source = |channel| Source { device: "a".into(), channel };
        let mut view = SavedView::default();
        for channel in [4, 5, 6] {
            view.toggle(source(channel));
        }
        assert_eq!(view.ids(), [0, 1, 2]);
        view.layout.shift(&[0, 1, 2], 2, false);
        view.layout.toggle(1);
        view.toggle(source(5));
        assert!(!view.has(&source(5)));
        assert_eq!((view.ids(), &view.layout.order[..]), (vec![0, 2], &[0, 2][..]));
        assert!(view.layout.hidden.is_empty(), "the id may be used again");
        view.slots[0].source = None;
        view.toggle(source(7));
        assert_eq!(view.slots[0].source, Some(source(7)));
        view.toggle(source(8));
        assert_eq!(view.ids(), [0, 2, 1]);
    }
}
