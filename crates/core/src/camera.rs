//! What the user tells about the cameras, because their devices do not.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// How a camera goes in two directions at once.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Diagonals {
    #[default]
    None,
    /// It obeys the commands for that.
    Direct,
    /// It only obeys one direction at a time, so they take turns.
    Turns,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CameraSetup {
    /// Whether it has a motor. `None` goes by what the device tells.
    pub moves: Option<bool>,
    pub diagonals: Diagonals,
    /// Optical.
    pub zoom: bool,
    pub focus: bool,
}

/// By model, for all the devices.
pub type Models = BTreeMap<String, CameraSetup>;

/// The choices for one channel.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Camera {
    /// As the user says. `None` goes by what the device tells, and empty is no model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Takes the place of what its model has.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub own: Option<CameraSetup>,
    /// Whether the controls that move it are open.
    pub open: bool,
    /// Width and height of its main stream, as last seen. Not a choice, but just as lasting:
    /// the smaller stream is shown in the same proportion.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shape: Option<(u32, u32)>,
    /// Size of its smaller stream. Once it changes, it may be another camera.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub small: Option<(u32, u32)>,
}

impl Camera {
    /// Takes the size of the smaller stream. If it is another one, forgets the shape, unless
    /// that was `confirmed` since the stream last came. Returns whether anything changed.
    pub fn note_small(&mut self, size: (u32, u32), confirmed: bool) -> bool {
        let before = self.small.replace(size);
        if before.is_some_and(|b| b != size) && !confirmed {
            self.shape = None;
        }
        before != Some(size)
    }

    /// `told` is the model according to the device.
    pub fn model<'a>(&'a self, told: Option<&'a str>) -> Option<&'a str> {
        self.model.as_deref().or(told).filter(|m| !m.is_empty())
    }

    pub fn setup(&self, told: Option<&str>, models: &Models) -> CameraSetup {
        let shared = || self.model(told).and_then(|m| models.get(m)).copied();
        self.own.or_else(shared).unwrap_or_default()
    }

    /// Changes the setup of the model or, without one or if it has its own, of this
    /// camera alone.
    pub fn change(&mut self, told: Option<&str>, models: &mut Models, setup: CameraSetup) {
        match self.model(told) {
            Some(model) if self.own.is_none() => drop(models.insert(model.to_owned(), setup)),
            _ => self.own = Some(setup),
        }
    }

    /// Takes the setup of the model, or gives it this one if it is new.
    pub fn set_model(&mut self, told: Option<&str>, models: &mut Models, model: &str) {
        let setup = self.setup(told, models);
        let model = model.trim();
        self.model = Some(model.to_owned());
        if model.is_empty() {
            self.own = Some(setup);
        } else {
            models.entry(model.to_owned()).or_insert(setup);
            self.own = None;
        }
    }

    /// Separates this camera from its model, or joins them again.
    pub fn set_own(&mut self, told: Option<&str>, models: &Models, own: bool) {
        self.own = own.then(|| self.setup(told, models));
    }
}

/// Width and height to show a picture of the main stream in. `None` if it may be the smaller
/// stream, which is all that some devices send through the cloud: `small` is the size of
/// that one, if known.
pub fn full_shape((width, height): (u32, u32), small: Option<(u32, u32)>) -> Option<(u32, u32)> {
    if width.max(height) < 1280 && height < 720 && small.is_none_or(|s| s == (width, height)) {
        return None;
    }
    // Analog recorders save space with half of the width, as in 960x1080 and 1280x1944. No
    // camera has these shapes, not even on its side.
    let half = width * 9 == height * 8 || matches!((width, height), (1280 | 1296, 1944));
    Some((if half { width * 2 } else { width }, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_camera_has_another_shape() {
        let wide = Some((1920, 1080));
        let mut camera = Camera { shape: wide, ..Default::default() };
        assert!(camera.note_small((704, 480), false));
        assert!(!camera.note_small((704, 480), false));
        assert_eq!(camera.shape, wide, "still the same one");
        assert!(camera.note_small((640, 480), true));
        assert_eq!(camera.shape, wide, "seen in the new one");
        assert!(camera.note_small((704, 576), false));
        assert_eq!((camera.shape, camera.small), (None, Some((704, 576))));
    }

    #[test]
    fn cameras_share_the_setup_of_their_model() {
        let mut models = Models::new();
        let (mut a, mut b, mut direct) = (Camera::default(), Camera::default(), Camera::default());
        let moves = CameraSetup { moves: Some(true), zoom: true, ..Default::default() };
        // Without a model, only for that one.
        a.change(None, &mut models, moves);
        assert_eq!((a.setup(None, &models), models.len()), (moves, 0));
        // A new model starts as the camera was, and another camera follows it.
        a.set_model(None, &mut models, " Dome ");
        b.set_model(None, &mut models, "Dome");
        assert_eq!((a.own, b.setup(None, &models)), (None, moves));
        assert_eq!(direct.setup(Some("Dome"), &models), moves, "told by the device");
        let better = CameraSetup { focus: true, ..moves };
        b.change(None, &mut models, better);
        assert_eq!(a.setup(None, &models), better);

        // Except for the one that is different.
        direct.set_own(Some("Dome"), &models, true);
        direct.change(Some("Dome"), &mut models, moves);
        assert_eq!((direct.setup(Some("Dome"), &models), models["Dome"]), (moves, better));
        direct.set_own(Some("Dome"), &models, false);
        assert_eq!(direct.setup(Some("Dome"), &models), better);
        // Leaving a model keeps how it was.
        a.set_model(None, &mut models, "");
        assert_eq!((a.model(Some("Dome")), a.setup(None, &models)), (None, better));
    }

    #[test]
    fn shapes() {
        let alone = |size| full_shape(size, None);
        assert_eq!(alone((1920, 1080)), Some((1920, 1080)));
        assert_eq!(alone((1080, 1920)), Some((1080, 1920)), "on its side");
        assert_eq!(alone((2592, 1944)), Some((2592, 1944)), "not as wide");
        assert_eq!(alone((960, 1080)), Some((1920, 1080)));
        assert_eq!(alone((1296, 1944)), Some((2592, 1944)));
        // The smaller stream, or an old camera.
        assert_eq!((alone((704, 576)), full_shape((704, 576), Some((704, 576)))), (None, None));
        assert_eq!(full_shape((704, 576), Some((352, 288))), Some((704, 576)));
    }
}
