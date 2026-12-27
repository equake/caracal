//! Reaching the saved devices: which driver speaks to each, and with what password.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use nvr_device::{Account, Credentials, Device, Driver, Endpoint, Error, Found, QrDevice};
use tokio::runtime::Handle;
use tokio::task::JoinSet;

use crate::{SavedDevice, Secrets};

/// How to connect to a device.
pub type Link = (Arc<dyn Driver>, Endpoint);

/// What a device needs to be reached.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Passwords {
    /// Empty if the device has no address of its own, only an account.
    pub device: String,
    /// Of the account in the maker's cloud, if it is reached with one.
    pub account: Option<String>,
}

/// Where the vault has the password of the account of a device.
pub fn account_key(id: &str) -> String {
    format!("{id}-account")
}

/// Its work runs on the runtime, so what it returns may be awaited anywhere, such as in the
/// event loop of a window.
pub struct Hub {
    runtime: Handle,
    drivers: Vec<Arc<dyn Driver>>,
    secrets: Arc<dyn Secrets>,
    /// Passwords typed in this session, so that a missing vault is only a nuisance.
    typed: Mutex<HashMap<String, String>>,
}

impl Hub {
    /// The first driver is suggested for new devices.
    pub fn new(runtime: Handle, drivers: Vec<Arc<dyn Driver>>, secrets: Arc<dyn Secrets>) -> Self {
        Self { runtime, drivers, secrets, typed: Mutex::default() }
    }

    pub fn runtime(&self) -> &Handle {
        &self.runtime
    }

    pub fn drivers(&self) -> &[Arc<dyn Driver>] {
        &self.drivers
    }

    pub fn driver(&self, id: &str) -> Option<&Arc<dyn Driver>> {
        self.drivers.iter().find(|d| d.id() == id)
    }

    /// The device a QR code is about, and the id of the driver that knows it.
    pub fn read_code(&self, text: &str) -> Option<(&'static str, QrDevice)> {
        self.drivers.iter().find_map(|d| Some((d.id(), d.parse_qr(text)?)))
    }

    /// Starts at once, and goes on even if what it returns is dropped.
    pub fn run<T, F>(&self, task: F) -> impl Future<Output = Result<T, Error>> + Send + use<T, F>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, Error>> + Send + 'static,
    {
        let task = self.runtime.spawn(task);
        async { task.await.unwrap_or_else(|e| Err(Error::Protocol(e.to_string()))) }
    }

    pub fn connect(
        &self,
        (driver, endpoint): Link,
    ) -> impl Future<Output = Result<Arc<dyn Device>, Error>> + Send + use<> {
        self.run(async move { driver.connect(&endpoint).await })
    }

    /// Without asking anything: `Auth` if the password of the device is not known.
    pub async fn link(&self, device: &SavedDevice) -> Result<Link, Error> {
        if self.driver(&device.driver).is_none() {
            return Err(Error::Unsupported);
        }
        let passwords = self.passwords(device).await.ok().flatten().ok_or(Error::Auth)?;
        self.reach(device, passwords)
    }

    /// How to connect with these.
    pub fn reach(&self, device: &SavedDevice, passwords: Passwords) -> Result<Link, Error> {
        let driver = self.driver(&device.driver).ok_or(Error::Unsupported)?.clone();
        let mut endpoint = device.endpoint(passwords.device);
        if let Some(password) = passwords.account.filter(|_| self.by_account(device)) {
            endpoint.account = Some(Account {
                credentials: Credentials {
                    username: endpoint.cloud.take().unwrap_or_default(),
                    password,
                },
                country: device.cloud_country.clone(),
                camera: device.cloud_camera.clone(),
            });
        }
        Ok((driver, endpoint))
    }

    /// Whether it is reached, also or only, with an account.
    pub fn by_account(&self, device: &SavedDevice) -> bool {
        device.use_cloud && self.driver(&device.driver).is_some_and(|d| d.cloud_by_account())
    }

