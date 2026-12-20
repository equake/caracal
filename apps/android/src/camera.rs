//! Reads QR codes with the phone's camera, through the part of Camera2 that the NDK has.
//! Nothing here keeps or logs what the camera sees.

use std::any::Any;
use std::ffi::{CStr, c_int, c_void};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::time::{Duration, Instant};

use jni::errors::Result as JniResult;
use jni::objects::{Global, JObject, JValue};
use jni::{Env, JavaVM, jni_sig, jni_str};
use ndk::media::image_reader::{AcquireResult, Image, ImageFormat, ImageReader};
use ndk::native_window::NativeWindow;
use ndk_sys::{self as sys, acamera_metadata_tag as Tag, camera_status_t};
use nvr_core::{CodeCamera, Seen};
use nvr_scan::{Luma, Square};
use nvr_ui::android::AndroidApp;

// `ndk-sys` declares the functions, but does not link to them.
#[link(name = "camera2ndk")]
unsafe extern "C" {}

const PERMISSION: &str = "android.permission.CAMERA";
/// PackageManager.PERMISSION_GRANTED.
const GRANTED: i32 = 0;
/// Enough for a code that fills a third of the picture.
const PIXELS: i64 = 1280 * 720;
/// What the user sees. Cameras give up to 30 pictures a second.
const SHOW_EVERY: Duration = Duration::from_millis(60);
const READ_EVERY: Duration = Duration::from_millis(150);

type Report = Arc<dyn Fn(Seen) + Send + Sync>;

pub struct PhoneCamera(pub AndroidApp);

impl PhoneCamera {
    fn with_activity<T>(
        &self,
        action: impl FnOnce(&mut Env, &JObject) -> JniResult<T>,
    ) -> JniResult<T> {
        // SAFETY: the pointer is valid for as long as the process lives.
        let vm = unsafe { JavaVM::from_raw(self.0.vm_as_ptr().cast()) };
        let activity = self.0.activity_as_ptr().cast();
        vm.attach_current_thread(|env| {
            // SAFETY: `self.0` keeps this reference alive, and the cast does not take ownership.
            let activity = unsafe { env.as_cast_raw::<JObject>(&activity)? };
            action(env, &activity)
        })
    }
}

impl CodeCamera for PhoneCamera {
    fn allowed(&self) -> bool {
        self.with_activity(|env, activity| {
            let permission = env.new_string(PERMISSION)?;
            let sig = jni_sig!("(Ljava/lang/String;)I");
            let args = [JValue::Object(&permission)];
            env.call_method(activity, jni_str!("checkSelfPermission"), sig, &args)?.i()
        })
        .inspect_err(|e| log::warn!("camera permission: {e}"))
        .is_ok_and(|answer| answer == GRANTED)
    }

    /// The answer goes to a method that only a Java class could have: look at `allowed`.
    fn ask(&self) {
        let activity = match self.with_activity(|env, activity| env.new_global_ref(activity)) {
            Ok(activity) => activity,
            Err(e) => return log::warn!("camera permission: {e}"),
        };
        self.0.run_on_java_main_thread(Box::new(move || {
            let result = JavaVM::singleton()
                .and_then(|vm| vm.attach_current_thread(|env| request(env, &activity)));
            if let Err(e) = result {
                log::warn!("camera permission: {e}");
            }
        }));
    }

    fn open(&self, seen: Box<dyn Fn(Seen) + Send + Sync>) -> Result<Box<dyn Any + Send>, String> {
        let display = self
            .with_activity(|env, activity| {
                let sig = jni_sig!("()Landroid/view/WindowManager;");
                let manager =
                    env.call_method(activity, jni_str!("getWindowManager"), sig, &[])?.l()?;
                let sig = jni_sig!("()Landroid/view/Display;");
                let display =
                    env.call_method(&manager, jni_str!("getDefaultDisplay"), sig, &[])?.l()?;
                env.new_global_ref(&display)
            })
            .map_err(|e| e.to_string())?;
        Ok(Box::new(Session::open(display, seen.into())?))
    }
}

fn request(env: &mut Env, activity: &Global<JObject<'static>>) -> JniResult<()> {
    let permission = env.new_string(PERMISSION)?;
    let list = env.new_object_array(1, jni_str!("java/lang/String"), &permission)?;
    let sig = jni_sig!("([Ljava/lang/String;I)V");
    let args = [JValue::Object(&list), JValue::Int(0)];
    env.call_method(activity, jni_str!("requestPermissions"), sig, &args)?;
    Ok(())
}

