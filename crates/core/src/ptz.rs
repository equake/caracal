use std::sync::Arc;
use std::time::Duration;

use nvr_device::{ChannelId, Device, Error, Move, PtzAction, PtzSession, Result};
use tokio::runtime::Handle;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::{Instant, timeout_at};

/// The device drops a silent connection after some time; better to leave first.
const IDLE: Duration = Duration::from_secs(10);
/// In case whoever started a movement never stops it.
const MAX_MOVE: Duration = Duration::from_secs(30);
/// A movement that is not stopped goes on, so that is worth insisting.
const STOP_ATTEMPTS: u32 = 5;
const RETRY: Duration = Duration::from_millis(300);

/// Moves one camera. Dropping it stops any movement.
pub struct Mover(UnboundedSender<PtzAction>);

impl Mover {
    /// Connects when first used. `failed` runs on a worker thread.
    pub fn new(
        rt: &Handle,
        device: Arc<dyn Device>,
        channel: ChannelId,
        failed: impl Fn(Error) + Send + 'static,
    ) -> Self {
        let (sender, receiver) = unbounded_channel();
        rt.spawn(run(device, channel, receiver, failed));
        Self(sender)
    }

    /// Goes on until `stop`, or another movement.
    pub fn start(&self, to: Move, speed: u8) {
        let _ = self.0.send(PtzAction::Start(to, speed));
    }

    pub fn stop(&self, from: Move) {
        let _ = self.0.send(PtzAction::Stop(from));
    }

    pub fn go_to(&self, preset: u8) {
        let _ = self.0.send(PtzAction::GoTo(preset));
    }
}

async fn run(
    device: Arc<dyn Device>,
    channel: ChannelId,
    mut actions: UnboundedReceiver<PtzAction>,
    failed: impl Fn(Error),
) {
    let mut session = None;
    let mut moving: Option<Move> = None;
    loop {
        let deadline = Instant::now() + if moving.is_some() { MAX_MOVE } else { IDLE };
        let action = match timeout_at(deadline, actions.recv()).await {
            Ok(Some(action)) => Some(action),
            // Nobody will stop it any more.
            Ok(None) => {
                if let Some(from) = moving {
                    let stop = PtzAction::Stop(from);
                    if let Err(e) = act(&*device, channel, &mut session, stop).await {
                        failed(e);
                    }
                }
                return;
            }
            Err(_) => {
                if moving.is_none() {
                    session = None;
                }
                None
            }
        };
        // One movement at a time.
        let stop = match action {
            Some(PtzAction::Stop(from)) if moving == Some(from) => moving.take(),
            Some(PtzAction::Stop(_)) => None,
            _ => moving.take(),
        };
        let stop = stop.map(PtzAction::Stop);
        let next = action.filter(|a| !matches!(a, PtzAction::Stop(_)));
        for action in stop.into_iter().chain(next) {
            match act(&*device, channel, &mut session, action).await {
                Ok(()) => {
                    if let PtzAction::Start(to, _) = action {
                        moving = Some(to);
                    }
                }
                Err(e) => {
                    failed(e);
                    break;
                }
            }
        }
    }
}

