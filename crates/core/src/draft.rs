//! A device as someone typed it, before it is saved.

use crate::{SavedDevice, split_port};

#[derive(Debug, Clone, Default)]
pub struct Draft {
    pub driver: String,
    /// What to call it. Empty goes by its address.
    pub name: String,
    /// With its port, if it is not the usual one.
    pub address: String,
    pub username: String,
    /// What names it in the maker's cloud.
    pub cloud: String,
    pub use_cloud: bool,
    /// Whether the cloud wants an account, which is then all there is to tell: see
    /// [`nvr_device::Driver::cloud_by_account`].
    pub by_account: bool,
}

/// What is missing for a device to be reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    Address,
    /// It does not look like one.
    CloudId,
    /// The user of the account.
    Account,
}

impl Draft {
    /// With what is already known of it, if it was saved before: that is also where its id
    /// comes from. The name is empty if neither it nor the address was given.
    pub fn check(self, old: Option<&SavedDevice>) -> Result<SavedDevice, Missing> {
        let account = self.by_account && self.use_cloud;
        let (host, port) =
            if account { (String::new(), None) } else { split_port(self.address.trim()) };
        let cloud = if account { &self.username } else { &self.cloud };
        let cloud: String = cloud.chars().filter(|c| !c.is_whitespace()).collect();
        let looks_right =
            (8..=64).contains(&cloud.len()) && cloud.chars().all(|c| c.is_ascii_alphanumeric());
        if account && cloud.is_empty() {
            return Err(Missing::Account);
        }
        if self.use_cloud && !account && !looks_right {
            return Err(Missing::CloudId);
        }
        if host.is_empty() && !self.use_cloud {
            return Err(Missing::Address);
        }
        let name = match self.name.trim() {
            "" => host.clone(),
            name => name.to_owned(),
        };
        let cloud = Some(cloud).filter(|c| !c.is_empty());
        // Another device may be on another cloud.
        let same = |old: &&SavedDevice| old.driver == self.driver && old.cloud == cloud;
        let cloud_via = old.filter(same).and_then(|old| old.cloud_via.clone());
        Ok(SavedDevice {
            name,
            driver: self.driver,
            host,
            port,
            username: self.username.trim().to_owned(),
            cloud,
            cloud_via,
            use_cloud: self.use_cloud,
            ..old.cloned().unwrap_or_default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_a_way_to_reach_it() {
        let draft = Draft { address: " 10.0.0.2:8000 ".into(), ..Draft::default() };
        let device = draft.clone().check(None).unwrap();
        assert_eq!((device.name.as_str(), device.port), ("10.0.0.2", Some(8000)));
        let nothing = Draft::default();
        assert_eq!(nothing.clone().check(None), Err(Missing::Address));
        let cloud = |id: &str| Draft { cloud: id.into(), use_cloud: true, ..nothing.clone() };
        assert_eq!(cloud("").check(None), Err(Missing::CloudId));
        assert_eq!(cloud("1234-5678").check(None), Err(Missing::CloudId));
        let device = cloud("1234 5678 9abc").check(None).unwrap();
        assert_eq!((device.name.as_str(), device.cloud.as_deref()), ("", Some("123456789abc")));
        let account = Draft {
            address: "10.0.0.2".into(),
            username: " me@example.com ".into(),
            use_cloud: true,
            by_account: true,
            ..Draft::default()
        };
        let device = account.clone().check(None).unwrap();
        assert_eq!((device.host.as_str(), device.cloud.as_deref()), ("", Some("me@example.com")));
        let nobody = Draft { username: " ".into(), ..account.clone() };
        assert_eq!(nobody.check(None), Err(Missing::Account));
        let local = Draft { use_cloud: false, ..account }.check(None).unwrap();
        assert_eq!((local.host.as_str(), local.cloud), ("10.0.0.2", None));
        let old = SavedDevice { id: "7".into(), host: "old".into(), ..SavedDevice::default() };
        let new = draft.check(Some(&old)).unwrap();
        assert_eq!((new.id.as_str(), new.host.as_str()), ("7", "10.0.0.2"));
    }
}
