//! The live pictures of the connected device.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nvr_core::{LiveView, State};
use nvr_device::{ChannelId, Device, StreamKind, VideoCodec};
use nvr_media::HwDevice;
use slint::wgpu_30::wgpu;
use slint::{Model, ModelRc, SharedString, VecModel};
use tokio::runtime::Handle;

use crate::video::{Converter, Surface};
use crate::{Main, Tile};

pub struct Player {
    rt: Handle,
    hw: Option<Arc<HwDevice>>,
    dirty: Arc<AtomicBool>,
    tiles: Rc<VecModel<Tile>>,
    device: Option<Arc<dyn Device>>,
    /// Present only while there is a window to draw on.
    gpu: Option<Converter>,
    grid: Vec<Watched>,
    focused: Option<(usize, Watched)>,
}

impl Player {
    pub fn new(rt: Handle, dirty: Arc<AtomicBool>, window: &Main) -> Self {
        let hw = HwDevice::open()
            .inspect_err(|e| log::warn!("decoding in software: {e}"))
            .ok()
            .map(Arc::new);
        let tiles = Rc::new(VecModel::default());
        window.set_tiles(ModelRc::from(tiles.clone()));
        Self { rt, hw, dirty, tiles, device: None, gpu: None, grid: vec![], focused: None }
    }

    pub fn open(&mut self, window: &Main, device: Arc<dyn Device>, focus: Option<usize>) {
        let tile =
            |name: &String| Tile { name: SharedString::from(name.as_str()), ..Default::default() };
        self.tiles
            .set_vec(device.info().channels.iter().map(|c| tile(&c.name)).collect::<Vec<_>>());
        self.device = Some(device);
        self.select(window, focus);
        self.start_grid();
    }

    /// Disconnects from the device.
    pub fn close(&mut self, window: &Main) {
        self.device = None;
        self.grid.clear();
        self.tiles.clear();
        self.select(window, None);
    }

    /// Enlarges a channel, or none.
    pub fn select(&mut self, window: &Main, index: Option<usize>) {
        let index = index.filter(|_| !self.single());
        // The tile starts with the small picture, until the main stream delivers.
        let chosen = index.and_then(|i| Some((i, self.tiles.row_data(i)?)));
        self.focused =
            chosen.as_ref().and_then(|(i, _)| Some((*i, self.watch(*i, StreamKind::Main)?)));
        window.set_enlarged(chosen.as_ref().map_or(-1, |(i, _)| *i as i32));
        window.set_focused(chosen.map(|(_, tile)| tile).unwrap_or_default());
        self.dirty.store(true, Ordering::Release);
    }

    /// Stops every stream and frees what belongs to the window's GPU context.
    pub fn suspend(&mut self, window: &Main) {
        self.gpu = None;
        self.grid.clear();
        // Painting an image of a lost context would panic.
        for i in 0..self.tiles.row_count() {
            if let Some(tile) = self.tiles.row_data(i) {
                self.tiles.set_row_data(i, Tile { video: Default::default(), ..tile });
            }
        }
        window.set_focused(Tile { video: Default::default(), ..window.get_focused() });
        if let Some((_, watched)) = &mut self.focused {
            *watched = Watched::default();
        }
    }

    /// A window appeared: (re)starts the streams.
    pub fn resume(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) {
        self.gpu = Some(Converter::new(device, queue));
        if let Some(i) = self.focused.as_ref().map(|(i, _)| *i) {
            self.focused = self.watch(i, StreamKind::Main).map(|w| (i, w));
        }
        self.start_grid();
    }

    /// The only channel of a device already fills the window, in full resolution.
    pub fn single(&self) -> bool {
        self.tiles.row_count() == 1
    }

    fn start_grid(&mut self) {
        let stream = if self.single() { StreamKind::Main } else { StreamKind::Sub };
        self.grid = (0..self.tiles.row_count()).filter_map(|i| self.watch(i, stream)).collect();
    }

    fn watch(&self, index: usize, stream: StreamKind) -> Option<Watched> {
        let device = self.device.clone()?;
        // Without a window nothing can be shown; `resume` will start it.
        if self.gpu.is_none() {
            return Some(Watched::default());
        }
        let channel: ChannelId = device.info().channels.get(index)?.id;
        let dirty = self.dirty.clone();
        let changed = move || dirty.store(true, Ordering::Release);
        let view = LiveView::start(&self.rt, device, channel, stream, self.hw.clone(), changed);
        Some(Watched { view: Some(view), ..Default::default() })
    }

    /// Converts the newest frames. Called right before the window is painted.
    pub fn draw(&mut self, window: &Main) {
        let Some(gpu) = &self.gpu else { return };
        gpu.batch(|encoder| {
            for (i, watched) in self.grid.iter_mut().enumerate() {
                let Some(mut tile) = self.tiles.row_data(i) else { continue };
                if watched.refresh(gpu, encoder, &mut tile) {
                    self.tiles.set_row_data(i, tile);
                }
            }
            if let Some((_, watched)) = &mut self.focused {
                let mut tile = window.get_focused();
                if watched.refresh(gpu, encoder, &mut tile) {
                    window.set_focused(tile);
                }
            }
        });
    }

    pub fn stats(&self) -> String {
        let all = self.grid.iter().chain(self.focused.as_ref().map(|(_, w)| w));
        all.map(Watched::stats).collect::<Vec<_>>().join(", ")
    }
}

#[derive(Default)]
struct Watched {
    view: Option<LiveView>,
    surface: Surface,
    status: String,
}

impl Watched {
    /// Applies what changed since the last call to the tile.
    fn refresh(
        &mut self,
        gpu: &Converter,
        encoder: &mut wgpu::CommandEncoder,
        tile: &mut Tile,
    ) -> bool {
        let Some(view) = &self.view else { return false };
        let mut changed = false;
        if let Some(image) = view.take_frame().and_then(|f| self.surface.draw(gpu, encoder, &f)) {
            tile.video = image;
            changed = true;
        }
        let status = match view.state() {
            State::Connecting => "Connecting…".to_owned(),
            State::Playing { .. } => String::new(),
            State::Retrying(e) => format!("Reconnecting: {e}"),
            State::Failed(e) => e,
        };
        if status != self.status {
            tile.status = SharedString::from(&status);
            self.status = status;
            changed = true;
        }
        changed
    }

    fn stats(&self) -> String {
        let Some(view) = &self.view else { return "stopped".into() };
        match view.state() {
            State::Playing { codec, on_gpu } => {
                let codec = match codec {
                    VideoCodec::H264 => "h264",
                    VideoCodec::H265 => "h265",
                    VideoCodec::Mjpeg => "mjpeg",
                };
                format!("{codec}/{} {}", if on_gpu { "gpu" } else { "cpu" }, view.decoded())
            }
            other => format!("{other:?}"),
        }
    }
}
