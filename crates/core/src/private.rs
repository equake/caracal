//! Files that other users of the computer should not read.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// Opens the file to write, for its owner only where the system can tell. Elsewhere, as on
/// Windows, it is up to the folder.
pub(crate) fn open(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    options.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(options, 0o600);
    let file = options.open(path)?;
    // One that was already there keeps its mode. Some disks have none to change.
    #[cfg(unix)]
    let _ = file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600));
    Ok(file)
}

#[cfg(all(test, unix))]
pub(crate) fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}
