//! Names of files, out of those of devices and cameras. Devices choose the names of their
//! cameras, so they must not be able to choose a folder.

use nvr_device::DateTime;

/// Some characters are not allowed everywhere, and others would lead to other folders.
pub(crate) fn file_name(text: &str) -> String {
    let allowed = |c: char| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.');
    let name: String = text.chars().map(|c| if allowed(c) { c } else { '-' }).collect();
    if name.trim_matches(['.', ' ']).is_empty() { "unnamed".into() } else { name }
}

/// Of a picture or video, without extension: the device, the camera and when it is from.
pub fn media_name(device: &str, camera: &str, at: DateTime) -> String {
    let clean = |name: &str| -> String {
        let safe = |c: char| if c.is_alphanumeric() || " -_".contains(c) { c } else { '_' };
        name.trim().chars().take(40).map(safe).collect()
    };
    let DateTime { year, month, day, hour, minute, second } = at;
    let at = format!("{year:04}-{month:02}-{day:02} {hour:02}-{minute:02}-{second:02}");
    format!("{} {} {at}", clean(device), clean(camera)).trim_start().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_names_are_safe() {
        let at = DateTime { year: 2026, month: 12, day: 17, hour: 9, minute: 5, second: 3 };
        assert_eq!(media_name("Casa", "Portão 1", at), "Casa Portão 1 2026-12-17 09-05-03");
        assert_eq!(media_name("", "Portão 1", at), "Portão 1 2026-12-17 09-05-03");
        let name = media_name("../..\\a", &"x/".repeat(500), at);
        assert!(name.len() < 120 && !name.contains(['/', '\\', '.']), "{name}");
    }
}
