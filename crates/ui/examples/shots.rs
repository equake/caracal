//! Draws the screens of the app with made-up data, in several sizes, without opening a
//! window: `cargo run -p nvr-ui --example shots -- <folder>`. Writes PPM files.

use std::path::PathBuf;
use std::rc::Rc;

use nvr_ui::*;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, WindowAdapter};
use slint::{
    ComponentHandle, Image, ModelRc, PhysicalSize, Rgb8Pixel, SharedPixelBuffer, VecModel,
};

const SIZES: [(u32, u32); 4] = [(1280, 720), (1024, 768), (400, 850), (850, 400)];
const SCENES: [&str; 18] = [
    "devices",
    "views",
    "view-form",
    "view",
    "form",
    "account-form",
    "grid",
    "enlarged",
    "many",
    "many-enlarged",
    "events",
    "picker",
    "channels",
    "recordings",
    "playing",
    "playing-full",
    "cutting-full",
    "settings",
];

struct Headless(Rc<MinimalSoftwareWindow>);

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

fn model<T: Clone + 'static>(items: impl IntoIterator<Item = T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from_iter(items))
}

/// Something like a place seen by a camera.
fn picture(seed: u32) -> Image {
    let (w, h) = (640u32, 360u32);
    let mut pixels = SharedPixelBuffer::<Rgb8Pixel>::new(w, h);
    let horizon = 110 + seed * 37 % 90;
    let sky = [(120, 150, 175), (70, 80, 95), (160, 165, 160), (95, 120, 140)][seed as usize % 4];
    let ground = [(85, 105, 70), (110, 105, 98), (60, 62, 66), (125, 110, 90)][seed as usize % 4];
    for (i, p) in pixels.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = (i as u32 % w, i as u32 / w);
        let house = x > 60 + seed * 53 % 200 && x < 260 + seed * 53 % 200 && y > 60 && y < 230;
        let path = y > horizon && x.abs_diff(420) < (y - horizon) / 2 + 12;
        let (r, g, b) = match (house, path, y < horizon) {
            (true, _, _) => (150, 130, 115),
            (_, true, _) => (165, 160, 150),
            (_, _, true) => sky,
            _ => ground,
        };
        let shade =
            |c: i32| (c + y as i32 / 12 - 15 + (x * 7 + y * 13) as i32 % 5).clamp(0, 255) as u8;
        *p = Rgb8Pixel { r: shade(r), g: shade(g), b: shade(b) };
    }
    Image::from_rgb8(pixels)
}

const CAMERAS: [&str; 9] = [
    "Front gate",
    "Garage",
    "Back yard",
    "Street",
    "Pool",
    "Kitchen door",
    "Hall",
    "Side alley",
    "Roof",
];

fn tile(i: usize) -> Tile {
    Tile {
        name: CAMERAS[i % CAMERAS.len()].into(),
        alarm: if i == 3 { "Motion".into() } else { "".into() },
        status: if i == 7 {
            "Reconnecting: The device takes too long to answer".into()
        } else {
            "".into()
        },
        video: if i == 7 { Image::default() } else { picture(i as u32) },
        // One that is not as wide as its picture.
        ratio: if i == 4 { 4.0 / 3.0 } else { 0.0 },
        by_cloud: i == 1,
    }
}

fn devices(w: &Main) {
    let texts = w.global::<Texts>();
    let saved = |id: &str, name: &str, note: slint::SharedString, channels, picture| SavedEntry {
        id: id.into(),
        name: name.into(),
        note,
        channels,
        picture,
    };
    w.set_devices(model([
        saved("a", "Home", "192.168.0.20".into(), 8, tile(0).video),
        saved(
            "b",
            "Beach house",
            texts.invoke_or_through_cloud("192.168.15.8".into()),
            1,
            tile(4).video,
        ),
        saved("c", "Shop", texts.invoke_through_cloud(), 0, Default::default()),
    ]));
    w.set_views(model([
        saved("d", "Entrances", texts.invoke_channel_count(5), 0, tile(3).video),
        saved("e", "Night", texts.invoke_channel_count_vacant(8, 1), 0, tile(5).video),
    ]));
    w.set_found(model([FoundEntry {
        driver: "xmeye".into(),
        name: "HVR".into(),
        address: "192.168.0.31".into(),
        known: false,
    }]));
    w.set_previews(true);
    w.set_version("0.1.0".into());
}

