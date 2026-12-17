//! The live pictures of the connected device.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nvr_core::{Layout, LiveView, State, page};
use nvr_device::{Device, StreamKind, VideoCodec};
use nvr_media::{FEW_HW_DECODERS, HwDevice};
use slint::wgpu_30::wgpu;
use slint::{Model, ModelRc, VecModel};
use tokio::runtime::Handle;

use crate::video::{Converter, Surface};
use crate::{ChannelEntry, Main, Tile};

pub struct Player {
    rt: Handle,
    hw: Option<Arc<HwDevice>>,
    dirty: Arc<AtomicBool>,
    device: Option<Arc<dyn Device>>,
    layout: Layout,
    /// Present only while there is a window to draw on.
    gpu: Option<Converter>,

    /// Channels to show, in order, as positions in the device's list.
    shown: Vec<usize>,
    page: usize,
    /// Position in `shown` of the first tile.
    first: usize,
    /// The pictures of the current page.
    tiles: Rc<VecModel<Tile>>,
    /// The low resolution stream of each tile, while it is needed.
    grid: Vec<Option<Watched>>,
    /// Position in `shown` of the enlarged channel.
    enlarged: Option<usize>,
    main: Option<Watched>,
    /// Nothing but pictures: the others are hidden while one is enlarged.
    immersive: bool,
}

impl Player {
    pub fn new(rt: Handle, dirty: Arc<AtomicBool>, window: &Main) -> Self {
        let hw = HwDevice::open()
            .inspect_err(|e| log::warn!("decoding in software: {e}"))
            .ok()
            .map(Arc::new);
        let tiles = Rc::new(VecModel::default());
        window.set_tiles(ModelRc::from(tiles.clone()));
        Self {
            rt,
            hw,
            dirty,
            device: None,
            layout: Layout::default(),
            gpu: None,
            shown: vec![],
            page: 0,
            first: 0,
            tiles,
            grid: vec![],
            enlarged: None,
            main: None,
            immersive: false,
        }
    }

    /// `focus` is the position of a channel to enlarge.
    pub fn open(
        &mut self,
        window: &Main,
        device: Arc<dyn Device>,
        layout: Layout,
        focus: Option<usize>,
    ) {
        self.device = Some(device);
        self.page = 0;
        self.set_layout(window, layout);
        if let Some(slot) = self.shown.iter().position(|c| Some(*c) == focus) {
            self.enlarge(window, Some(slot));
        }
    }

