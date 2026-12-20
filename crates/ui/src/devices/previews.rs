//! The last picture of each device and view, shown in the list of them.

use std::path::PathBuf;
use std::rc::Rc;

use nvr_core::Registry;
use nvr_media::Frame;
use slint::{ComponentHandle, Image, Model, Rgb8Pixel, SharedPixelBuffer};

use super::Devices;
use crate::{SavedEntry, Texts};

const QUALITY: u8 = 80;
/// Of a card in the list, on a dense screen.
const MAX_WIDTH: u32 = 640;

impl Devices {
    fn previews_folder(&self) -> PathBuf {
        self.platform.registry.with_file_name("previews")
    }

    fn wants_previews(&self) -> bool {
        self.registry.borrow().as_ref().is_ok_and(Registry::previews)
    }

    /// Takes a picture of the device just opened, once there is one.
    pub(super) fn want_preview(self: &Rc<Self>, id: String) {
        if !self.wants_previews() {
            return;
        }
        let this = Rc::downgrade(self);
        self.player.borrow_mut().want_preview(move |frame| {
            if let Some(this) = this.upgrade() {
                this.keep_preview(id, frame);
            }
        });
    }

    fn keep_preview(self: &Rc<Self>, id: String, frame: Frame) {
        let (folder, name) = (self.previews_folder(), id.clone());
        let saving = self.platform.runtime.spawn_blocking(move || {
            let jpeg = frame.to_jpeg(QUALITY).map_err(|e| e.to_string())?;
            nvr_core::save_preview(&folder, &name, &jpeg).map_err(|e| e.to_string())
        });
        let this = self.clone();
        self.show(async move {
            match saving.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return log::warn!("could not keep the picture of the device: {e}"),
                Err(e) => return log::warn!("could not keep the picture of the device: {e}"),
            }
            // It may have been removed, or the pictures not wanted any more, meanwhile.
            if (this.find(&id).is_none() && this.find_view(&id).is_none()) || !this.wants_previews()
            {
                this.forget_preview(&id);
                return;
            }
            this.previews.borrow_mut().remove(&id);
            this.load_preview(id);
        });
    }

    /// The picture of a device, if it was read. If not, it is, and shows up in the list.
    pub(super) fn preview(self: &Rc<Self>, id: &str) -> Image {
        if !self.wants_previews() {
            return Image::default();
        }
        if let Some(known) = self.previews.borrow().get(id) {
            return known.clone();
        }
        self.load_preview(id.to_owned());
        Image::default()
    }

    fn load_preview(self: &Rc<Self>, id: String) {
        self.previews.borrow_mut().insert(id.clone(), Image::default());
        let (folder, name) = (self.previews_folder(), id.clone());
        let reading = self.platform.runtime.spawn_blocking(move || {
            let jpeg = nvr_core::preview(&folder, &name)?;
            let picture = nvr_media::read_jpeg(&jpeg, MAX_WIDTH)
                .inspect_err(|e| log::warn!("cannot read the picture of a device: {e}"))
                .ok()?;
            Some(SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(
                &picture.data,
                picture.width,
                picture.height,
            ))
        });
        let this = self.clone();
        self.show(async move {
            let Ok(Some(pixels)) = reading.await else { return };
            let Some(window) = this.window.upgrade() else { return };
            let picture = Image::from_rgb8(pixels);
            match this.previews.borrow_mut().get_mut(&id) {
                Some(known) => *known = picture.clone(),
                // Forgotten meanwhile.
                None => return,
            }
            for list in [window.get_devices(), window.get_views()] {
                for i in 0..list.row_count() {
                    if let Some(entry) = list.row_data(i).filter(|d| d.id == id) {
                        list.set_row_data(i, SavedEntry { picture: picture.clone(), ..entry });
                    }
                }
            }
        });
    }

    pub(super) fn forget_preview(&self, id: &str) {
        self.previews.borrow_mut().remove(id);
        if let Err(e) = nvr_core::remove_preview(&self.previews_folder(), id) {
            log::warn!("could not remove the picture of the device: {e}");
        }
    }

    pub(super) fn set_previews(self: &Rc<Self>, wanted: bool) {
        let Some(window) = self.window.upgrade() else { return };
        self.keep(&window, |registry| registry.save_previews(wanted));
        // As saved, if it was.
        let wanted = self.wants_previews();
        window.set_previews(wanted);
        if !wanted {
            self.previews.borrow_mut().clear();
            if let Err(e) = nvr_core::remove_previews(&self.previews_folder()) {
                let texts = window.global::<Texts>();
                window.set_message(texts.invoke_cannot_remove(e.to_string().into()));
            }
        }
        self.refresh_list(&window);
    }
}