fn check(what: &str, status: camera_status_t) -> Result<(), String> {
    match status {
        camera_status_t::ACAMERA_OK => Ok(()),
        status => Err(format!("{what}: {}", status.0)),
    }
}

/// An object of the camera library, freed by the function beside it.
struct Owned<T>(*mut T, unsafe extern "C" fn(*mut T));

impl<T> Owned<T> {
    fn new(
        what: &str,
        free: unsafe extern "C" fn(*mut T),
        create: impl FnOnce(*mut *mut T) -> camera_status_t,
    ) -> Result<Self, String> {
        let mut object = null_mut();
        check(what, create(&mut object))?;
        if object.is_null() {
            return Err(format!("{what}: nothing"));
        }
        Ok(Self(object, free))
    }
}

impl<T> Drop for Owned<T> {
    fn drop(&mut self) {
        // SAFETY: `new` made sure there is an object, and only this frees it.
        unsafe { (self.1)(self.0) }
    }
}

/// A working camera. Closed, in the order of the fields, when dropped.
struct Session {
    _session: Owned<sys::ACameraCaptureSession>,
    _request: Owned<sys::ACaptureRequest>,
    _target: Owned<sys::ACameraOutputTarget>,
    _outputs: Owned<sys::ACaptureSessionOutputContainer>,
    _output: Owned<sys::ACaptureSessionOutput>,
    _device: Owned<sys::ACameraDevice>,
    _manager: Owned<sys::ACameraManager>,
    _window: NativeWindow,
    /// Waits for the picture being read, if any.
    _reader: ImageReader,
    /// What the camera reports its problems to.
    _report: Box<Report>,
}

// SAFETY: these objects have locks of their own and belong to no thread.
unsafe impl Send for Session {}

impl Session {
    fn open(display: Global<JObject<'static>>, report: Report) -> Result<Self, String> {
        // SAFETY: no arguments. Null is refused by `Owned::new`.
        let manager = Owned::new("camera manager", sys::ACameraManager_delete, |to| unsafe {
            *to = sys::ACameraManager_create();
            camera_status_t::ACAMERA_OK
        })?;
        let chosen = Chosen::find(&manager)?;
        let (width, height) = chosen.size;
        log::info!("camera: {width}x{height}, turned {} degrees", chosen.orientation);

        let problem = |e: ndk::media_error::MediaError| format!("camera pictures: {e}");
        // Two, as the newest can only be taken while holding the one before it.
        let mut reader =
            ImageReader::new(width, height, ImageFormat::YUV_420_888, 2).map_err(problem)?;
        let mut eye = Eye::new(display, chosen.orientation, report.clone());
        reader.set_image_listener(Box::new(move |reader| eye.look(reader))).map_err(problem)?;
        let window = reader.window().map_err(problem)?;
        let surface = window.ptr().as_ptr();

        let report = Box::new(report);
        let context = (&raw const *report).cast_mut().cast::<c_void>();
        let mut callbacks = sys::ACameraDevice_StateCallbacks {
            context,
            onDisconnected: Some(disconnected),
            onError: Some(failed),
        };
        // SAFETY: in all of these the objects given are alive, and the library keeps
        // copies of the structures. `Session` keeps alive whatever they point to.
        unsafe {
            let device = Owned::new("open camera", close_device, |to| {
                let id = chosen.id.as_ptr();
                sys::ACameraManager_openCamera(manager.0, id, &mut callbacks, to)
            })?;
            let output = Owned::new("camera output", sys::ACaptureSessionOutput_free, |to| {
                sys::ACaptureSessionOutput_create(surface, to)
            })?;
            let free = sys::ACaptureSessionOutputContainer_free;
            let outputs = Owned::new("camera outputs", free, |to| {
                sys::ACaptureSessionOutputContainer_create(to)
            })?;
            let status = sys::ACaptureSessionOutputContainer_add(outputs.0, output.0);
            check("camera outputs", status)?;
            let target = Owned::new("camera target", sys::ACameraOutputTarget_free, |to| {
                sys::ACameraOutputTarget_create(surface, to)
            })?;
            let request = Owned::new("camera request", sys::ACaptureRequest_free, |to| {
                let template = sys::ACameraDevice_request_template::TEMPLATE_PREVIEW;
                sys::ACameraDevice_createCaptureRequest(device.0, template, to)
            })?;
            check("camera request", sys::ACaptureRequest_addTarget(request.0, target.0))?;
            if chosen.focuses {
                let mode = Tag::ACAMERA_CONTROL_AF_MODE.0;
                let status = sys::ACaptureRequest_setEntry_u8(request.0, mode, 1, &FOCUS);
                check("camera focus", status)?;
            }
            let states = sys::ACameraCaptureSession_stateCallbacks {
                context: null_mut(),
                onClosed: Some(ignore),
                onReady: Some(ignore),
                onActive: Some(ignore),
            };
            let session = Owned::new("camera session", sys::ACameraCaptureSession_close, |to| {
                sys::ACameraDevice_createCaptureSession(device.0, outputs.0, &states, to)
            })?;
            let (mut requests, none) = ([request.0], null_mut());
            let requests = requests.as_mut_ptr();
            let status = sys::ACameraCaptureSession_setRepeatingRequest(
                session.0,
                none,
                1,
                requests,
                none.cast(),
            );
            check("start camera", status)?;
            Ok(Self {
                _session: session,
                _request: request,
                _target: target,
                _outputs: outputs,
                _output: output,
                _device: device,
                _manager: manager,
                _window: window,
                _reader: reader,
                _report: report,
            })
        }
    }
}

