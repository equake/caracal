//! Copies of the settings of a device from before each change.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::private;

/// Keeps what a device had under `name`. `device` and `name` may be any text, and `at` is a
/// time that sorts well. Never replaces an older copy.
pub fn keep(dir: &Path, device: &str, at: &str, name: &str, data: &[u8]) -> io::Result<PathBuf> {
    let dir = dir.join(file_name(device));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(file_name(&format!("{at} {name}.json")));
    let mut out = private::open(OpenOptions::new().create_new(true), &path)?;
    out.write_all(data)?;
    out.sync_all()?;
    Ok(path)
}

/// Keeps a whole copy of the settings of a device, made at `at`, a time that sorts well.
pub fn save_copy(dir: &Path, device: &str, at: &str, data: &[u8]) -> io::Result<PathBuf> {
    let dir = dir.join(file_name(device)).join(COPIES);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(file_name(&format!("{at}.json")));
    let mut out = private::open(OpenOptions::new().create_new(true), &path)?;
    out.write_all(data)?;
    out.sync_all()?;
    Ok(path)
}

/// The whole copies of a device, newest first, with the time each was made.
pub fn copies(dir: &Path, device: &str) -> Vec<(String, PathBuf)> {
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

/// Some characters are not allowed everywhere, and others would lead to other folders.
pub(crate) fn file_name(text: &str) -> String {
    let allowed = |c: char| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.');
    let name: String = text.chars().map(|c| if allowed(c) { c } else { '-' }).collect();
    if name.trim_matches(['.', ' ']).is_empty() { "unnamed".into() } else { name }
}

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