    /// Disconnects from the device.
    pub fn close(&mut self, window: &Main) {
        self.device = None;
        self.immersive = false;
        self.set_layout(window, Layout::default());
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// The ids of every channel, shown or not, in the device's order.
    pub fn channel_ids(&self) -> Vec<u16> {
        self.device.iter().flat_map(|d| &d.info().channels).map(|c| c.id.0).collect()
    }

    /// Applies a layout, keeping the enlarged channel if it is still shown.
    pub fn set_layout(&mut self, window: &Main, layout: Layout) {
        let enlarged = self.enlarged.map(|slot| self.shown[slot]);
        let all = layout.arrange(&self.channel_ids());
        self.shown = all.iter().filter(|(_, shown)| *shown).map(|(i, _)| *i).collect();
        let entry = |&(i, shown): &(usize, bool)| ChannelEntry {
            index: i as i32,
            name: self.name(i).into(),
            shown,
        };
        window.set_channels(ModelRc::new(VecModel::from_iter(all.iter().map(entry))));
        window.set_per_page(layout.per_page.into());
        self.layout = layout;
        self.enlarged = None;
        self.show_page(window, self.page);
        let slot = self.shown.iter().position(|c| Some(*c) == enlarged);
        self.enlarge(window, slot);
    }

    /// With a single channel there is nothing to list: it is always enlarged.
    pub fn single(&self) -> bool {
        self.shown.len() == 1
    }

    pub fn set_immersive(&mut self, window: &Main, immersive: bool) {
        self.immersive = immersive;
        self.sync(window);
    }

    /// Enlarges a tile, or goes back to all of them.
    pub fn select(&mut self, window: &Main, tile: Option<usize>) {
        self.enlarge(window, tile.map(|i| self.first + i));
    }

    /// To the next or previous page, or channel if one is enlarged.
    pub fn step(&mut self, window: &Main, forward: bool) {
        let step = |from: usize| if forward { from + 1 } else { from.saturating_sub(1) };
        match self.enlarged {
            Some(slot) if step(slot) < self.shown.len() => {
                self.enlarge(window, Some(step(slot)));
            }
            Some(_) => {}
            None if step(self.page) != self.page => self.show_page(window, step(self.page)),
            None => {}
        }
    }

    fn enlarge(&mut self, window: &Main, slot: Option<usize>) {
        let slot = if self.single() { Some(0) } else { slot };
        if slot != self.enlarged || slot.is_none() {
            self.main = None;
        }
        self.enlarged = slot.filter(|s| *s < self.shown.len());
        if let Some(slot) = self.enlarged {
            let per_page = usize::from(self.layout.per_page);
            let page = slot.checked_div(per_page).unwrap_or(0);
            if page != self.page {
                self.show_page(window, page);
            }
        }
        // It starts with the small picture, until the main stream delivers.
        let tile = self.enlarged_tile().and_then(|i| self.tiles.row_data(i));
        window.set_focused(tile.unwrap_or_default());
        self.sync(window);
    }

    /// Position of the enlarged channel in the current page.
    fn enlarged_tile(&self) -> Option<usize> {
        self.enlarged?.checked_sub(self.first).filter(|i| *i < self.tiles.row_count())
    }

    fn show_page(&mut self, window: &Main, number: usize) {
        let per_page = usize::from(self.layout.per_page);
        let (range, number, pages) = page(self.shown.len(), per_page, number);
        self.page = number;
        self.first = range.start;
        let tile =
            |channel: &usize| Tile { name: self.name(*channel).into(), ..Default::default() };
        self.tiles.set_vec(self.shown[range.clone()].iter().map(tile).collect::<Vec<_>>());
        self.grid = range.map(|_| None).collect();
        window.set_page_number(number as i32);
        window.set_pages(pages as i32);
        self.sync(window);
    }

    fn name(&self, channel: usize) -> &str {
        let channels = self.device.as_ref().map(|d| &d.info().channels[..]).unwrap_or_default();
        channels.get(channel).map_or("", |c| &c.name)
    }

    /// Starts and stops streams so that only what is on screen is received.
    fn sync(&mut self, window: &Main) {
        let enlarged = self.enlarged_tile();
        window.set_enlarged(enlarged.map_or(-1, |i| i as i32));
        window.set_position(self.enlarged.map_or(0, |slot| slot as i32));
        window.set_shown(self.shown.len() as i32);
        self.dirty.store(true, Ordering::Release);
        if self.gpu.is_none() {
            // `resume` will start them.
            return;
        }
        if let Some(slot) = self.enlarged
            && self.main.is_none()
        {
            if FEW_HW_DECODERS {
                self.grid.iter_mut().for_each(|w| *w = None);
            }
            self.main = self.watch(slot, StreamKind::Main);
        }
        for i in 0..self.grid.len() {
            let needed = match &self.main {
                None => true,
                // Shown by the main stream as soon as it delivers.
                Some(main) if Some(i) == enlarged => {
                    main.surface.is_empty() && !FEW_HW_DECODERS && !self.single()
                }
                Some(main) => !self.immersive && (main.settled() || !FEW_HW_DECODERS),
            };
            if !needed {
                self.grid[i] = None;
            } else if self.grid[i].is_none() {
                self.grid[i] = self.watch(self.first + i, StreamKind::Sub);
            }
        }
    }

    fn watch(&self, slot: usize, stream: StreamKind) -> Option<Watched> {
        let device = self.device.clone()?;
        let channel = device.info().channels.get(*self.shown.get(slot)?)?.id;
        let dirty = self.dirty.clone();
        let changed = move || dirty.store(true, Ordering::Release);
        let view = LiveView::start(&self.rt, device, channel, stream, self.hw.clone(), changed);
        Some(Watched { view, surface: Surface::default(), status: String::new() })
    }

    /// Stops every stream and frees what belongs to the window's GPU context.
    pub fn suspend(&mut self, window: &Main) {
        self.gpu = None;
        self.main = None;
        self.grid.iter_mut().for_each(|w| *w = None);
        // Painting an image of a lost context would panic.
        for i in 0..self.tiles.row_count() {
            if let Some(tile) = self.tiles.row_data(i) {
                self.tiles.set_row_data(i, Tile { video: Default::default(), ..tile });
            }
        }
        window.set_focused(Tile { video: Default::default(), ..window.get_focused() });
    }

    /// A window appeared: (re)starts the streams.
    pub fn resume(&mut self, window: &Main, device: &wgpu::Device, queue: &wgpu::Queue) {
        self.gpu = Some(Converter::new(device, queue));
        self.sync(window);
    }

    /// Converts the newest frames. Called right before the window is painted.
    pub fn draw(&mut self, window: &Main) {
        let enlarged = self.enlarged_tile();
        let Some(gpu) = &self.gpu else { return };
        let settled = self.main.as_ref().is_some_and(Watched::settled);
        let delivered = self.main.as_ref().is_some_and(|m| !m.surface.is_empty());
        gpu.batch(|encoder| {
            for (i, watched) in self.grid.iter_mut().enumerate() {
                let (Some(watched), Some(mut tile)) = (watched, self.tiles.row_data(i)) else {
                    continue;
                };
                if watched.refresh(gpu, encoder, &mut tile) {
                    self.tiles.set_row_data(i, tile);
                }
            }
            if let Some(main) = &mut self.main {
                let mut tile = window.get_focused();
                if main.refresh(gpu, encoder, &mut tile) {
                    // The small picture of this channel, if any, shows the same.
                    if let Some(i) = enlarged.filter(|_| !main.surface.is_empty()) {
                        self.tiles.set_row_data(i, tile.clone());
                    }
                    window.set_focused(tile);
                }
            }
        });
        let Some(main) = &self.main else { return };
        if main.settled() != settled || main.surface.is_empty() == delivered {
            self.sync(window);
        }
    }

    pub fn stats(&self) -> String {
        let all = self.grid.iter().flatten().chain(&self.main);
        all.map(Watched::stats).collect::<Vec<_>>().join(", ")
    }
}

struct Watched {
    view: LiveView,
    surface: Surface,
    status: String,
}

impl Watched {
    /// Whether it got its decoder, or will not need one for now.
    fn settled(&self) -> bool {
        !self.surface.is_empty() || !matches!(self.view.state(), State::Connecting)
    }

