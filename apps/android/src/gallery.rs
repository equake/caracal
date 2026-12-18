//! Keeps pictures and videos in the gallery.

use std::io::Read;
use std::path::{Path, PathBuf};

use jni::errors::Result;
use jni::objects::{JObject, JValue};
use jni::{Env, JavaVM, jni_sig, jni_str};
use nvr_ui::android::AndroidApp;

const PICTURES: &str = "Pictures/Caracal";
const VIDEOS: &str = "Movies/Caracal";
/// Before Android 10 this takes a permission the app does not ask for.
const MIN_SDK: i32 = 29;
/// Of a video, copied at a time.
const CHUNK: usize = 1 << 20;

pub fn save_picture(
    app: &AndroidApp,
    name: &str,
    jpeg: &[u8],
) -> std::result::Result<String, String> {
    with_activity(app, |env, activity| {
        let (stream, _) = open(env, activity, Gallery::Pictures, &format!("{name}.jpg"))?;
        let bytes = env.byte_array_from_slice(jpeg)?;
        env.call_method(&stream, jni_str!("write"), jni_sig!("([B)V"), &[JValue::Object(&bytes)])?;
        env.call_method(&stream, jni_str!("close"), jni_sig!("()V"), &[])?;
        Ok(())
    })?;
    Ok(PICTURES.into())
}

/// Copies the file into the gallery, then removes it. Half a copy is not left there.
pub fn keep_video(
    app: &AndroidApp,
    name: &str,
    file: &Path,
) -> std::result::Result<PathBuf, String> {
    let mut source = std::fs::File::open(file).map_err(|e| e.to_string())?;
    let mut failed: Option<std::io::Error> = None;
    with_activity(app, |env, activity| {
        let (stream, uri) = open(env, activity, Gallery::Videos, &format!("{name}.mp4"))?;
        let copied = copy(env, &stream, &mut source, &mut failed);
        let closed = env.call_method(&stream, jni_str!("close"), jni_sig!("()V"), &[]).map(drop);
        let written = copied.and(closed);
        if written.is_err() || failed.is_some() {
            env.exception_clear();
            remove(env, activity, &uri);
            // The error of reading is told instead.
            return written.and(Err(jni::errors::Error::JavaException));
        }
        Ok(())
    })
    .map_err(|e| failed.map_or(e, |io| io.to_string()))?;
    let _ = std::fs::remove_file(file);
    Ok(PathBuf::from(VIDEOS))
}

fn copy(
    env: &mut Env,
    stream: &JObject,
    source: &mut std::fs::File,
    failed: &mut Option<std::io::Error>,
) -> Result<()> {
    let chunk = env.new_byte_array(CHUNK)?;
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = match source.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) => {
                *failed = Some(e);
                return Ok(());
            }
        };
        chunk.set_region(env, 0, signed(&buf[..n]))?;
        let args = [JValue::Object(&chunk), JValue::Int(0), JValue::Int(n as i32)];
        env.call_method(stream, jni_str!("write"), jni_sig!("([BII)V"), &args)?;
    }
}

fn remove(env: &mut Env, activity: &JObject, uri: &JObject) {
    let removed = (|| -> Result<()> {
        let resolver = resolver(env, activity)?;
        let none = JObject::null();
        env.call_method(
            &resolver,
            jni_str!("delete"),
            jni_sig!("(Landroid/net/Uri;Ljava/lang/String;[Ljava/lang/String;)I"),
            &[JValue::Object(uri), JValue::Object(&none), JValue::Object(&none)],
        )?;
        Ok(())
    })();
    if removed.is_err() {
        env.exception_clear();
    }
}

fn signed(bytes: &[u8]) -> &[i8] {
    // SAFETY: u8 and i8 have the same size and alignment, and every bit pattern is valid.
    unsafe { std::slice::from_raw_parts(bytes.as_ptr().cast(), bytes.len()) }
}

fn with_activity(
    app: &AndroidApp,
    f: impl FnOnce(&mut Env, &JObject) -> Result<()>,
) -> std::result::Result<(), String> {
    if app.config().sdk_version() < MIN_SDK {
        return Err("needs Android 10 or newer".into());
    }
    // SAFETY: the pointer is valid for as long as the process lives.
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
    let activity = app.activity_as_ptr().cast();
    vm.attach_current_thread(|env| {
        // SAFETY: `app` keeps this reference alive, and the cast does not take ownership.
        let activity = unsafe { env.as_cast_raw::<JObject>(&activity)? };
        f(env, &activity)
    })
    .map_err(|e| e.to_string())
}

#[derive(Clone, Copy)]
enum Gallery {
    Pictures,
    Videos,
}

fn resolver<'local>(env: &mut Env<'local>, activity: &JObject) -> Result<JObject<'local>> {
    env.call_method(
        activity,
        jni_str!("getContentResolver"),
        jni_sig!("()Landroid/content/ContentResolver;"),
        &[],
    )?
    .l()
}

/// A new file in the gallery, to write into, and its address. Android makes the name
/// unique.
fn open<'local>(
    env: &mut Env<'local>,
    activity: &JObject,
    gallery: Gallery,
    file_name: &str,
) -> Result<(JObject<'local>, JObject<'local>)> {
    let (folder, mime, collection) = match gallery {
        Gallery::Pictures => {
            (PICTURES, "image/jpeg", jni_str!("android/provider/MediaStore$Images$Media"))
        }
        Gallery::Videos => {
            (VIDEOS, "video/mp4", jni_str!("android/provider/MediaStore$Video$Media"))
        }
    };
    let resolver = resolver(env, activity)?;
    let values = env.new_object(jni_str!("android/content/ContentValues"), jni_sig!("()V"), &[])?;
    let columns = [("_display_name", file_name), ("mime_type", mime), ("relative_path", folder)];
    for (column, value) in columns {
        let (column, value) = (env.new_string(column)?, env.new_string(value)?);
        env.call_method(
            &values,
            jni_str!("put"),
            jni_sig!("(Ljava/lang/String;Ljava/lang/String;)V"),
            &[JValue::Object(&column), JValue::Object(&value)],
        )?;
    }
    let collection = env
        .get_static_field(
            collection,
            jni_str!("EXTERNAL_CONTENT_URI"),
            jni_sig!("Landroid/net/Uri;"),
        )?
        .l()?;
    let uri = env
        .call_method(
            &resolver,
            jni_str!("insert"),
            jni_sig!("(Landroid/net/Uri;Landroid/content/ContentValues;)Landroid/net/Uri;"),
            &[JValue::Object(&collection), JValue::Object(&values)],
        )?
        .l()?;
    let stream = env
        .call_method(
            &resolver,
            jni_str!("openOutputStream"),
            jni_sig!("(Landroid/net/Uri;)Ljava/io/OutputStream;"),
            &[JValue::Object(&uri)],
        )?
        .l()?;
    Ok((stream, uri))
}
