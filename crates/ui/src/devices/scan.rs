//! Fills in the form of a new device from the QR code on its label.

use std::any::Any;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use slint::{ComponentHandle, Image, JoinHandle, Rgb8Pixel, SharedPixelBuffer};
use tokio::sync::mpsc;

use super::Devices;
use crate::{Camera, Form, Main, Page, Seen, Texts};

/// The system does not tell when the user answers.
const LOOK_AGAIN: Duration = Duration::from_millis(300);

#[derive(Default)]
pub(super) struct ScanState {
    task: Option<JoinHandle<()>>,
    /// Open for as long as this is here. Not in the task, as an aborted one is only
    /// dropped the next time something wakes it up.
    camera: Option<Box<dyn Any + Send>>,
}

impl Devices {
    pub(super) fn attach_scan(self: &Rc<Self>, window: &Main) {
        window.set_can_scan(self.platform.camera.is_some());
        let this = self.clone();
        window.on_scan(move || {
            let camera = this.platform.camera.clone();
            if let (Some(window), Some(camera)) = (this.window.upgrade(), camera) {
                this.scan(&window, camera);
            }
        });
    }

    fn scan(self: &Rc<Self>, window: &Main, camera: Arc<dyn Camera>) {
        self.stop_scan();
        window.set_message("".into());
        window.set_scan_picture(Image::default());
        window.set_scan_hint("".into());
        window.set_page(Page::Scan);
        let this = self.clone();
        let run = async move {
            let result = this.read_code(camera).await;
            this.scan.borrow_mut().camera = None;
            let Some(window) = this.window.upgrade() else { return };
            window.set_scan_picture(Image::default());
            if let Err(e) = result {
                log::warn!("camera: {e}");
                window.set_scan_hint(window.global::<Texts>().invoke_scan_failed(e.into()));
            }
        };
        match slint::spawn_local(run) {
            Ok(run) => self.scan.borrow_mut().task = Some(run),
            Err(e) => log::error!("{e}"),
        }
    }

    /// Back to the form, if reading a code. Also when the app goes to the background,
    /// where it may not use the camera.
    pub(crate) fn leave_scan(&self, window: &Main) {
        self.stop_scan();
        if window.get_page() == Page::Scan {
            window.set_scan_picture(Image::default());
            window.set_page(Page::Form);
        }
    }

    fn stop_scan(&self) {
        let ScanState { task, camera } = self.scan.take();
        if let Some(task) = task {
            task.abort();
        }
        drop(camera);
    }

    /// Goes on until there is a code of a device, which it puts in the form.
    async fn read_code(&self, camera: Arc<dyn Camera>) -> Result<(), String> {
        let hint = |of: fn(&Texts) -> slint::SharedString| {
            if let Some(window) = self.window.upgrade() {
                window.set_scan_hint(of(&window.global::<Texts>()));
            }
        };
        if !camera.allowed() {
            hint(|texts| texts.invoke_scan_allow());
            camera.ask();
            while !camera.allowed() {
                let wait =
                    self.platform.runtime.spawn(async { tokio::time::sleep(LOOK_AGAIN).await });
                wait.await.map_err(|e| e.to_string())?;
            }
        }
        hint(|texts| texts.invoke_scan_aim());

        let (sender, mut receiver) = mpsc::unbounded_channel();
        // Pictures are only worth showing while new.
        let waiting = Arc::new(AtomicBool::new(false));
        let seen = {
            let waiting = waiting.clone();
            move |seen| {
                if !matches!(seen, Seen::Picture { .. }) || !waiting.swap(true, Ordering::AcqRel) {
                    // Nobody listens any more if the user left.
                    drop(sender.send(seen));
                }
            }
        };
        let open = move || camera.open(Box::new(seen));
        let open = self.platform.runtime.spawn_blocking(open).await;
        self.scan.borrow_mut().camera = Some(open.map_err(|e| e.to_string())??);
        while let Some(seen) = receiver.recv().await {
            match seen {
                Seen::Picture { side, data } => {
                    waiting.store(false, Ordering::Release);
                    if let (Some(window), Some(picture)) =
                        (self.window.upgrade(), grey(side, &data))
                    {
                        window.set_scan_picture(picture);
                    }
                }
                Seen::Text(text) if self.fill_in(&text) => return Ok(()),
                Seen::Text(_) => hint(|texts| texts.invoke_scan_other()),
                Seen::Lost(e) => return Err(e),
            }
        }
        Err("no pictures".into())
    }

    /// Connecting is left to the user, as anyone can print a code. Returns whether it is
    /// the code of a device.
    fn fill_in(&self, text: &str) -> bool {
        let read =
            |driver: &Arc<dyn nvr_device::Driver>| Some((driver.id(), driver.parse_qr(text)?));
        let Some((driver, device)) = self.platform.drivers.iter().find_map(read) else {
            return false;
        };
        let Some(window) = self.window.upgrade() else { return true };
        let old = window.get_form();
        let credentials = device.credentials.unwrap_or_else(|| nvr_device::Credentials {
            username: old.username.to_string(),
            password: String::new(),
        });
        let message = if credentials.password.is_empty() {
            window.global::<Texts>().invoke_scan_no_password()
        } else {
            Default::default()
        };
        let form = Form {
            driver: driver.into(),
            cloud: device.serial.into(),
            use_cloud: true,
            username: credentials.username.into(),
            password: credentials.password.into(),
            password_edited: true,
            ..old
        };
        self.show_form(&window, form, &message);
        true
    }
}

fn grey(side: u32, data: &[u8]) -> Option<Image> {
    if side == 0 || data.len() as u64 != u64::from(side) * u64::from(side) {
        return None;
    }
    let mut pixels = SharedPixelBuffer::<Rgb8Pixel>::new(side, side);
    for (pixel, v) in pixels.make_mut_slice().iter_mut().zip(data) {
        *pixel = Rgb8Pixel::new(*v, *v, *v);
    }
    Some(Image::from_rgb8(pixels))
}