    /// All that the device needs, or `None` if any is not known.
    pub async fn passwords(&self, device: &SavedDevice) -> Result<Option<Passwords>, String> {
        let account = match self.by_account(device) {
            true => match self.account_password(device).await? {
                Some(password) => Some(password),
                None => return Ok(None),
            },
            false => None,
        };
        if account.is_some() && device.host.is_empty() {
            return Ok(Some(Passwords { device: String::new(), account }));
        }
        let own = self.password(&device.id).await?;
        Ok(own.map(|device| Passwords { device, account }))
    }

    /// Whether or not it is in use.
    pub async fn account_password(&self, device: &SavedDevice) -> Result<Option<String>, String> {
        let known = self.password(&account_key(&device.id)).await?;
        // At first, with no address, it was kept as that of the device.
        let old = device.host.is_empty() && device.cloud.as_ref() == Some(&device.username);
        if known.is_none() && old { self.password(&device.id).await } else { Ok(known) }
    }

    /// `None` if there is none, and an error if the vault does not tell.
    pub async fn password(&self, id: &str) -> Result<Option<String>, String> {
        let typed = self.typed().get(id).cloned();
        if typed.is_some() {
            return Ok(typed);
        }
        let id = id.to_owned();
        self.vault(move |v| v.get(&id)).await
    }

    /// Good for this session, also if the vault does not take it.
    pub async fn set_password(&self, id: &str, password: String) -> Result<(), String> {
        self.typed().insert(id.to_owned(), password.clone());
        let id = id.to_owned();
        self.vault(move |v| v.set(&id, &password)).await
    }

    /// Also that of its account.
    pub async fn forget_password(&self, id: &str) -> Result<(), String> {
        let both = [id.to_owned(), account_key(id)];
        for id in &both {
            self.typed().remove(id);
        }
        self.vault(move |v| both.iter().map(|id| v.delete(id)).fold(Ok(()), Result::and)).await
    }

    /// The system may ask the user to unlock the vault, which blocks.
    async fn vault<T: Send + 'static>(
        &self,
        action: impl FnOnce(&dyn Secrets) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let secrets = self.secrets.clone();
        let task = self.runtime.spawn_blocking(move || action(&*secrets));
        let result = task.await.unwrap_or_else(|e| Err(e.to_string()));
        result.inspect_err(|e| log::warn!("password vault: {e}"))
    }

    /// The values are always valid, so a poisoned lock is still usable.
    fn typed(&self) -> MutexGuard<'_, HashMap<String, String>> {
        self.typed.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Looks for devices on the local network, with every driver at once. Stops when
    /// dropped.
    pub fn search(&self) -> Search {
        let (sender, found) = tokio::sync::mpsc::unbounded_channel();
        let mut searches = JoinSet::new();
        for driver in &self.drivers {
            let (driver, sender) = (driver.clone(), sender.clone());
            let run = async move {
                // Nobody listens any more if the search was cancelled.
                let report = |found| drop(sender.send((driver.id(), found)));
                driver.discover(&report).await
            };
            searches.spawn_on(run, &self.runtime);
        }
        Search { found, searches }
    }
}

pub struct Search {
    found: tokio::sync::mpsc::UnboundedReceiver<(&'static str, Found)>,
    searches: JoinSet<Result<(), Error>>,
}

impl Search {
    /// The next device, with the id of its driver. `None` when the search is over.
    pub async fn next(&mut self) -> Option<(&'static str, Found)> {
        self.found.recv().await
    }

    /// Once it is over, what went wrong.
    pub async fn problems(mut self) -> Vec<Error> {
        let mut problems = vec![];
        while let Some(result) = self.searches.join_next().await {
            let result = result.unwrap_or_else(|e| Err(Error::Protocol(e.to_string())));
            problems.extend(result.err());
        }
        problems
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;

    use super::*;

    struct Fake;

    #[async_trait]
    impl Driver for Fake {
        fn id(&self) -> &'static str {
            "fake"
        }
        fn name(&self) -> &'static str {
            "Fake"
        }
        async fn connect(&self, _: &Endpoint) -> Result<Arc<dyn Device>, Error> {
            panic!("a bug in a driver");
        }
        async fn discover(&self, found: &(dyn Fn(Found) + Send + Sync)) -> Result<(), Error> {
            found(Found { name: "a".into(), host: "10.0.0.1".into(), port: None });
            Err(Error::Timeout("x"))
        }
    }

