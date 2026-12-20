//! Copies of the settings of a device: from before each change, and whole ones.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::names::file_name;
use crate::{clock, private};

/// Those of one device.
pub struct Backups {
    dir: PathBuf,
    /// Any text.
    device: String,
}

impl Backups {
    pub fn new(dir: PathBuf, device: String) -> Self {
        Self { dir, device }
    }

    /// Keeps what the device had under `name`. Never replaces an older copy.
    pub fn keep(&self, name: &str, data: &[u8]) -> io::Result<()> {
        let path = keep(&self.dir, &self.device, &clock::stamp(), name, data)?;
        log::info!("old settings kept in {}", path.display());
        Ok(())
    }

    /// Keeps a whole copy of the settings.
    pub fn save(&self, data: &[u8]) -> io::Result<()> {
        let path = save_copy(&self.dir, &self.device, &clock::stamp(), data)?;
        log::info!("settings copied to {}", path.display());
        Ok(())
    }

    /// The whole copies, newest first, with the time each was made: see [`shown_time`].
    pub fn copies(&self) -> Vec<(String, PathBuf)> {
        copies(&self.dir, &self.device)
    }
}

/// `2026-12-17 14-05-09.123` as `2026-12-17 14:05:09`.
pub fn shown_time(at: &str) -> String {
    let Some((day, time)) = at.split_once(' ') else { return at.into() };
    let time = time.split('.').next().unwrap_or(time).replace('-', ":");
    format!("{day} {time}")
}

/// Keeps what a device had under `name`. `device` and `name` may be any text, and `at` is a
/// time that sorts well. Never replaces an older copy.
fn keep(dir: &Path, device: &str, at: &str, name: &str, data: &[u8]) -> io::Result<PathBuf> {
    let dir = dir.join(file_name(device));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(file_name(&format!("{at} {name}.json")));
    let mut out = private::open(OpenOptions::new().create_new(true), &path)?;
    out.write_all(data)?;
    out.sync_all()?;
    Ok(path)
}

/// Keeps a whole copy of the settings of a device, made at `at`, a time that sorts well.
fn save_copy(dir: &Path, device: &str, at: &str, data: &[u8]) -> io::Result<PathBuf> {
    let dir = dir.join(file_name(device)).join(COPIES);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(file_name(&format!("{at}.json")));
    let mut out = private::open(OpenOptions::new().create_new(true), &path)?;
    out.write_all(data)?;
    out.sync_all()?;
    Ok(path)
}

/// The whole copies of a device, newest first, with the time each was made.
fn copies(dir: &Path, device: &str) -> Vec<(String, PathBuf)> {
    let dir = dir.join(file_name(device)).join(COPIES);
    let Ok(entries) = std::fs::read_dir(&dir) else { return vec![] };
    let mut copies: Vec<_> = entries
        .filter_map(|e| {
            let path = e.ok()?.path();
            let at = path.file_name()?.to_str()?.strip_suffix(".json")?.to_owned();
            path.is_file().then_some((at, path))
        })
        .collect();
    copies.sort_by(|a, b| b.0.cmp(&a.0));
    copies
}

/// Apart from the copies kept before each change.
const COPIES: &str = "whole copies";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_old_settings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("backups");
        let path = keep(&root, "fe80::1", "2026-12-17 09-05-00", "Record.[0]", b"{}").unwrap();
        assert_eq!(path, root.join("fe80--1/2026-12-17 09-05-00 Record.-0-.json"));
        assert_eq!(std::fs::read(&path).unwrap(), b"{}");
        let again = keep(&root, "fe80::1", "2026-12-17 09-05-00", "Record.[0]", b"other");
        assert_eq!(again.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&path).unwrap(), b"{}");
        let odd = keep(&root, "..", "now", "../../x", b"").unwrap();
        assert_eq!(odd, root.join("unnamed/now ..-..-x.json"));
    }

    #[test]
    fn dated_by_themselves() {
        let dir = tempfile::tempdir().unwrap();
        let backups = Backups::new(dir.path().into(), "cam".into());
        backups.keep("Record", b"{}").unwrap();
        backups.save(b"all").unwrap();
        let [(at, path)] = &backups.copies()[..] else { panic!("one whole copy") };
        assert_eq!(std::fs::read(path).unwrap(), b"all");
        assert_eq!(shown_time(at).len(), "2026-12-17 14:05:09".len());
        assert_eq!(shown_time("2026-12-17 14-05-09.123"), "2026-12-17 14:05:09");
        assert_eq!(shown_time("odd"), "odd");
    }

    #[test]
    fn whole_copies() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(copies(dir.path(), "cam"), []);
        keep(dir.path(), "cam", "2026-12-17 09-05-00", "Record", b"{}").unwrap();
        let old = save_copy(dir.path(), "cam", "2026-12-17 09-05-00", b"old").unwrap();
        let new = save_copy(dir.path(), "cam", "2026-12-18 10-00-00", b"new").unwrap();
        assert!(save_copy(dir.path(), "cam", "2026-12-18 10-00-00", b"x").is_err());
        let found = copies(dir.path(), "cam");
        let at = |s: &str| s.to_owned();
        assert_eq!(found, [(at("2026-12-18 10-00-00"), new), (at("2026-12-17 09-05-00"), old)]);
        assert_eq!(copies(dir.path(), "other"), []);
    }

    #[cfg(unix)]
    #[test]
    fn only_the_owner_reads_them() {
        let dir = tempfile::tempdir().unwrap();
        let kept = keep(dir.path(), "cam", "now", "Record", b"{}").unwrap();
        let copy = save_copy(dir.path(), "cam", "now", b"{}").unwrap();
        assert_eq!([kept, copy].map(|p| private::mode(&p)), [0o600; 2]);
    }
}
