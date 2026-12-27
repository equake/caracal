//! The packets of a channel, as the device sends them.
//!
//! What every use of live video needs, whether it shows the pictures, keeps them or passes
//! them on: connecting, waiting and connecting again.

use std::ops::ControlFlow;
use std::time::Duration;

use nvr_device::{ChannelId, Device, Error, MediaPacket, Result, StreamKind};

use crate::Problem;
use crate::retry::{RETRY_MAX, Retry};

/// How often to look for a camera where there was none.
const RECHECK_EMPTY: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub enum Feed {
    Packet(MediaPacket),
    /// Whether what comes from here on comes by the maker's cloud. Not told until it does.
    ByCloud(bool),
    /// The connection was lost, or not made. After any gap, decoding can only start again
    /// at a key frame.
    Retrying(Problem),
    /// It will not work until someone does something about it, such as giving the right
    /// password or connecting the camera. The feed only goes on if the device can tell when
    /// that happens.
    Failed(Problem),
}

/// Follows a channel and connects again when needed, until `to` breaks, insisting cannot
/// help or the future is dropped.
pub async fn feed(
    device: &dyn Device,
    channel: ChannelId,
    stream: StreamKind,
    mut to: impl FnMut(Feed) -> ControlFlow<()> + Send,
) {
    let mut retry = Retry::new();
    let mut by_cloud = false;
    loop {
        retry.start();
        let reason = match receive(device, channel, stream, &mut by_cloud, &mut to).await {
            Ok(ControlFlow::Break(())) => return,
            Ok(ControlFlow::Continue(())) => Problem::Ended,
            Err(e) if e.is_final() => {
                let _ = to(Feed::Failed(Problem::from(&e)));
                return;
            }
            Err(e @ (Error::NoCamera | Error::CameraOffline)) => {
                if to(Feed::Failed(Problem::from(&e))).is_break() {
                    return;
                }
                let empty = matches!(e, Error::NoCamera);
                retry.wait_for(if empty { RECHECK_EMPTY } else { RETRY_MAX }).await;
                continue;
            }
            Err(e) => {
                log::warn!("channel {}: {e}", channel.0);
                Problem::from(&e)
            }
        };
        if to(Feed::Retrying(reason)).is_break() {
            return;
        }
        retry.wait().await;
    }
}

async fn receive(
    device: &dyn Device,
    channel: ChannelId,
    stream: StreamKind,
    by_cloud: &mut bool,
    to: &mut (impl FnMut(Feed) -> ControlFlow<()> + Send),
) -> Result<ControlFlow<()>> {
    let mut media = device.live().ok_or(Error::Unsupported)?.open(channel, stream).await?;
    while let Some(packet) = media.next().await? {
        if media.by_cloud() != *by_cloud {
            *by_cloud = media.by_cloud();
            if to(Feed::ByCloud(*by_cloud)).is_break() {
                return Ok(ControlFlow::Break(()));
            }
        }
        if to(Feed::Packet(packet)).is_break() {
            return Ok(ControlFlow::Break(()));
        }
    }
    Ok(ControlFlow::Continue(()))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use nvr_device::{AudioCodec, AudioPacket, DeviceInfo, Live, MediaStream};

    use super::*;

    /// Answers each connection with the next of these: so many packets, or an error.
    struct Fake(DeviceInfo, Mutex<VecDeque<Result<u8>>>);
    struct Few(u8);

    impl Device for Fake {
        fn info(&self) -> &DeviceInfo {
            &self.0
        }
        fn live(&self) -> Option<&dyn Live> {
            Some(self)
        }
    }

    #[async_trait]
    impl Live for Fake {
        async fn open(&self, _: ChannelId, _: StreamKind) -> Result<Box<dyn MediaStream>> {
            let answer = self.1.lock().unwrap().pop_front().unwrap_or(Err(Error::Auth));
            Ok(Box::new(Few(answer?)))
        }
    }

    #[async_trait]
    impl MediaStream for Few {
        async fn next(&mut self) -> Result<Option<MediaPacket>> {
            if self.0 == 0 {
                return Ok(None);
            }
            self.0 -= 1;
            let data = vec![0; 4].into();
            let codec = AudioCodec::PcmAlaw;
            Ok(Some(MediaPacket::Audio(AudioPacket { codec, sample_rate: 8000, data })))
        }
        /// Until there are few left.
        fn by_cloud(&self) -> bool {
            self.0 >= 100
        }
    }

    async fn followed(answers: Vec<Result<u8>>, most: usize) -> Vec<String> {
        let info =
            DeviceInfo { model: String::new(), channels: vec![], cloud_id: None, cloud_via: None };
        let fake = Fake(info, Mutex::new(answers.into()));
        let mut all = vec![];
        feed(&fake, ChannelId(0), StreamKind::Main, |fed| {
            all.push(match fed {
                Feed::Packet(_) => "packet".into(),
                Feed::ByCloud(by) => format!("cloud {by}"),
                Feed::Retrying(p) => format!("retrying {p:?}"),
                Feed::Failed(p) => format!("failed {p:?}"),
            });
            if all.len() == most { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        })
        .await;
        all
    }

    #[tokio::test]
    async fn tells_when_it_comes_by_the_cloud() {
        let all = followed(vec![Ok(102)], 6).await;
        assert_eq!(all, ["cloud true", "packet", "packet", "cloud false", "packet", "packet"]);
    }

    #[tokio::test(start_paused = true)]
    async fn connects_again_until_it_is_useless() {
        let answers = vec![Ok(2), Err(Error::NoCamera), Ok(1), Err(Error::Timeout("x"))];
        let all = followed(answers, usize::MAX).await;
        assert_eq!(
            all,
            [
                "packet",
                "packet",
                "retrying Ended",
                "failed NoCamera",
                "packet",
                "retrying Ended",
                "retrying Timeout",
                "failed Auth"
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stops_when_told() {
        assert_eq!(followed(vec![Ok(9)], 3).await.len(), 3);
        assert_eq!(followed(vec![Ok(0), Ok(9)], 1).await, ["retrying Ended"]);
    }
}
