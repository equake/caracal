//! The user's saved devices.

use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::{Layout, Models, private};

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
    /// What names it in the maker's cloud, such as its serial number: kept once known,
    /// even if not used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<String>,
    /// Whether to reach it through the cloud when `host` does not answer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub use_cloud: bool,
    #[serde(default, skip_serializing_if = "Layout::is_default")]
    pub layout: Layout,
}

#[derive(Clone, Serialize, Deserialize)]
struct File {
    version: u32,
    devices: Vec<SavedDevice>,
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
            Err(e) if e.kind() == ErrorKind::NotFound => File {
                version: VERSION,
                devices: vec![],
                models: Models::default(),
                language: None,
                appearance: None,
                no_previews: false,
                no_fades: false,
            },
            Err(e) => return Err(e),
        };
        Ok(Self { path, file })
    }

    pub fn devices(&self) -> &[SavedDevice] {
        &self.file.devices
    }

    /// What each model of camera can do.
    pub fn models(&self) -> &Models {
        &self.file.models
    }

    pub fn save_models(&mut self, models: Models) -> io::Result<()> {
        self.write(File { models, ..self.file.clone() })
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

    pub fn save_fades(&mut self, wanted: bool) -> io::Result<()> {
        self.write(File { no_fades: !wanted, ..self.file.clone() })
    }

    /// Adds the device, or replaces the one with the same id. Returns the id.
    pub fn save(&mut self, mut device: SavedDevice) -> io::Result<String> {
        let mut devices = self.file.devices.clone();
        if device.id.is_empty() {
            device.id = new_id(&devices);
        }
        let id = device.id.clone();
        match devices.iter_mut().find(|d| d.id == id) {
            Some(old) => *old = device,
            None => devices.push(device),
        }
        self.write(File { devices, ..self.file.clone() })?;
        Ok(id)
    }

    /// Where to reach the device through the cloud, if the user chose to.
    pub fn cloud_of(device: &SavedDevice) -> Option<String> {
        device.cloud.clone().filter(|c| device.use_cloud && !c.is_empty())
    }

    pub fn remove(&mut self, id: &str) -> io::Result<()> {
        let devices = self.file.devices.iter().filter(|d| d.id != id).cloned().collect();
        self.write(File { devices, ..self.file.clone() })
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

fn new_id(devices: &[SavedDevice]) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    (now..).map(|n| format!("{n:x}")).find(|id| devices.iter().all(|d| d.id != *id)).unwrap()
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
        reg.save_models(models.clone()).unwrap();
        reg.save_language(Some("pt".into())).unwrap();
        assert_eq!(reg.appearance(), None);
        reg.save_appearance(Some(Appearance::Light)).unwrap();
        assert!(reg.previews());
        reg.save_previews(false).unwrap();
        assert!(reg.fades());
        reg.save_fades(false).unwrap();

        let mut reg = Registry::open(&path).unwrap();
        assert_eq!(reg.models(), &models);
        assert_eq!(reg.devices().len(), 2);
        assert_eq!((reg.devices()[0].name.as_str(), reg.devices()[0].port), ("a2", Some(8000)));
        assert_eq!((reg.devices()[0].layout.per_page, reg.devices()[1].layout.per_page), (4, 0));
        reg.remove(&a).unwrap();
        assert_eq!(reg.language(), Some("pt"));
        assert_eq!(reg.appearance(), Some(Appearance::Light));
        assert!(!reg.previews() && !reg.fades());
        let reg = Registry::open(&path).unwrap();
        assert_eq!(reg.models(), &models);
        assert_eq!(reg.devices().iter().map(|d| &d.id).collect::<Vec<_>>(), [&b]);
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