async fn act(
    device: &dyn Device,
    channel: ChannelId,
    session: &mut Option<Box<dyn PtzSession>>,
    action: PtzAction,
) -> Result<()> {
    // The first one may be the fault of a connection that has been idle.
    let attempts = if matches!(action, PtzAction::Stop(_)) { STOP_ATTEMPTS } else { 2 };
    let mut attempt = 1;
    loop {
        let result = async {
            if session.is_none() {
                *session = Some(device.ptz().ok_or(Error::Unsupported)?.open(channel).await?);
            }
            session.as_mut().ok_or(Error::Unsupported)?.act(action).await
        };
        match result.await {
            Ok(()) => return Ok(()),
            Err(e) => {
                *session = None;
                if attempt == attempts || matches!(e, Error::Auth | Error::Unsupported) {
                    return Err(e);
                }
                log::debug!("ptz: {e}, trying again");
            }
        }
        attempt += 1;
        tokio::time::sleep(RETRY).await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use nvr_device::{DeviceInfo, Ptz};

    use super::*;

    /// Fails as many times as told, and remembers what got through.
    #[derive(Clone)]
    struct Fake(Arc<Inner>);

    struct Inner {
        info: DeviceInfo,
        failures: Mutex<u32>,
        log: Mutex<Vec<PtzAction>>,
    }

    impl Fake {
        fn new(failures: u32) -> Self {
            let info = DeviceInfo { model: String::new(), channels: vec![] };
            let (failures, log) = (Mutex::new(failures), Mutex::default());
            Self(Arc::new(Inner { info, failures, log }))
        }

        fn log(&self) -> Vec<PtzAction> {
            self.0.log.lock().unwrap().clone()
        }

        fn mover(&self) -> (Mover, UnboundedReceiver<Error>) {
            let (sender, errors) = unbounded_channel();
            let failed = move |e| drop(sender.send(e));
            (Mover::new(&Handle::current(), Arc::new(self.clone()), ChannelId(0), failed), errors)
        }
    }

    impl Device for Fake {
        fn info(&self) -> &DeviceInfo {
            &self.0.info
        }
        fn ptz(&self) -> Option<&dyn Ptz> {
            Some(self)
        }
    }

    #[async_trait]
    impl Ptz for Fake {
        async fn open(&self, _: ChannelId) -> Result<Box<dyn PtzSession>> {
            Ok(Box::new(self.clone()))
        }
    }

    #[async_trait]
    impl PtzSession for Fake {
        async fn act(&mut self, action: PtzAction) -> Result<()> {
            let mut failures = self.0.failures.lock().unwrap();
            if *failures > 0 {
                *failures -= 1;
                return Err(Error::Timeout("test"));
            }
            self.0.log.lock().unwrap().push(action);
            Ok(())
        }
    }

    use Move::{Left, Up};
    use PtzAction::{GoTo, Start, Stop};

    async fn settle() {
        tokio::time::sleep(Duration::from_secs(3)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn every_movement_is_stopped() {
        let fake = Fake::new(0);
        let (mover, _errors) = fake.mover();
        mover.start(Up, 4);
        mover.start(Left, 4);
        // Late: that one was stopped already.
        mover.stop(Up);
        mover.go_to(2);
        mover.start(Up, 1);
        settle().await;
        let mut expected =
            vec![Start(Up, 4), Stop(Up), Start(Left, 4), Stop(Left), GoTo(2), Start(Up, 1)];
        assert_eq!(fake.log(), expected);
        drop(mover);
        settle().await;
        expected.push(Stop(Up));
        assert_eq!(fake.log(), expected);

        // Forgotten.
        let (mover, _errors) = fake.mover();
        mover.start(Left, 4);
        tokio::time::sleep(MAX_MOVE * 2).await;
        expected.extend([Start(Left, 4), Stop(Left)]);
        assert_eq!(fake.log(), expected);
        drop(mover);
        settle().await;
        assert_eq!(fake.log(), expected);
    }

    #[tokio::test(start_paused = true)]
    async fn insists_on_stopping() {
        let fake = Fake::new(0);
        let (mover, mut errors) = fake.mover();
        mover.start(Up, 4);
        settle().await;
        *fake.0.failures.lock().unwrap() = STOP_ATTEMPTS - 1;
        mover.stop(Up);
        settle().await;
        assert_eq!(fake.log(), [Start(Up, 4), Stop(Up)]);
        assert!(errors.try_recv().is_err());

        *fake.0.failures.lock().unwrap() = 2;
        mover.start(Up, 4);
        settle().await;
        assert!(errors.try_recv().is_ok());
        assert_eq!(fake.log().len(), 2);
    }
}
