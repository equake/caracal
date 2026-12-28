//! Every driver there is. A new brand is added here, and all the apps have it.

use std::sync::Arc;

use nvr_device::Driver;
use nvr_driver_arenti::ArentiDriver;
use nvr_driver_dahua::DahuaDriver;
use nvr_driver_xmeye::XmeyeDriver;

/// The first one is suggested for new devices.
pub fn all() -> Vec<Arc<dyn Driver>> {
    vec![Arc::new(XmeyeDriver), Arc::new(DahuaDriver::new()), Arc::new(ArentiDriver::default())]
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    #[test]
    fn can_be_told_apart() {
        let all = super::all();
        let ids: HashSet<_> = all.iter().map(|d| d.id()).collect();
        let names: HashSet<_> = all.iter().map(|d| d.name()).collect();
        assert_eq!((ids.len(), names.len()), (all.len(), all.len()));
        // Saved with the devices of the users: these can never change.
        assert!(ids.contains("xmeye") && ids.contains("dahua") && ids.contains("arenti"));
    }
}
