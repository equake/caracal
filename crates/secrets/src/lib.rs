//! Passwords in the operating system's own vault: Secret Service on Linux, Keychain
//! on macOS, Credential Manager on Windows and the Keystore on Android.

use keyring_core::{Entry, Error};
use nvr_core::Secrets;

#[cfg(target_os = "android")]
use android_native_keyring_store::Store;
#[cfg(target_os = "macos")]
use apple_native_keyring_store::keychain::Store;
#[cfg(target_os = "windows")]
use windows_native_keyring_store::Store;
#[cfg(target_os = "linux")]
use zbus_secret_service_keyring_store::Store;

pub struct Keychain {
    /// Groups this app's entries in the vault.
    service: &'static str,
}

impl Keychain {
    pub fn new(service: &'static str) -> Self {
        Self { service }
    }

    fn entry(&self, id: &str) -> Result<Entry, Error> {
        // Opened on first use, and again if it failed: the vault may start late.
        if keyring_core::get_default_store().is_none() {
            keyring_core::set_default_store(Store::new()?);
        }
        Entry::new(self.service, id)
    }
}

impl Secrets for Keychain {
    fn get(&self, id: &str) -> Result<Option<String>, String> {
        match self.entry(id).and_then(|e| e.get_password()) {
            Ok(password) => Ok(Some(password)),
            Err(Error::NoEntry) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn set(&self, id: &str, secret: &str) -> Result<(), String> {
        self.entry(id).and_then(|e| e.set_password(secret)).map_err(|e| e.to_string())
    }

    fn delete(&self, id: &str) -> Result<(), String> {
        match self.entry(id).and_then(|e| e.delete_credential()) {
            Ok(()) | Err(Error::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}
