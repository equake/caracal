//! Copies of the settings of a device from before each change.

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Keeps what a device had under `name`. `device` and `name` may be any text, and `at` is a
/// time that sorts well. Never replaces an older copy.
pub fn keep(dir: &Path, device: &str, at: &str, name: &str, data: &[u8]) -> io::Result<PathBuf> {
    let dir = dir.join(file_name(device));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(file_name(&format!("{at} {name}.json")));
    let mut out = File::create_new(&path)?;
    out.write_all(data)?;
    out.sync_all()?;
    Ok(path)
}

/// Some characters are not allowed everywhere, and others would lead to other folders.
fn file_name(text: &str) -> String {
    let allowed = |c: char| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.');
    let name: String = text.chars().map(|c| if allowed(c) { c } else { '-' }).collect();
    if name.trim_matches(['.', ' ']).is_empty() { "unnamed".into() } else { name }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies() {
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
}
