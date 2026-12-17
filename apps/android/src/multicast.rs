//! Android drops broadcasts received over Wi-Fi, to save power, unless the app holds
//! a "multicast lock".

use jni::errors::Result;
use jni::objects::{Global, JObject, JValue};
use jni::{Env, JavaVM, jni_sig, jni_str};
use nvr_ui::android::AndroidApp;

pub struct MulticastLock(Global<JObject<'static>>);

impl MulticastLock {
    /// `None` if the system refuses, which some phones make up for by not dropping anything.
    pub fn acquire(app: &AndroidApp) -> Option<Self> {
        // SAFETY: the pointer is valid for as long as the process lives.
        let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
        vm.attach_current_thread(|env| Self::create(env, app))
            .inspect_err(|e| log::warn!("cannot hold a multicast lock: {e}"))
            .ok()
    }

    fn create(env: &mut Env, app: &AndroidApp) -> Result<Self> {
        let activity = app.activity_as_ptr().cast();
        // SAFETY: `app` keeps this reference alive, and the cast does not take ownership.
        let activity = unsafe { env.as_cast_raw::<JObject>(&activity)? };
        let wifi = env.new_string("wifi")?;
        let manager = env
            .call_method(
                &*activity,
                jni_str!("getSystemService"),
                jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
                &[JValue::Object(&wifi)],
            )?
            .l()?;
        let tag = env.new_string("caracal search")?;
        let lock = env
            .call_method(
                &manager,
                jni_str!("createMulticastLock"),
                jni_sig!("(Ljava/lang/String;)Landroid/net/wifi/WifiManager$MulticastLock;"),
                &[JValue::Object(&tag)],
            )?
            .l()?;
        env.call_method(&lock, jni_str!("acquire"), jni_sig!("()V"), &[])?;
        Ok(Self(env.new_global_ref(&lock)?))
    }
}

impl Drop for MulticastLock {
    fn drop(&mut self) {
        let released = JavaVM::singleton().and_then(|vm| {
            vm.attach_current_thread(|env| {
                env.call_method(&self.0, jni_str!("release"), jni_sig!("()V"), &[]).map(drop)
            })
        });
        if let Err(e) = released {
            log::warn!("cannot release the multicast lock: {e}");
        }
    }
}
