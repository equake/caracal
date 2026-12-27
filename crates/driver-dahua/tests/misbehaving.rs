//! Devices that answer badly, or not at all.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use nvr_dahua::cgi::Cgi;
use nvr_dahua::{Credentials, Error, events, http::HttpClient, rtsp};
use nvr_device::Driver;
use nvr_driver_dahua::DahuaDriver;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::timeout;

fn login() -> Credentials {
    Credentials { username: "admin".into(), password: "wrong".into() }
}

/// Gives the same answer to every request, and counts those that had a login. `CSEQ` becomes
/// that of the request.
async fn device(answer: impl Into<Vec<u8>>) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (answer, logins) = (answer.into(), Arc::new(AtomicUsize::new(0)));
    let counted = logins.clone();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            let (answer, logins) = (answer.clone(), counted.clone());
            tokio::spawn(async move {
                let mut buf = vec![0; 16 * 1024];
                while let Ok(n @ 1..) = tcp.read(&mut buf).await {
                    let asked = String::from_utf8_lossy(&buf[..n]).into_owned();
                    if asked.contains("\r\nAuthorization: ") {
                        logins.fetch_add(1, Ordering::Relaxed);
                    }
                    let cseq = asked.lines().find(|l| l.starts_with("CSeq")).unwrap_or_default();
                    let answer = match std::str::from_utf8(&answer) {
                        Ok(text) => text.replace("CSEQ", cseq).into_bytes(),
                        Err(_) => answer.clone(),
                    };
                    let _ = tcp.write_all(&answer).await;
                }
            });
        }
    });
    (port, logins)
}

#[tokio::test]
async fn a_wrong_password_is_sent_once() {
    let challenge = "WWW-Authenticate: Digest realm=\"r\", qop=\"auth\", nonce=\"n\"\r\n";
    let refusal = format!("HTTP/1.1 401 Unauthorized\r\n{challenge}Content-Length: 0\r\n\r\n");
    let (port, logins) = device(refusal).await;
    let endpoint = nvr_device::Endpoint {
        host: "127.0.0.1".into(),
        port: Some(port),
        credentials: nvr_device::Credentials { username: "admin".into(), password: "wrong".into() },
        cloud: None,
        cloud_via: None,
        account: None,
    };
    let result = DahuaDriver::new().connect(&endpoint).await;
    assert!(matches!(result, Err(nvr_device::Error::Auth)));
    assert_eq!(logins.load(Ordering::Relaxed), 1);

    let (port, logins) =
        device(format!("RTSP/1.0 401 Unauthorized\r\nCSEQ\r\n{challenge}\r\n")).await;
    let result = rtsp::connect("127.0.0.1", port, "/cam", login()).await;
    assert!(matches!(result, Err(nvr_rtsp::Error::Auth)));
    assert_eq!(logins.load(Ordering::Relaxed), 1);
}

/// With a cloud to go to: the number is one no cloud is asked for.
fn with_cloud(port: u16) -> nvr_device::Endpoint {
    nvr_device::Endpoint {
        host: "127.0.0.1".into(),
        port: Some(port),
        credentials: nvr_device::Credentials { username: "admin".into(), password: "wrong".into() },
        cloud: Some("no-such-number".into()),
        cloud_via: None,
        account: None,
    }
}

#[tokio::test]
async fn a_refused_login_does_not_go_to_the_cloud() {
    let challenge = "WWW-Authenticate: Digest realm=\"r\", qop=\"auth\", nonce=\"n\"\r\n";
    let refusal = format!("HTTP/1.1 401 Unauthorized\r\n{challenge}Content-Length: 0\r\n\r\n");
    let (port, logins) = device(refusal).await;
    let result = DahuaDriver::new().connect(&with_cloud(port)).await;
    assert!(matches!(result, Err(nvr_device::Error::Auth)));
    assert_eq!(logins.load(Ordering::Relaxed), 1);
}

