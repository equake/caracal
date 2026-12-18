//! Keeps recordings in the user's videos folder.

use std::fs;
use std::path::{Path, PathBuf};

/// Where they are written, and kept.
pub fn folder() -> PathBuf {
    dirs::video_dir().or_else(dirs::home_dir).unwrap_or_default().join("Caracal")
}

/// Never replaces a file.
pub fn keep(name: &str, file: &Path) -> Result<PathBuf, String> {
    let folder = file.parent().unwrap_or(Path::new("."));
    for copy in 1..100 {
        let suffix = if copy == 1 { String::new() } else { format!(" ({copy})") };
        let path = folder.join(format!("{name}{suffix}.mp4"));
        if !path.exists() {
            return fs::rename(file, &path).map(|()| path).map_err(|e| e.to_string());
        }
    }
    Err(format!("{}: too many with this name", folder.display()))
}

#[cfg(test)]
mod tests {
    use super::keep;

    #[test]
    fn keeps_every_video() {
        let dir = tempfile::tempdir().unwrap();
        let part = |n: &str| {
            let path = dir.path().join(format!("{n}.part.mp4"));
            std::fs::write(&path, n).unwrap();
            path
        };
        let first = keep("Cam 1", &part("one")).unwrap();
        let second = keep("Cam 1", &part("two")).unwrap();
        assert!(first.ends_with("Cam 1.mp4") && second.ends_with("Cam 1 (2).mp4"));
        assert_eq!(std::fs::read(first).unwrap(), b"one");
        assert_eq!(std::fs::read(second).unwrap(), b"two");
    }
}
