//! The user's saved devices.

use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use nvr_device::{Credentials, Endpoint};
use serde::{Deserialize, Serialize};

use crate::{Layout, Models, SavedView, Source, private};

const VERSION: u32 = 1;

/// Where passwords live. They are never written to the registry file.
///
/// Calls may block, even on a prompt to unlock the vault: keep them off the UI thread.
pub trait Secrets: Send + Sync {
    /// `None` when nothing is stored under `id`.
    fn get(&self, id: &str) -> Result<Option<String>, String>;
    fn set(&self, id: &str, secret: &str) -> Result<(), String>;
    /// Succeeds if there was nothing to delete.
    fn delete(&self, id: &str) -> Result<(), String>;
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDevice {
    /// Also the key of the password in [`Secrets`]. Empty until first saved.
    pub id: String,
    pub name: String,
    /// The id of the driver that speaks to it.
    pub driver: String,
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    pub username: String,
    /// What names it in the maker's cloud, such as its serial number, or the account there:
    /// kept once known, even if not used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<String>,
    /// Whether to reach it through the cloud when `host` does not answer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub use_cloud: bool,
    /// Which cloud reached it, as the driver named it: the same one is taken next
    /// time, until the number in `cloud` changes or the device is removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_via: Option<String>,
    /// Where the account in `cloud` was made, if the cloud wants one, and which of its
    /// cameras this is.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cloud_country: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cloud_camera: String,
    #[serde(default, skip_serializing_if = "Layout::is_default")]
    pub layout: Layout,
    /// As the device told the last time, to choose from without connecting.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub channels: Vec<SavedChannel>,
}

impl SavedDevice {
    /// Without the account, if there is one: see [`crate::Hub::reach`].
    pub(crate) fn endpoint(&self, password: String) -> Endpoint {
        Endpoint {
            host: self.host.clone(),
            port: self.port,
            credentials: Credentials { username: self.username.clone(), password },
            // If the user chose to reach it there.
            cloud: self.cloud.clone().filter(|c| self.use_cloud && !c.is_empty()),
            cloud_via: self.cloud_via.clone().filter(|v| !v.is_empty()),
            account: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedChannel {
    pub id: u16,
    pub name: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct File {
    version: u32,
    devices: Vec<SavedDevice>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    views: Vec<SavedView>,
    #[serde(default, skip_serializing_if = "Models::is_empty")]
    models: Models,
    /// `None` for the system's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    appearance: Option<Appearance>,
    /// Told only when they are not wanted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    no_previews: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    no_fades: bool,
    /// The screen turns off by itself, also while the app is in use.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    lets_sleep: bool,
}

/// `None` where it is used stands for the system's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    Light,
    Dark,
}

pub struct Registry {
    path: PathBuf,
    file: File,
}

impl Registry {
    /// An absent file is an empty registry. One that cannot be understood is an
    /// error, and is left alone.
    pub fn open(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        let file = match std::fs::read(&path) {
            Ok(data) => parse(&data)?,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                File { version: VERSION, ..File::default() }
            }
            Err(e) => return Err(e),
        };
        Ok(Self { path, file })
    }

    pub fn devices(&self) -> &[SavedDevice] {
        &self.file.devices
    }

    pub fn device(&self, id: &str) -> Option<&SavedDevice> {
        self.file.devices.iter().find(|d| d.id == id)
    }

    pub fn views(&self) -> &[SavedView] {
        &self.file.views
    }

    pub fn view(&self, id: &str) -> Option<&SavedView> {
        self.file.views.iter().find(|v| v.id == id)
    }

    /// What each model of camera can do.
    pub fn models(&self) -> &Models {
        &self.file.models
    }

    /// The layout of a device or of a view. The choices for each camera always come from
    /// its device, so they are the same everywhere.
    pub fn layout(&self, id: &str) -> Layout {
        let Some(view) = self.view(id) else {
            return self.device(id).map(|d| d.layout.clone()).unwrap_or_default();
        };
        let camera = |source: &Source| {
            self.device(&source.device)?.layout.cameras.get(&source.channel).cloned()
        };
        let cameras = view.slots.iter().filter_map(|s| Some((s.id, camera(s.source.as_ref()?)?)));
        Layout { cameras: cameras.collect(), ..view.layout.clone() }
    }

    /// Saves the layout of a device or of a view, and what the models can do. An unknown id
    /// is for a device that is not in the list.
    pub fn save_layout(&mut self, id: &str, layout: Layout, models: Models) -> io::Result<()> {
        let mut file = File { models, ..self.file.clone() };
        if let Some(view) = file.views.iter_mut().find(|v| v.id == id) {
            let mut cameras = layout.cameras;
            view.layout = Layout { cameras: Default::default(), ..layout };
            for slot in &view.slots {
                let (Some(camera), Some(source)) = (cameras.remove(&slot.id), &slot.source) else {
                    continue;
                };
                if let Some(device) = file.devices.iter_mut().find(|d| d.id == source.device) {
                    device.layout.cameras.insert(source.channel, camera);
                }
            }
        } else if let Some(device) = file.devices.iter_mut().find(|d| d.id == id) {
            device.layout = layout;
        }
        let same = file.models == self.file.models
            && file.devices == self.file.devices
            && file.views == self.file.views;
        if same { Ok(()) } else { self.write(file) }
    }

    /// Keeps what a device told when it connected.
    pub fn learn(&mut self, id: &str, info: &nvr_device::DeviceInfo) -> io::Result<()> {
        let Some(old) = self.device(id) else { return Ok(()) };
        let channel = |c: &nvr_device::Channel| SavedChannel { id: c.id.0, name: c.name.clone() };
        let new = SavedDevice {
            channels: info.channels.iter().map(channel).collect(),
            cloud: old.cloud.clone().or_else(|| info.cloud_id.clone()),
            cloud_via: old.cloud_via.clone().or_else(|| info.cloud_via.clone()),
            ..old.clone()
        };
        if new == *old { Ok(()) } else { self.save(new).map(drop) }
    }

    /// The name of a channel, as last told.
    pub fn channel_name(&self, source: &Source) -> String {
        let device = self.device(&source.device);
        let channel = device.and_then(|d| d.channels.iter().find(|c| c.id == source.channel));
        channel.map_or_else(|| format!("CH{}", source.channel + 1), |c| c.name.clone())
    }

    /// The one the user chose, or `None` for the system's.
    pub fn language(&self) -> Option<&str> {
        self.file.language.as_deref()
    }

    pub fn save_language(&mut self, language: Option<String>) -> io::Result<()> {
        self.write(File { language, ..self.file.clone() })
    }

    pub fn appearance(&self) -> Option<Appearance> {
        self.file.appearance
    }

    pub fn save_appearance(&mut self, appearance: Option<Appearance>) -> io::Result<()> {
        self.write(File { appearance, ..self.file.clone() })
    }

    /// Whether to keep the last picture of each device.
    pub fn previews(&self) -> bool {
        !self.file.no_previews
    }

    pub fn save_previews(&mut self, wanted: bool) -> io::Result<()> {
        self.write(File { no_previews: !wanted, ..self.file.clone() })
    }

    /// Whether the buttons over a picture come and go little by little.
    pub fn fades(&self) -> bool {
        !self.file.no_fades
    }

    /// Whether to keep the screen on while the app is in use.
    pub fn awake(&self) -> bool {
        !self.file.lets_sleep
    }

    pub fn save_awake(&mut self, wanted: bool) -> io::Result<()> {
        self.write(File { lets_sleep: !wanted, ..self.file.clone() })
    }

    pub fn save_fades(&mut self, wanted: bool) -> io::Result<()> {
        self.write(File { no_fades: !wanted, ..self.file.clone() })
    }

    /// Adds the device, or replaces the one with the same id. Returns the id.
    pub fn save(&mut self, mut device: SavedDevice) -> io::Result<String> {
        let mut devices = self.file.devices.clone();
        if device.id.is_empty() {
            device.id = self.new_id();
        }
        let id = device.id.clone();
        match devices.iter_mut().find(|d| d.id == id) {
            Some(old) => *old = device,
            None => devices.push(device),
        }
        self.write(File { devices, ..self.file.clone() })?;
        Ok(id)
    }

    /// Adds the view, or replaces the one with the same id. Returns the id.
    pub fn save_view(&mut self, mut view: SavedView) -> io::Result<String> {
        let mut views = self.file.views.clone();
        if view.id.is_empty() {
            view.id = self.new_id();
        }
        let id = view.id.clone();
        match views.iter_mut().find(|v| v.id == id) {
            Some(old) => *old = view,
            None => views.push(view),
        }
        self.write(File { views, ..self.file.clone() })?;
        Ok(id)
    }

    /// A device or a view. The channels of a device leave their places in views vacant.
    pub fn remove(&mut self, id: &str) -> io::Result<()> {
        let mut file = self.file.clone();
        file.devices.retain(|d| d.id != id);
        file.views.retain(|v| v.id != id);
        for slot in file.views.iter_mut().flat_map(|v| &mut v.slots) {
            if let Some(source) = slot.source.take_if(|s| s.device == id) {
                slot.was = self.channel_name(&source);
            }
        }
        self.write(file)
    }

    /// Not used by any device or view.
    fn new_id(&self) -> String {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let free = |id: &String| self.device(id).is_none() && self.view(id).is_none();
        (now..).map(|n| format!("{n:x}")).find(free).unwrap()
    }

    /// Replaces the file in one step, so a crash leaves the old or the new one.
    fn write(&mut self, file: File) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let temp = self.path.with_extension("tmp");
        let mut options = std::fs::OpenOptions::new();
        let mut out = private::open(options.create(true).truncate(true), &temp)?;
        out.write_all(&serde_json::to_vec_pretty(&file)?)?;
        out.sync_all()?;
        drop(out);
        std::fs::rename(&temp, &self.path)?;
        self.file = file;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn parse(data: &[u8]) -> io::Result<File> {
    let file: File = serde_json::from_slice(data)?;
    if file.version != VERSION {
        let message = format!("saved by another version of the app (format {})", file.version);
        return Err(io::Error::new(ErrorKind::InvalidData, message));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(name: &str) -> SavedDevice {
        SavedDevice { name: name.into(), host: "10.0.0.1".into(), ..Default::default() }
    }

    #[test]
    fn saves_edits_and_removes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/devices.json");
        let mut reg = Registry::open(&path).unwrap();
        let a = reg.save(device("a")).unwrap();
        let b = reg.save(device("b")).unwrap();
        assert_ne!(a, b);
        let layout = Layout { per_page: 4, ..Default::default() };
        reg.save(SavedDevice { id: a.clone(), port: Some(8000), layout, ..device("a2") }).unwrap();

        let models = Models::from([("Dome".to_owned(), Default::default())]);
        reg.save_layout("", Layout::default(), models.clone()).unwrap();
        reg.save_language(Some("pt".into())).unwrap();
        assert_eq!(reg.appearance(), None);
        reg.save_appearance(Some(Appearance::Light)).unwrap();
        assert!(reg.previews());
        reg.save_previews(false).unwrap();
        assert!(reg.fades());
        reg.save_fades(false).unwrap();
        assert!(reg.awake());
        reg.save_awake(false).unwrap();

        let mut reg = Registry::open(&path).unwrap();
        assert_eq!(reg.models(), &models);
        assert_eq!(reg.devices().len(), 2);
        assert_eq!((reg.devices()[0].name.as_str(), reg.devices()[0].port), ("a2", Some(8000)));
        assert_eq!((reg.devices()[0].layout.per_page, reg.devices()[1].layout.per_page), (4, 0));
        reg.remove(&a).unwrap();
        assert_eq!(reg.language(), Some("pt"));
        assert_eq!(reg.appearance(), Some(Appearance::Light));
        assert!(!reg.previews() && !reg.fades() && !reg.awake());
        let reg = Registry::open(&path).unwrap();
        assert_eq!(reg.models(), &models);
        assert_eq!(reg.devices().iter().map(|d| &d.id).collect::<Vec<_>>(), [&b]);
    }

    #[test]
    fn views_refer_to_devices() {
        use crate::Camera;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let mut reg = Registry::open(&path).unwrap();
        let (a, b) = (reg.save(device("a")).unwrap(), reg.save(device("b")).unwrap());
        let channel = |i, name: &str| nvr_device::Channel {
            id: nvr_device::ChannelId(i),
            name: name.into(),
            model: None,
            moves: None,
            presets: vec![],
        };
        let channels = vec![channel(0, "Gate"), channel(1, "Yard")];
        let cloud_id = Some("0123456789".to_owned());
        reg.learn(
            &a,
            &nvr_device::DeviceInfo { model: "".into(), channels, cloud_id, cloud_via: None },
        )
        .unwrap();
        assert_eq!(reg.device(&a).unwrap().cloud.as_deref(), Some("0123456789"));

        let source = |device: &String, channel| Source { device: device.clone(), channel };
        let mut view = SavedView { name: "Both".into(), ..Default::default() };
        view.toggle(source(&b, 3));
        view.toggle(source(&a, 1));
        let id = reg.save_view(view).unwrap();
        assert!(reg.device(&id).is_none());
        // What is chosen for a camera in the view is for its device.
        let mut layout = reg.layout(&id);
        layout.per_page = 9;
        let camera = Camera { open: true, shape: Some((1920, 1080)), ..Default::default() };
        layout.cameras.insert(1, camera);
        reg.save_layout(&id, layout.clone(), Models::default()).unwrap();
        let mut reg = Registry::open(&path).unwrap();
        assert_eq!(reg.layout(&id), layout);
        assert!(
            reg.layout(&a).cameras[&1].open && reg.view(&id).unwrap().layout.cameras.is_empty()
        );
        assert_eq!(reg.layout(&a).per_page, 0);

        reg.remove(&a).unwrap();
        let slots = &reg.view(&id).unwrap().slots;
        assert_eq!((&slots[1].source, slots[1].was.as_str()), (&None, "Yard"));
        assert_eq!(slots[0].source, Some(source(&b, 3)));
        assert_eq!(reg.channel_name(&source(&b, 3)), "CH4");
        reg.remove(&id).unwrap();
        assert_eq!((reg.views().len(), reg.devices().len()), (0, 1));
    }

    #[test]
    fn refuses_files_it_does_not_understand() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        for content in ["{oops", r#"{"version":99,"devices":[]}"#] {
            std::fs::write(&path, content).unwrap();
            assert!(Registry::open(&path).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        }
    }

    #[test]
    fn a_failed_write_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file/devices.json");
        let mut reg = Registry::open(&path).unwrap();
        std::fs::write(dir.path().join("file"), "in the way").unwrap();
        assert!(reg.save(device("a")).is_err());
        assert!(reg.devices().is_empty());
    }

    #[test]
    fn keeps_the_cloud_that_worked_until_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let mut reg = Registry::open(&path).unwrap();
        let mut saved = device("a");
        saved.cloud = Some("0123456789".into());
        saved.use_cloud = true;
        let id = reg.save(saved).unwrap();
        let info = |via: Option<&str>| nvr_device::DeviceInfo {
            model: String::new(),
            channels: vec![],
            cloud_id: None,
            cloud_via: via.map(str::to_owned),
        };
        // Reached through Easy4IP, or on the local network: no cloud is remembered.
        reg.learn(&id, &info(Some("easy4ip"))).unwrap();
        reg.learn(&id, &info(None)).unwrap();
        let learned = reg.device(&id).unwrap();
        assert_eq!(learned.cloud_via.as_deref(), Some("easy4ip"));
        let endpoint = learned.endpoint("secret".into());
        assert_eq!(endpoint.cloud_via.as_deref(), Some("easy4ip"));
        // Editing the device keeps it.
        let draft = crate::Draft {
            driver: learned.driver.clone(),
            address: "10.0.0.2".into(),
            cloud: "0123456789".into(),
            use_cloud: true,
            ..Default::default()
        };
        let edited = draft.check(Some(learned)).unwrap();
        assert_eq!(edited.cloud_via.as_deref(), Some("easy4ip"));
        // Unless it became another device.
        let draft = |driver: &str, cloud: &str| crate::Draft {
            driver: driver.into(),
            cloud: cloud.into(),
            use_cloud: true,
            ..Default::default()
        };
        let other = draft(&learned.driver, "9876543210").check(Some(learned)).unwrap();
        assert_eq!(other.cloud_via, None);
        let other = draft("another", "0123456789").check(Some(learned)).unwrap();
        assert_eq!(other.cloud_via, None);
        // Removed and added again, it is chosen anew.
        reg.remove(&id).unwrap();
        let again = crate::Draft {
            driver: "dahua".into(),
            cloud: "0123456789".into(),
            use_cloud: true,
            ..Default::default()
        }
        .check(None)
        .unwrap();
        assert_eq!(again.cloud_via, None);
    }

    #[cfg(unix)]
    #[test]
    fn only_the_owner_reads_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        // As older versions left them.
        for old in [&path, &path.with_extension("tmp")] {
            std::fs::write(old, r#"{"version":1,"devices":[]}"#).unwrap();
            std::fs::set_permissions(old, PermissionsExt::from_mode(0o664)).unwrap();
        }
        Registry::open(&path).unwrap().save(device("a")).unwrap();
        assert_eq!(private::mode(&path), 0o600);
    }
}
