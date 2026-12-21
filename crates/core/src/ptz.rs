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

/// How long each direction lasts when they take turns. Found to work on a real camera.
const TURN: Duration = Duration::from_millis(200);

enum Order {
    Start { to: Move, speed: u8, turns: bool },
    Stop(Move),
    GoTo(u8),
}

/// Moves one camera. Dropping it stops any movement.
pub struct Mover(UnboundedSender<Order>);

impl Mover {
    /// Connects when first used. `failed` runs on a worker thread.
    pub fn new(
        rt: &Handle,
        device: Arc<dyn Device>,
        channel: ChannelId,
        failed: impl Fn(Error) + Send + 'static,
    ) -> Self {
        let (sender, orders) = unbounded_channel();
        let mut worker = Worker { device, channel, session: None, moving: None };
        rt.spawn(async move { worker.run(orders, failed).await });
        Self(sender)
    }

    /// Goes on until `stop`, or another movement. With `turns`, a diagonal is made of
    /// its two directions, one at a time.
    pub fn start(&self, to: Move, speed: u8, turns: bool) {
        let _ = self.0.send(Order::Start { to, speed, turns });
    }

    pub fn stop(&self, from: Move) {
        let _ = self.0.send(Order::Stop(from));
    }

    pub fn go_to(&self, preset: u8) {
        let _ = self.0.send(Order::GoTo(preset));
    }
}

fn directions(diagonal: Move) -> Option<(Move, Move)> {
    match diagonal {
        Move::LeftUp => Some((Move::Left, Move::Up)),
        Move::LeftDown => Some((Move::Left, Move::Down)),
        Move::RightUp => Some((Move::Right, Move::Up)),
        Move::RightDown => Some((Move::Right, Move::Down)),
        _ => None,
    }
}

struct Moving {
    asked: Move,
    now: Move,
    /// The other direction, when they take turns.
    next: Option<Move>,
    speed: u8,
    turn: Instant,
    until: Instant,
}

struct Worker {
    device: Arc<dyn Device>,
    channel: ChannelId,
    session: Option<Box<dyn PtzSession>>,
    moving: Option<Moving>,
}

impl Worker {
    async fn run(&mut self, mut orders: UnboundedReceiver<Order>, failed: impl Fn(Error)) {
        loop {
            let deadline = match &self.moving {
                Some(m) if m.next.is_some() => m.turn.min(m.until),
                Some(m) => m.until,
                None => Instant::now() + IDLE,
            };
            let result = match timeout_at(deadline, orders.recv()).await {
                Ok(Some(order)) => self.obey(order).await,
                // Nobody will stop it any more.
                Ok(None) => {
                    if let Err(e) = self.stop().await {
                        failed(e);
                    }
                    return;
                }
                Err(_) if self.moving.is_none() => {
                    self.session = None;
                    Ok(())
                }
                Err(_) => self.take_turn().await,
            };
            if let Err(e) = result {
                failed(e);
            }
        }
    }

    async fn obey(&mut self, order: Order) -> Result<()> {
        match order {
            Order::Start { to, speed, turns } => {
                // One movement at a time.
                self.stop().await?;
                let (now, next) = match directions(to).filter(|_| turns) {
                    Some((first, second)) => (first, Some(second)),
                    None => (to, None),
                };
                self.act(PtzAction::Start(now, speed)).await?;
                let start = Instant::now();
                let (turn, until) = (start + TURN, start + MAX_MOVE);
                self.moving = Some(Moving { asked: to, now, next, speed, turn, until });
                Ok(())
            }
            Order::Stop(from) if self.moving.as_ref().is_some_and(|m| m.asked == from) => {
                self.stop().await
            }
            Order::Stop(_) => Ok(()),
            Order::GoTo(preset) => {
                self.stop().await?;
                self.act(PtzAction::GoTo(preset)).await
            }
        }
    }

