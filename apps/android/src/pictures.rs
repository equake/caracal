//! Keeps pictures in the gallery.

use jni::errors::Result;
use jni::objects::{JObject, JValue};
use jni::{Env, JavaVM, jni_sig, jni_str};
use nvr_ui::android::AndroidApp;

const FOLDER: &str = "Pictures/Caracal";
/// Before Android 10 this takes a permission the app does not ask for.
const MIN_SDK: i32 = 29;

pub fn save(app: &AndroidApp, name: &str, jpeg: &[u8]) -> std::result::Result<String, String> {
    if app.config().sdk_version() < MIN_SDK {
        return Err("needs Android 10 or newer".into());
    }
    // SAFETY: the pointer is valid for as long as the process lives.
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
    let activity = app.activity_as_ptr().cast();
    vm.attach_current_thread(|env| {
        // SAFETY: `app` keeps this reference alive, and the cast does not take ownership.
        let activity = unsafe { env.as_cast_raw::<JObject>(&activity)? };
        insert(env, &activity, name, jpeg)
    })
    .map_err(|e| e.to_string())?;
    Ok(FOLDER.into())
}

fn insert(env: &mut Env, activity: &JObject, name: &str, jpeg: &[u8]) -> Result<()> {
    let resolver = env
        .call_method(
            activity,
            jni_str!("getContentResolver"),
            jni_sig!("()Landroid/content/ContentResolver;"),
            &[],
        )?
        .l()?;
    let values = env.new_object(jni_str!("android/content/ContentValues"), jni_sig!("()V"), &[])?;
    // Android makes the name unique.
    let columns = [
        ("_display_name", format!("{name}.jpg")),
        ("mime_type", "image/jpeg".into()),
        ("relative_path", FOLDER.into()),
    ];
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
            jni_str!("android/provider/MediaStore$Images$Media"),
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
    let bytes = env.byte_array_from_slice(jpeg)?;
    env.call_method(&stream, jni_str!("write"), jni_sig!("([B)V"), &[JValue::Object(&bytes)])?;
    env.call_method(&stream, jni_str!("close"), jni_sig!("()V"), &[])?;
    Ok(())
}
