//! Finding a device on the Easy4IP cloud and opening a session with it through a relay
//! agent: the handshake of the maker's apps, on two sockets (`a` and `b`).
//!
//! ```text
//! a → main     /probe/p2psrv
//! a → main     /online/p2psrv/{SN}                    → US: the p2p server of the device
//! a → main     /online/relay                          → Address: a relay server
//! b → p2psrv   /probe/device/{SN}                     → the device is there
//! a → main     DHPOST /device/{SN}/p2p-channel        (answer read later)
//! b → relay    /relay/agent                           → Token, Agent
//! b → agent    DHPOST /relay/start/{Token}
//! a ← main     100 Trying, then 200                  (403: the device wants a password)
//! b → main     DHPOST /device/{SN}/relay-channel <agentAddr>
//! b ← agent    200                                   (the device joined the agent)
//! b ↔ agent    PTCP Sync / Sync                      → session ready on socket b
//! ```
//!
//! Every request of one handshake is numbered from one counter, whoever sends it: the
//! device ignores one whose number repeats an earlier request's.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::{Instant, timeout};

use crate::ptcp::{self, Head};
use crate::signal::{CSeq, Line, fresh};
use crate::{Error, Result};

/// A session ready to carry connections.
pub(crate) struct Met {
    /// The socket to speak PTCP on.
    pub socket: Arc<UdpSocket>,
    /// The agent that passes everything on to the device.
    pub agent: SocketAddr,
    /// The device's `lmid` in its Sync, to tell it back in ours.
    pub their_mid: u32,
}

/// Whether a serial number is one the cloud could know.
pub fn plausible(serial: &str) -> bool {
    !serial.is_empty() && serial.len() <= 64 && serial.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Asks the cloud at `host:port` for the device with this serial number, and opens a
/// session with it through a relay of that cloud.
pub(crate) async fn find(server: &str, serial: &str) -> Result<Met> {
    if !plausible(serial) {
        return Err(Error::Offline);
    }
    let main = resolve(server).await?;
    let mut cseq = CSeq(0);
    let (a, b) = (Line::open().await?, Line::open().await?);

    a.call(main, &mut cseq, "/probe/p2psrv", None).await?;
    // A device the cloud does not know, or that is not connected to it, is refused.
    let told = known(a.call(main, &mut cseq, &format!("/online/p2psrv/{serial}"), None).await)?;
    let p2p = address(&told.tag("US").ok_or(Error::NoAnswer)?)?;
    let told = a.call(main, &mut cseq, "/online/relay", None).await?;
    let relay = address(&told.tag("Address").ok_or(Error::NoAnswer)?)?;

    known(b.call(p2p, &mut cseq, &format!("/probe/device/{serial}"), None).await)?;
    let identify: Vec<String> = fresh::bytes(8).iter().map(|x| format!("{x:x}")).collect();
    let body = format!(
        "<body><Identify>{}</Identify><IpEncrpt>true</IpEncrpt><LocalAddr>127.0.0.1:{}</LocalAddr>\
         <version>5.0.0</version></body>",
        identify.join(" "),
        a.local_port().map_err(Error::Io)?
    );
    // Sent, with its answer read only after the agent is ready.
    let asked = cseq.next();
    a.send_numbered(main, asked, &format!("/device/{serial}/p2p-channel"), Some(&body)).await?;

    let told = b.call(relay, &mut cseq, "/relay/agent", None).await?;
    let token = told.tag("Token").ok_or(Error::NoAnswer)?;
    let agent = address(&told.tag("Agent").ok_or(Error::NoAnswer)?)?;
    b.call(
        agent,
        &mut cseq,
        &format!("/relay/start/{token}"),
        Some("<body><Client>:0</Client></body>"),
    )
    .await?;

    // Whether the device agreed to meet. It refuses those it does not know of a password.
    let told = a.read(&[main], asked, Duration::from_secs(10)).await?;
    if told.status == 403 {
        return Err(Error::Password);
    }
    if told.status >= 300 {
        return Err(Error::refused(told.status));
    }

    let asked = cseq.next();
    b.send_numbered(
        main,
        asked,
        &format!("/device/{serial}/relay-channel"),
        Some(&format!("<body><agentAddr>{agent}</agentAddr></body>")),
    )
    .await?;
    // The answer comes from the agent, at times from the main server.
    let told = b.read(&[agent, main], asked, Duration::from_secs(10)).await?;
    if told.status >= 300 {
        return Err(Error::refused(told.status));
    }

    // The session begins with a Sync, answered with one.
    let socket = b.socket();
    let sync = ptcp::encode(
        &Head { seq: 0, ack: 0, pid: ptcp::PID_SYNC, lmid: 0, rmid: 0 },
        &ptcp::SYNC_BODY,
    );
    let mut buf = [0u8; 4096];
    for _ in 0..5 {
        socket.send_to(&sync, agent).await.map_err(Error::Io)?;
        let until = Instant::now() + Duration::from_secs(1);
        while let Ok(got) =
            timeout(until.saturating_duration_since(Instant::now()), socket.recv_from(&mut buf))
                .await
        {
            let Ok((len, from)) = got else { continue };
            if from != agent {
                continue;
            }
            let Some((head, body)) = ptcp::decode(&buf[..len]) else { continue };
            if ptcp::parse(body) == ptcp::Body::Sync {
                return Ok(Met { socket, agent, their_mid: head.lmid });
            }
        }
    }
    Err(Error::NoWayThrough)
}

/// The answer about the device: one that refuses it means it is not on the cloud.
fn known(answer: Result<crate::signal::Reply>) -> Result<crate::signal::Reply> {
    answer.map_err(|e| match e {
        Error::Refused(_) => Error::Offline,
        other => other,
    })
}

/// An address as the servers write it.
fn address(at: &str) -> Result<SocketAddr> {
    at.trim().parse().map_err(|_| Error::NoAnswer)
}

async fn resolve(server: &str) -> Result<SocketAddr> {
    tokio::net::lookup_host(server)
        .await
        .map_err(|_| Error::NoAnswer)?
        .find(SocketAddr::is_ipv4)
        .ok_or(Error::NoAnswer)
}
