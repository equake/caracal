//! Hides the system bars, and keeps the screen on.

use jni::errors::Result;
use jni::objects::{Global, JObject, JValue};
use jni::{Env, JavaVM, jni_sig, jni_str};
use nvr_ui::android::AndroidApp;

/// Bars hidden, coming back for a moment with a swipe from the edge. These are
/// View.SYSTEM_UI_FLAG_HIDE_NAVIGATION, _FULLSCREEN and _IMMERSIVE_STICKY, which unlike
/// WindowInsetsController exist in every version we support.
const HIDDEN: i32 = 0x2 | 0x4 | 0x1000;

pub fn set_full(app: &AndroidApp, on: bool) {
    with_view(app, "full screen", move |env, view| {
        let flags = JValue::Int(if on { HIDDEN } else { 0 });
        env.call_method(view, jni_str!("setSystemUiVisibility"), jni_sig!("(I)V"), &[flags])?;
        Ok(())
    });
}

/// Only counts while the app is on screen.
pub fn keep_awake(app: &AndroidApp, on: bool) {
    with_view(app, "keeping the screen on", move |env, view| {
        let on = [JValue::Bool(on)];
        env.call_method(view, jni_str!("setKeepScreenOn"), jni_sig!("(Z)V"), &on)?;
        Ok(())
    });
}

/// Does something to the view that has all the others.
fn with_view(
    app: &AndroidApp,
    what: &'static str,
    action: impl FnOnce(&mut Env, &JObject) -> Result<()> + Send + 'static,
) {
    // SAFETY: the pointer is valid for as long as the process lives.
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
    let activity = app.activity_as_ptr().cast();
    let activity = vm.attach_current_thread(|env| {
        // SAFETY: `app` keeps this reference alive, and the cast does not take ownership.
        let activity = unsafe { env.as_cast_raw::<JObject>(&activity)? };
        env.new_global_ref(&*activity)
    });
    let activity = match activity {
        Ok(activity) => activity,
        Err(e) => return log::warn!("{what}: {e}"),
    };
    // Views may only be touched there. `AndroidApp::set_window_flags` would do without,
    // but deadlocks when called while handling an event.
    app.run_on_java_main_thread(Box::new(move || {
        let result = JavaVM::singleton()
            .and_then(|vm| vm.attach_current_thread(|env| apply(env, &activity, action)));
        if let Err(e) = result {
            log::warn!("{what}: {e}");
        }
    }));
}

fn apply(
    env: &mut Env,
    activity: &Global<JObject<'static>>,
    action: impl FnOnce(&mut Env, &JObject) -> Result<()>,
) -> Result<()> {
    let window = env
        .call_method(activity, jni_str!("getWindow"), jni_sig!("()Landroid/view/Window;"), &[])?
        .l()?;
    let view = env
        .call_method(&window, jni_str!("getDecorView"), jni_sig!("()Landroid/view/View;"), &[])?
        .l()?;
    action(env, &view)
}