fn viewer(w: &Main) {
    w.set_page(Page::Viewer);
    w.set_device_name("Home".into());
    w.set_tiles(model((0..9).map(tile)));
    w.set_shown(9);
    w.set_channels(model((0..9).map(|i| ChannelEntry {
        index: i,
        name: CAMERAS[i as usize].into(),
        short: CAMERAS[i as usize].into(),
        device: "".into(),
        shown: i != 8,
    })));
    w.set_has_details(true);
    w.set_has_motors(true);
    w.set_has_alarms(true);
    w.set_unseen_alarms(true);
    let alarm = |id, channel: usize, what: &str, when: &str, active| AlarmEntry {
        id,
        channel: channel as i32,
        name: CAMERAS[channel].into(),
        what: what.into(),
        when: when.into(),
        active,
    };
    w.set_alarms(model([
        alarm(4, 3, "Motion", "14:32:10 · now", true),
        alarm(3, 0, "Person", "14:20:41 – 14:21:03", false),
        alarm(2, 2, "Motion", "13:58:00 – 13:58:12", false),
        alarm(1, 7, "No picture", "12:01:30 – 12:05:00", false),
    ]));
    w.global::<Recordings>().set_can(true);
}

fn enlarged(w: &Main) {
    w.set_enlarged(3);
    w.set_position(3);
    w.set_focused(tile(3));
    w.set_has_sound(true);
    w.set_can_move(true);
}

fn recordings(w: &Main) {
    let r = w.global::<Recordings>();
    r.set_camera(CAMERAS[3].into());
    r.set_month("December 2026".into());
    r.set_offset(2);
    r.set_length(31);
    r.set_last(19);
    r.set_recorded(model((1..=31).map(|d| d > 4 && d < 20)));
    r.set_day(18);
    r.set_day_title("18 December 2026".into());
    let span = |from: f32, to: f32, kind| DaySpan { from, to, kind };
    let spans = [
        span(0.0, 0.3, 0),
        span(0.3, 0.34, 1),
        span(0.34, 0.5, 0),
        span(0.5, 0.53, 1),
        span(0.55, 0.6, 2),
        span(0.6, 1.0, 0),
    ];
    r.set_spans(model(spans.clone()));
    r.set_track(model(spans));
    let file =
        |when: &str, what: &str, kind| FileRow { when: when.into(), what: what.into(), kind };
    r.set_files(model([
        file("00:00:00 – 07:12:00", "Continuous · 1.2 GB", 0),
        file("07:12:00 – 08:09:36", "Motion · 210 MB", 1),
        file("08:09:36 – 12:00:00", "Continuous · 640 MB", 0),
        file("12:00:00 – 12:43:12", "Motion · 96 MB", 1),
        file("13:12:00 – 14:24:00", "Sensor · 180 MB", 2),
    ]));
    r.set_same_day(true);
}