    async fn stop(&mut self) -> Result<()> {
        let Some(moving) = self.moving.take() else { return Ok(()) };
        self.act(PtzAction::Stop(moving.now)).await?;
        match moving.next {
            Some(next) => self.act(PtzAction::Stop(next)).await,
            None => Ok(()),
        }
    }

    /// Goes on in the other direction, or stops if it is taking too long.
    async fn take_turn(&mut self) -> Result<()> {
        let turn = self.moving.as_ref().filter(|m| Instant::now() < m.until);
        let Some((next, speed)) = turn.and_then(|m| Some((m.next?, m.speed))) else {
            return self.stop().await;
        };
        if let Err(e) = self.act(PtzAction::Start(next, speed)).await {
            self.stop().await?;
            return Err(e);
        }
        if let Some(m) = &mut self.moving {
            m.next = Some(std::mem::replace(&mut m.now, next));
            m.turn = Instant::now() + TURN;
        }
        Ok(())
    }

    async fn act(&mut self, action: PtzAction) -> Result<()> {
        // The first one may be the fault of a connection that has been idle.
        let attempts = if matches!(action, PtzAction::Stop(_)) { STOP_ATTEMPTS } else { 2 };
        let mut attempt = 1;
        loop {
            let result = async {
                if self.session.is_none() {
                    let ptz = self.device.ptz().ok_or(Error::Unsupported)?;
                    self.session = Some(ptz.open(self.channel).await?);
                }
                self.session.as_mut().ok_or(Error::Unsupported)?.act(action).await
            };
            match result.await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    self.session = None;
                    if attempt == attempts || e.is_final() {
                        return Err(e);
                    }
                    log::debug!("ptz: {e}, trying again");
                }
            }
            attempt += 1;
            tokio::time::sleep(RETRY).await;
        }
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
            let info = DeviceInfo {
                model: String::new(),
                channels: vec![],
                cloud_id: None,
                cloud_via: None,
            };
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
        mover.start(Up, 4, false);
        mover.start(Left, 4, false);
        // Late: that one was stopped already.
        mover.stop(Up);
        mover.go_to(2);
        mover.start(Up, 1, false);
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
        mover.start(Left, 4, false);
        tokio::time::sleep(MAX_MOVE * 2).await;
        expected.extend([Start(Left, 4), Stop(Left)]);
        assert_eq!(fake.log(), expected);
        drop(mover);
        settle().await;
        assert_eq!(fake.log(), expected);
    }

    #[tokio::test(start_paused = true)]
    async fn directions_take_turns() {
        let fake = Fake::new(0);
        let (mover, _errors) = fake.mover();
        mover.start(Move::LeftUp, 4, true);
        tokio::time::sleep(TURN * 5 / 2).await;
        mover.stop(Move::LeftUp);
        settle().await;
        let mut expected = vec![Start(Left, 4), Start(Up, 4), Start(Left, 4), Stop(Left), Stop(Up)];
        assert_eq!(fake.log(), expected);
        // It has nothing to do with those that go straight.
        mover.start(Up, 4, true);
        settle().await;
        mover.start(Move::LeftUp, 4, false);
        settle().await;
        expected.extend([Start(Up, 4), Stop(Up), Start(Move::LeftUp, 4)]);
        assert_eq!(fake.log(), expected);
    }

    #[tokio::test(start_paused = true)]
    async fn insists_on_stopping() {
        let fake = Fake::new(0);
        let (mover, mut errors) = fake.mover();
        mover.start(Up, 4, false);
        settle().await;
        *fake.0.failures.lock().unwrap() = STOP_ATTEMPTS - 1;
        mover.stop(Up);
        settle().await;
        assert_eq!(fake.log(), [Start(Up, 4), Stop(Up)]);
        assert!(errors.try_recv().is_err());

        *fake.0.failures.lock().unwrap() = 2;
        mover.start(Up, 4, false);
        settle().await;
        assert!(errors.try_recv().is_ok());
        assert_eq!(fake.log().len(), 2);
    }
}