unsafe extern "C" fn close_device(device: *mut sys::ACameraDevice) {
    // SAFETY: the caller gives up an open device. It cannot be helped if it fails.
    unsafe { sys::ACameraDevice_close(device) };
}

unsafe extern "C" fn ignore(_: *mut c_void, _: *mut sys::ACameraCaptureSession) {}

unsafe extern "C" fn disconnected(context: *mut c_void, _: *mut sys::ACameraDevice) {
    // SAFETY: `Session` drops it only after closing the device.
    let report = unsafe { &*context.cast::<Report>() };
    report(Seen::Lost("taken by another app".into()));
}

unsafe extern "C" fn failed(context: *mut c_void, _: *mut sys::ACameraDevice, error: c_int) {
    // SAFETY: as above.
    let report = unsafe { &*context.cast::<Report>() };
    report(Seen::Lost(format!("camera error {error}")));
}

/// Focuses by itself, again and again.
const FOCUS: u8 =
    sys::acamera_metadata_enum_acamera_control_af_mode::ACAMERA_CONTROL_AF_MODE_CONTINUOUS_PICTURE.0
        as u8;
const BACK: u8 = sys::acamera_metadata_enum_acamera_lens_facing::ACAMERA_LENS_FACING_BACK.0 as u8;

struct Chosen {
    id: std::ffi::CString,
    size: (i32, i32),
    /// Clockwise degrees that put the picture upright, with the phone upright.
    orientation: i32,
    focuses: bool,
}

impl Chosen {
    /// The first camera on the back, or else any.
    fn find(manager: &Owned<sys::ACameraManager>) -> Result<Self, String> {
        let mut other = None;
        // SAFETY: the list is only read while it lives, and has as many names as it says.
        unsafe {
            let free = sys::ACameraManager_deleteCameraIdList;
            let list = Owned::new("list cameras", free, |to| {
                sys::ACameraManager_getCameraIdList(manager.0, to)
            })?;
            for i in 0..usize::try_from((*list.0).numCameras).unwrap_or(0) {
                let id = CStr::from_ptr(*(*list.0).cameraIds.add(i));
                let about = Owned::new("read camera", sys::ACameraMetadata_free, |to| {
                    sys::ACameraManager_getCameraCharacteristics(manager.0, id.as_ptr(), to)
                });
                let Ok(about) = about.inspect_err(|e| log::warn!("{e}")) else { continue };
                let Some(size) = size(&about) else { continue };
                let facing = bytes(&about, Tag::ACAMERA_LENS_FACING);
                let chosen = Self {
                    id: id.to_owned(),
                    size,
                    orientation: numbers(&about, Tag::ACAMERA_SENSOR_ORIENTATION)
                        .first()
                        .map_or(0, |degrees| degrees.rem_euclid(360)),
                    focuses: bytes(&about, Tag::ACAMERA_CONTROL_AF_AVAILABLE_MODES)
                        .contains(&FOCUS),
                };
                if facing.first() == Some(&BACK) {
                    return Ok(chosen);
                }
                other.get_or_insert(chosen);
            }
        }
        other.ok_or_else(|| "no camera".into())
    }
}