fn scene(w: &Main, name: &str) {
    devices(w);
    match name {
        "account-form" => {
            w.set_page(Page::Form);
            w.set_driver_ids(model(["arenti".into()]));
            w.set_driver_labels(model(["Arenti / Laxihub".into(), "Other".into()]));
            w.set_driver_clouds(model(["Arenti".into(), "".into()]));
            w.set_driver_accounts(model([true, false]));
            w.set_driver_choice(0);
            w.set_form(Form {
                id: "a".into(),
                name: "Garage".into(),
                host: "192.168.0.31".into(),
                username: "admin".into(),
                has_password: true,
                use_cloud: true,
                cloud: "me@example.com".into(),
                has_account_password: true,
                country: "BR".into(),
                ..Default::default()
            });
        }
        "form" => {
            w.set_page(Page::Form);
            w.set_form(Form { username: "admin".into(), ..Default::default() });
            w.set_driver_labels(model(["XMEye / Sofia".into(), "Dahua / Intelbras".into()]));
            w.set_driver_clouds(model(["XMEye".into(), "".into()]));
        }
        "settings" => w.set_page(Page::Settings),
        "devices" => {}
        "views" => w.set_listing_views(true),
        "view-form" => {
            w.set_page(Page::Form);
            let form = Form {
                id: "e".into(),
                view: true,
                name: "Night".into(),
                per_page: 9,
                ..Default::default()
            };
            w.set_form(form);
            let heading = |text: &str, note: slint::SharedString| SourceEntry {
                heading: true,
                text: text.into(),
                note,
                place: 0,
            };
            let channel = |i: usize, place| SourceEntry {
                text: CAMERAS[i].into(),
                place,
                ..Default::default()
            };
            let texts = w.global::<Texts>();
            w.set_sources(model([
                heading(&texts.invoke_vacant(), "".into()),
                channel(6, 2),
                heading("Home", "".into()),
                channel(0, 1),
                channel(1, 0),
                channel(2, 4),
                channel(3, 3),
                heading("Beach house", "".into()),
                channel(4, 5),
                channel(5, 0),
                channel(7, 0),
                heading("Shop", texts.invoke_error_timeout()),
            ]));
            w.set_chosen_sources(5);
        }
        _ => viewer(w),
    }
    let r = w.global::<Recordings>();
    match name {
        "enlarged" => enlarged(w),
        // 32 cameras, in pages.
        "many" | "many-enlarged" => {
            let size = 6;
            w.set_per_page(if name == "many" { 6 } else { 16 });
            w.set_pages(32_i32.div_euclid(size as i32) + i32::from(32 % size > 0));
            w.set_tiles(model((0..size).map(tile)));
            w.set_shown(32);
            if name == "many-enlarged" {
                enlarged(w);
            }
        }
        "events" => w.set_section(Section::Events),
        "picker" => w.set_section(Section::Recordings),
        "channels" => w.set_section(Section::Channels),
        "view" => {
            w.set_view(true);
            w.set_device_name("Entrances".into());
            let device =
                |i: usize| ["Home", "Shop", "Recorder of the beach house, upstairs"][i % 3];
            let name = |i: usize| format!("{} · {}", CAMERAS[i], device(i)).into();
            w.set_tiles(model((0..9).map(|i| Tile { name: name(i), ..tile(i) })));
            w.set_channels(model((0..9).map(|i| ChannelEntry {
                index: i as i32,
                name: name(i),
                short: CAMERAS[i].into(),
                device: device(i).into(),
                shown: i != 8,
            })));
            w.set_section(Section::Channels);
        }
        "recordings" => {
            enlarged(w);
            recordings(w);
            w.set_section(Section::Recordings);
        }
        "playing" | "playing-full" | "cutting-full" => {
            enlarged(w);
            recordings(w);
            r.set_replaying(true);
            r.set_playing(3);
            r.set_clock("12:20:31".into());
            r.set_track_now(0.5142);
            r.set_first_motion(0.3);
            r.set_last_motion(0.5);
            w.set_immersive(name != "playing");
            if name == "cutting-full" {
                r.set_cut_from(0.505);
                r.set_cut_to(0.52);
                r.set_cutting(true);
            }
        }
        _ => {}
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let folder = PathBuf::from(std::env::args().nth(1).ok_or("which folder?")?);
    std::fs::create_dir_all(&folder)?;
    let language = std::env::args().nth(2).unwrap_or_default();
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless(adapter.clone())))?;
    let all = SIZES.iter().flat_map(|size| [(size, "light", 1), (size, "dark", 2)]);
    for (&(width, height), theme, appearance) in all {
        for name in SCENES {
            let window = Main::new()?;
            slint::select_bundled_translation(&language)?;
            window.show()?;
            adapter.set_size(PhysicalSize::new(width, height));
            window.set_appearance(appearance);
            // Nothing halfway. The settings show what is usual.
            window.set_fades(name == "settings");
            scene(&window, name);
            // What follows from the first paint, such as sizes, shows in the next ones.
            let mut pixels = SharedPixelBuffer::<Rgb8Pixel>::new(width, height);
            for _ in 0..3 {
                slint::platform::update_timers_and_animations();
                adapter.request_redraw();
                adapter.draw_if_needed(|r| {
                    r.render(pixels.make_mut_slice(), width as usize);
                });
            }
            let mut file = format!("P6 {width} {height} 255\n").into_bytes();
            file.extend(pixels.as_bytes());
            std::fs::write(folder.join(format!("{theme}-{name}-{width}x{height}.ppm")), file)?;
            window.hide()?;
        }
    }
    Ok(())
}
