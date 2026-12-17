//! Keeps pictures in the user's pictures folder.

use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::Path;

pub fn save(name: &str, jpeg: &[u8]) -> Result<String, String> {
    let folder = dirs::picture_dir()
        .or_else(dirs::home_dir)
        .ok_or("no pictures folder for this user")?
        .join("Caracal");
    save_in(&folder, name, jpeg).map_err(|e| format!("{}: {e}", folder.display()))
}

/// Never replaces a file.
fn save_in(folder: &Path, name: &str, jpeg: &[u8]) -> std::io::Result<String> {
    fs::create_dir_all(folder)?;
    let mut copy = 1;
    loop {
        let suffix = if copy == 1 { String::new() } else { format!(" ({copy})") };
        let path = folder.join(format!("{name}{suffix}.jpg"));
        match File::create_new(&path) {
            Ok(mut file) => {
                // Do not leave half a picture behind, e.g. on a full disk.
                file.write_all(jpeg).inspect_err(|_| {
                    let _ = fs::remove_file(&path);
                })?;
                return Ok(path.display().to_string());
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists && copy < 100 => copy += 1,
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::save_in;

    #[test]
    fn keeps_every_picture() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Caracal");
        let first = save_in(&folder, "Cam 1", b"one").unwrap();
        let second = save_in(&folder, "Cam 1", b"two").unwrap();
        assert!(first.ends_with("Cam 1.jpg") && second.ends_with("Cam 1 (2).jpg"));
        assert_eq!(std::fs::read(first).unwrap(), b"one");
        assert_eq!(std::fs::read(second).unwrap(), b"two");
    }
}