fn entry(
    about: &Owned<sys::ACameraMetadata>,
    tag: Tag,
) -> Option<sys::ACameraMetadata_const_entry> {
    let data = sys::ACameraMetadata_const_entry__bindgen_ty_1 { u8_: null() };
    let mut entry = sys::ACameraMetadata_const_entry { tag: 0, type_: 0, count: 0, data };
    // SAFETY: both are alive.
    let status = unsafe { sys::ACameraMetadata_getConstEntry(about.0, tag.0, &mut entry) };
    (status == camera_status_t::ACAMERA_OK && entry.count > 0).then_some(entry)
}

fn bytes(about: &Owned<sys::ACameraMetadata>, tag: Tag) -> &[u8] {
    match entry(about, tag) {
        // SAFETY: the type was checked, and the data lives as long as `about`.
        Some(e) if e.type_ == 0 => unsafe {
            std::slice::from_raw_parts(e.data.u8_, e.count as usize)
        },
        _ => &[],
    }
}

fn numbers(about: &Owned<sys::ACameraMetadata>, tag: Tag) -> &[i32] {
    match entry(about, tag) {
        // SAFETY: as above.
        Some(e) if e.type_ == 1 => unsafe {
            std::slice::from_raw_parts(e.data.i32_, e.count as usize)
        },
        _ => &[],
    }
}

/// The closest to the wanted one.
fn size(about: &Owned<sys::ACameraMetadata>) -> Option<(i32, i32)> {
    numbers(about, Tag::ACAMERA_SCALER_AVAILABLE_STREAM_CONFIGURATIONS)
        .chunks_exact(4)
        // Format, width, height, and whether it goes into the camera instead.
        .filter(|c| c[0] == i32::from(ImageFormat::YUV_420_888) && c[3] == 0)
        .map(|c| (c[1], c[2]))
        .min_by_key(|(w, h)| (i64::from(*w) * i64::from(*h) - PIXELS).abs())
}

/// Looks at the pictures, on a thread of the system. While it is busy the camera
/// replaces the ones waiting, so there is never a queue.
struct Eye {
    display: Global<JObject<'static>>,
    orientation: i32,
    report: Report,
    shown: Option<Instant>,
    read: Option<Instant>,
}

impl Eye {
    fn new(display: Global<JObject<'static>>, orientation: i32, report: Report) -> Self {
        Self { display, orientation, report, shown: None, read: None }
    }

    fn look(&mut self, reader: &ImageReader) {
        // Always taken, or the camera stops for lack of room.
        let Ok(AcquireResult::Image(image)) = reader.acquire_latest_image() else { return };
        let now = Instant::now();
        let due = |last: Option<Instant>, every| last.is_none_or(|last| now - last >= every);
        if !due(self.shown, SHOW_EVERY) {
            return;
        }
        self.shown = Some(now);
        let square = self.square(&image);
        drop(image);
        let Some(square) = square else { return };
        if due(self.read, READ_EVERY) {
            self.read = Some(now);
            if let Some(text) = square.read() {
                (self.report)(Seen::Text(text));
            }
        }
        (self.report)(Seen::Picture { side: square.side as u32, data: square.data });
    }

    fn square(&self, image: &Image) -> Option<Square> {
        let size = |v: ndk::media_error::Result<i32>| usize::try_from(v.ok()?).ok();
        let luma = Luma {
            data: image.plane_data(0).ok()?,
            width: size(image.width())?,
            height: size(image.height())?,
            stride: size(image.plane_row_stride(0))?,
        };
        luma.middle(self.quarters())
    }

    /// How much to turn the pictures, which depends on how the phone is held.
    fn quarters(&self) -> u32 {
        let held = JavaVM::singleton().and_then(|vm| {
            vm.attach_current_thread(|env| {
                env.call_method(&self.display, jni_str!("getRotation"), jni_sig!("()I"), &[])?.i()
            })
        });
        ((self.orientation / 90 - held.unwrap_or(0)).rem_euclid(4)) as u32
    }
}
