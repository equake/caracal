//! The language of the interface, and what to say in it.

use nvr_core::Problem;
use nvr_device::Fault;
use slint::SharedString;

use crate::Texts;

/// Those the user can choose, in the order of the list in `settings.slint`.
const CHOICES: [&str; 2] = ["en", "pt"];

/// Uses a language, or that of the system. Needs a window to exist.
pub fn select(language: Option<&str>) {
    let language = language.map_or_else(system, str::to_owned);
    let base = language.split(['-', '_', '.', '@']).next().unwrap_or_default();
    // English is what the interface is written in.
    if slint::select_bundled_translation(base).is_err() {
        let _ = slint::select_bundled_translation("");
    }
}

fn system() -> String {
    // The tests look for texts in English.
    if cfg!(test) { String::new() } else { sys_locale::get_locale().unwrap_or_default() }
}

/// Of the system, in two letters, or empty if it does not tell.
pub fn region() -> String {
    region_of(&system())
}

/// Of a locale such as `pt-BR` or `pt_BR.UTF-8`.
fn region_of(locale: &str) -> String {
    let locale = locale.split(['.', '@']).next().unwrap_or_default();
    let mut parts = locale.split(['-', '_']).skip(1);
    let two = |p: &&str| p.len() == 2 && p.chars().all(|c| c.is_ascii_alphabetic());
    parts.find(two).unwrap_or_default().to_ascii_uppercase()
}

/// Position in the list of choices, where the first is the system's.
pub fn position(language: Option<&str>) -> i32 {
    CHOICES.iter().position(|c| Some(*c) == language).map_or(0, |i| i as i32 + 1)
}

pub fn at(position: i32) -> Option<String> {
    let i = usize::try_from(position).ok()?.checked_sub(1)?;
    CHOICES.get(i).map(|c| (*c).to_owned())
}

pub fn problem(texts: &Texts, problem: impl Into<Problem>) -> SharedString {
    match problem.into() {
        Problem::Auth => texts.invoke_error_auth(),
        Problem::Timeout => texts.invoke_error_timeout(),
        Problem::Unsupported => texts.invoke_error_unsupported(),
        Problem::Ended => texts.invoke_error_ended(),
        Problem::Connection(e) => texts.invoke_error_connection(e.into()),
        Problem::Forbidden => texts.invoke_error_forbidden(),
        Problem::NoCamera => texts.invoke_error_no_camera(),
        Problem::CameraOffline => texts.invoke_error_camera_offline(),
        Problem::Vacant => texts.invoke_error_vacant(),
        Problem::NotInCloud => texts.invoke_error_not_in_cloud(),
        Problem::Outdated => texts.invoke_error_outdated(),
        Problem::Ignored => texts.invoke_error_ignored(),
        Problem::NotKept(e) => texts.invoke_error_not_kept(e.into()),
        Problem::BadText(Fault::Unreadable(line)) => {
            texts.invoke_error_unreadable(i32::try_from(line).unwrap_or(i32::MAX))
        }
        Problem::BadText(Fault::Shape(at)) => texts.invoke_error_shape(at.into()),
        Problem::BadText(Fault::Kind(at)) => texts.invoke_error_kind(at.into()),
        Problem::BadText(Fault::TooLong) => texts.invoke_error_too_long(),
        Problem::WrongCopy => texts.invoke_error_wrong_copy(),
        Problem::Busy => texts.invoke_error_busy(),
        Problem::NoRecording => texts.invoke_error_no_recording(),
        Problem::Other(e) => e.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    /// The quoted text after each of the markers.
    fn after(text: &str, marker: &str) -> BTreeSet<String> {
        let quoted = |rest: &str| rest.split('"').next().unwrap_or_default().to_owned();
        text.split(marker).skip(1).map(quoted).filter(|t| !t.is_empty()).collect()
    }

    #[test]
    fn regions() {
        let all = ["pt-BR", "pt_BR.UTF-8", "zh-Hans-CN", "ca_ES@valencia", "en", "C.UTF-8", ""];
        assert_eq!(all.map(super::region_of), ["BR", "BR", "CN", "ES", "", "", ""]);
    }

    #[test]
    fn everything_is_translated() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut used = BTreeSet::new();
        for file in std::fs::read_dir(root.join("ui")).unwrap() {
            let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
            used.extend(after(&text, "@tr(\""));
        }
        assert!(used.len() > 50);
        for language in std::fs::read_dir(root.join("lang")).unwrap() {
            let file = language.unwrap().path().join("LC_MESSAGES/nvr-ui.po");
            let text = std::fs::read_to_string(file).unwrap().replace("\r\n", "\n");
            assert_eq!(after(&text, "\nmsgid \""), used);
            for entry in text.split("\n\n").skip(1) {
                let (id, translated) = entry.split_once("\nmsgstr ").unwrap();
                assert!(translated.trim() != "\"\"", "{id}");
                assert_eq!(id.matches("{}").count(), translated.matches("{}").count(), "{id}");
            }
        }
    }
}