    /// One that takes nothing.
    struct Locked;

    impl Secrets for Locked {
        fn get(&self, _: &str) -> Result<Option<String>, String> {
            Err("locked".into())
        }
        fn set(&self, _: &str, _: &str) -> Result<(), String> {
            Err("locked".into())
        }
        fn delete(&self, _: &str) -> Result<(), String> {
            Err("locked".into())
        }
    }

    #[tokio::test]
    async fn works_without_a_vault() {
        let hub = Hub::new(Handle::current(), vec![Arc::new(Fake)], Arc::new(Locked));
        let device =
            SavedDevice { id: "1".into(), driver: "fake".into(), ..SavedDevice::default() };
        assert!(hub.password("1").await.is_err());
        assert!(matches!(hub.link(&device).await, Err(Error::Auth)));
        assert!(hub.set_password("1", "typed".into()).await.is_err());
        let link = hub.link(&device).await.unwrap();
        assert_eq!(link.1.credentials.password, "typed");
        assert!(matches!(hub.connect(link).await, Err(Error::Protocol(_))), "not a panic");
        assert!(hub.forget_password("1").await.is_err());
        assert!(matches!(hub.link(&device).await, Err(Error::Auth)), "forgotten");
        let other = SavedDevice { driver: "gone".into(), ..device };
        assert!(matches!(hub.link(&other).await, Err(Error::Unsupported)));
    }

    /// One whose cloud wants an account.
    struct Clouded;

    #[async_trait]
    impl Driver for Clouded {
        fn id(&self) -> &'static str {
            "clouded"
        }
        fn name(&self) -> &'static str {
            "Clouded"
        }
        fn cloud_by_account(&self) -> bool {
            true
        }
        async fn connect(&self, _: &Endpoint) -> Result<Arc<dyn Device>, Error> {
            Err(Error::Unsupported)
        }
    }

    struct Empty;

    impl Secrets for Empty {
        fn get(&self, _: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn set(&self, _: &str, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn delete(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn an_account_has_a_password_of_its_own() {
        let hub = Hub::new(Handle::current(), vec![Arc::new(Clouded)], Arc::new(Empty));
        let _ = hub.set_password("1", "camera".into()).await;
        let _ = hub.set_password(&account_key("1"), "account".into()).await;
        let device = SavedDevice {
            id: "1".into(),
            driver: "clouded".into(),
            host: "10.0.0.2".into(),
            username: "admin".into(),
            cloud: Some("me@example.com".into()),
            use_cloud: true,
            cloud_country: "BR".into(),
            cloud_camera: "Garage".into(),
            ..SavedDevice::default()
        };
        let (_, endpoint) = hub.link(&device).await.unwrap();
        assert_eq!(endpoint.credentials.password, "camera");
        assert_eq!((endpoint.credentials.username.as_str(), endpoint.cloud), ("admin", None));
        let account = endpoint.account.unwrap();
        assert_eq!(account.credentials.username, "me@example.com");
        assert_eq!(account.credentials.password, "account");
        assert_eq!((&*account.country, &*account.camera), ("BR", "Garage"));

        let near = SavedDevice { use_cloud: false, ..device.clone() };
        let (_, endpoint) = hub.link(&near).await.unwrap();
        assert!(endpoint.account.is_none() && endpoint.cloud.is_none());

        // Saved before the two were apart.
        let _ = hub.set_password("2", "old".into()).await;
        let old = SavedDevice {
            id: "2".into(),
            host: String::new(),
            username: "me@example.com".into(),
            ..device
        };
        let (_, endpoint) = hub.link(&old).await.unwrap();
        assert_eq!(endpoint.credentials.password, "");
        assert_eq!(endpoint.account.unwrap().credentials.password, "old");
    }

    #[tokio::test]
    async fn tells_what_it_finds_and_what_fails() {
        let hub = Hub::new(Handle::current(), vec![Arc::new(Fake)], Arc::new(Locked));
        let mut search = hub.search();
        assert_eq!(
            search.next().await.map(|(d, f)| (d, f.host)),
            Some(("fake", "10.0.0.1".into()))
        );
        assert!(search.next().await.is_none());
        assert_eq!(search.problems().await.len(), 1);
    }
}
