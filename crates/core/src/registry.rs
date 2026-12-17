//! The user's saved devices.

use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::{Layout, Models};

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
    #[serde(default, skip_serializing_if = "Layout::is_default")]
    pub layout: Layout,
}

#[derive(Serialize, Deserialize)]
struct File {
    version: u32,
    devices: Vec<SavedDevice>,
    #[serde(default, skip_serializing_if = "Models::is_empty")]
    models: Models,
}

pub struct Registry {
    path: PathBuf,
    devices: Vec<SavedDevice>,
    models: Models,
}

impl Registry {
    /// An absent file is an empty registry. One that cannot be understood is an
    /// error, and is left alone.
    pub fn open(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        let (devices, models) = match std::fs::read(&path) {
            Ok(data) => parse(&data)?,
            Err(e) if e.kind() == ErrorKind::NotFound => Default::default(),
            Err(e) => return Err(e),
        };
        Ok(Self { path, devices, models })
    }

    pub fn devices(&self) -> &[SavedDevice] {
        &self.devices
    }

    /// What each model of camera can do.
    pub fn models(&self) -> &Models {
        &self.models
    }

    pub fn save_models(&mut self, models: Models) -> io::Result<()> {
        self.write(self.devices.clone(), models)
    }

    /// Adds the device, or replaces the one with the same id. Returns the id.
    pub fn save(&mut self, mut device: SavedDevice) -> io::Result<String> {
        let mut devices = self.devices.clone();
        if device.id.is_empty() {
            device.id = new_id(&devices);
        }
        let id = device.id.clone();
        match devices.iter_mut().find(|d| d.id == id) {
            Some(old) => *old = device,
            None => devices.push(device),
        }
        self.write(devices, self.models.clone())?;
        Ok(id)
    }

    pub fn remove(&mut self, id: &str) -> io::Result<()> {
        let devices = self.devices.iter().filter(|d| d.id != id).cloned().collect();
        self.write(devices, self.models.clone())
    }

    /// Replaces the file in one step, so a crash leaves the old or the new one.
    fn write(&mut self, devices: Vec<SavedDevice>, models: Models) -> io::Result<()> {
        let file = File { version: VERSION, devices, models };
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let temp = self.path.with_extension("tmp");
        let mut out = std::fs::File::create(&temp)?;
        out.write_all(&serde_json::to_vec_pretty(&file)?)?;
        out.sync_all()?;
        drop(out);
        std::fs::rename(&temp, &self.path)?;
        self.devices = file.devices;
        self.models = file.models;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn parse(data: &[u8]) -> io::Result<(Vec<SavedDevice>, Models)> {
    let file: File = serde_json::from_slice(data)?;
    if file.version != VERSION {
        let message = format!("saved by another version of the app (format {})", file.version);
        return Err(io::Error::new(ErrorKind::InvalidData, message));
    }
    Ok((file.devices, file.models))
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

        let mut reg = Registry::open(&path).unwrap();
        assert_eq!(reg.models(), &models);
        assert_eq!(reg.devices().len(), 2);
        assert_eq!((reg.devices()[0].name.as_str(), reg.devices()[0].port), ("a2", Some(8000)));
        assert_eq!((reg.devices()[0].layout.per_page, reg.devices()[1].layout.per_page), (4, 0));
        reg.remove(&a).unwrap();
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
}
