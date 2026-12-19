//! The last picture seen of each device, for the list of them.

use std::fs::OpenOptions;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

use crate::backup::file_name;
use crate::private;

fn path(dir: &Path, device: &str) -> PathBuf {
    dir.join(file_name(&format!("{device}.jpg")))
}

/// Replaces the one before in one step.
pub fn save_preview(dir: &Path, device: &str, jpeg: &[u8]) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = path(dir, device);
    let temp = path.with_extension("tmp");
    let mut out = private::open(OpenOptions::new().create(true).truncate(true), &temp)?;
    out.write_all(jpeg)?;
    drop(out);
    std::fs::rename(&temp, &path)
}

/// `None` if there is none.
pub fn preview(dir: &Path, device: &str) -> Option<Vec<u8>> {
    std::fs::read(path(dir, device)).ok()
}

pub fn remove_preview(dir: &Path, device: &str) -> io::Result<()> {
    missing_is_fine(std::fs::remove_file(path(dir, device)))
}

/// Of every device.
pub fn remove_previews(dir: &Path) -> io::Result<()> {
    missing_is_fine(std::fs::remove_dir_all(dir))
}

fn missing_is_fine(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_last_one() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().join("previews");
        assert_eq!(preview(&dir, "a"), None);
        remove_preview(&dir, "a").unwrap();
        remove_previews(&dir).unwrap();
        save_preview(&dir, "a", b"old").unwrap();
        save_preview(&dir, "a", b"new").unwrap();
        save_preview(&dir, "../b", b"other").unwrap();
        assert_eq!(preview(&dir, "a").unwrap(), b"new");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "all in the folder");
        #[cfg(unix)]
        assert_eq!(private::mode(&dir.join("a.jpg")), 0o600);
        remove_preview(&dir, "a").unwrap();
        assert_eq!(preview(&dir, "a"), None);
        remove_previews(&dir).unwrap();
        assert!(!dir.exists());
    }
}