    /// Applies what changed since the last call to the tile.
    fn refresh(
        &mut self,
        gpu: &Converter,
        encoder: &mut wgpu::CommandEncoder,
        tile: &mut Tile,
    ) -> bool {
        let mut changed = false;
        if let Some(image) =
            self.view.take_frame().and_then(|f| self.surface.draw(gpu, encoder, &f))
        {
            tile.video = image;
            changed = true;
        }
        let status = match self.view.state() {
            // There is something better to look at.
            State::Connecting if tile.video.size().width > 0 => String::new(),
            State::Connecting => "Connecting…".to_owned(),
            State::Playing { .. } => String::new(),
            State::Retrying(e) => format!("Reconnecting: {e}"),
            State::Failed(e) => e,
        };
        if status != self.status || (status.is_empty() && !tile.status.is_empty()) {
            tile.status = status.as_str().into();
            self.status = status;
            changed = true;
        }
        changed
    }

    fn stats(&self) -> String {
        match self.view.state() {
            State::Playing { codec, on_gpu } => {
                let codec = match codec {
                    VideoCodec::H264 => "h264",
                    VideoCodec::H265 => "h265",
                    VideoCodec::Mjpeg => "mjpeg",
                };
                format!("{codec}/{} {}", if on_gpu { "gpu" } else { "cpu" }, self.view.decoded())
            }
            other => format!("{other:?}"),
        }
    }
}