/// Slower than it takes to tell that nothing is at an address.
#[tokio::test]
async fn a_slow_device_is_still_on_the_local_network() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            tokio::spawn(async move {
                let Ok(1..) = tcp.read(&mut [0; 4096]).await else { return };
                tokio::time::sleep(Duration::from_millis(3500)).await;
                let answer = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
                let _ = tcp.write_all(answer).await;
            });
        }
    });
    // What it answered is told, and not that it is not on the cloud.
    let result = DahuaDriver::new().connect(&with_cloud(port)).await;
    assert!(matches!(result, Err(nvr_device::Error::Unsupported)), "{:?}", result.err());
    // Where nothing answers, the cloud is what is left.
    let mut away = with_cloud(port);
    away.host = String::new();
    let result = DahuaDriver::new().connect(&away).await;
    assert!(matches!(result, Err(nvr_device::Error::NotInCloud)));
}

/// Otherwise nobody would learn that a camera was not told to stop.
#[tokio::test]
async fn silence_is_not_waited_for_ever() {
    let (port, _) = device("").await;
    let cgi = Cgi::new("127.0.0.1", port, login());
    let long = Duration::from_secs(25);
    let (stop, events) =
        tokio::join!(timeout(long, cgi.ptz_stop(1, "Up")), timeout(long, events::open(&cgi)));
    assert!(matches!(stop.unwrap(), Err(Error::Timeout(_))));
    assert!(matches!(events.unwrap(), Err(Error::Timeout(_))));
}

#[tokio::test]
async fn refuses_impossible_chunks() {
    for size in ["ffffffffffffffff", "fffffffffffffffe", "7fffffff"] {
        let answer = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n{size}\r\nbbbb\r\n"
        );
        let (port, _) = device(answer).await;
        let result = HttpClient::new("127.0.0.1", port, login()).get("/").await;
        assert!(matches!(result, Err(Error::Protocol(_))), "{size}");
    }
}

fn chunked(data: &[u8], chunk_size: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for chunk in data.chunks(chunk_size.max(1)) {
        out.extend(format!("{:x}\r\n", chunk.len()).bytes());
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

#[tokio::test]
async fn events_work_through_chunked_transfer_encoding() {
    let multipart = b"--b\r\nContent-Type: text/plain\r\n\r\n\
Events[0].EventBaseInfo.Code=VideoMotion\r\n\
Events[0].EventBaseInfo.Action=Start\r\n\
Events[0].Channel=0\r\n\
--b\r\nContent-Type: image/jpeg\r\nContent-Length: 4\r\n\r\n\xff\xd8\xff\xd9\r\n\
--b--\r\n";
    let mut answer = b"HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=b\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    answer.extend(chunked(multipart, 13));
    let (port, _) = device(answer).await;
    let mut events = events::open(&Cgi::new("127.0.0.1", port, login())).await.unwrap();
    let event = events.next_event().await.unwrap().unwrap();
    assert_eq!(
        (event.code.as_str(), event.channel, event.action),
        ("VideoMotion", Some(0), nvr_dahua::events::EventAction::Start)
    );
    assert!(events.next_event().await.unwrap().is_none());
}

#[tokio::test]
async fn large_pictures_do_not_stop_the_events() {
    const SIZE: usize = 5_000_000;
    for length in [format!("Content-Length: {SIZE}\r\n"), String::new()] {
        let mut answer =
            b"HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=b\r\n\r\n"
                .to_vec();
        answer.extend(format!("--b\r\nContent-Type: image/jpeg\r\n{length}\r\n").bytes());
        answer.resize(answer.len() + SIZE, 0xAA);
        answer.extend(b"\r\n--b\r\nContent-Type: text/plain\r\n\r\n");
        answer.extend(b"Events[0].EventBaseInfo.Code=VideoMotion\r\n--b--\r\n");
        let (port, _) = device(answer).await;
        let mut events = events::open(&Cgi::new("127.0.0.1", port, login())).await.unwrap();
        assert_eq!(events.next_event().await.unwrap().unwrap().code, "VideoMotion");
        assert!(events.next_event().await.unwrap().is_none());
    }
}
