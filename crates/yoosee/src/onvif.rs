//! ONVIF `GetDeviceInformation` on port 5000, used to read the model and firmware.
//!
//! The firmware tested answered without authentication. Nothing here changes the
//! camera.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::{Error, Result};

const WAIT: Duration = Duration::from_secs(5);
const MAX_ANSWER: usize = 64 * 1024;

const BODY: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope">
 <s:Body xmlns:tds="http://www.onvif.org/ver10/device/wsdl">
  <tds:GetDeviceInformation/>
 </s:Body>
</s:Envelope>"#;

/// What the camera tells about itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    pub manufacturer: String,
    pub model: String,
    pub firmware: String,
}

/// Reads the identity of the camera at `host` through its ONVIF service.
pub async fn identity(host: &str, port: u16) -> Result<Identity> {
    let mut tcp = timeout(WAIT, TcpStream::connect((host, port)))
        .await
        .map_err(|_| Error::Timeout("connecting to ONVIF"))??;
    tcp.set_nodelay(true)?;
    let request = format!(
        "POST /onvif/device_service HTTP/1.1\r\n\
         Host: {host}:{port}\r\n\
         Content-Type: application/soap+xml; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{BODY}",
        BODY.len()
    );
    timeout(WAIT, exchange(&mut tcp, &request))
        .await
        .map_err(|_| Error::Timeout("ONVIF answer"))?
        .and_then(parse_response)
}

async fn exchange(tcp: &mut TcpStream, request: &str) -> Result<(u16, Vec<u8>)> {
    tcp.write_all(request.as_bytes()).await?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > MAX_ANSWER {
            return Err(Error::Protocol("ONVIF answer too large".into()));
        }
        let n = tcp.read(&mut chunk).await?;
        if n == 0 {
            return Err(Error::Protocol("ONVIF answer ended before its headers".into()));
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| Error::Protocol("malformed ONVIF status line".into()))?;
    let length = head.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.trim().eq_ignore_ascii_case("content-length") {
            value.trim().parse::<usize>().ok()
        } else {
            None
        }
    });
    let body = match length {
        Some(length) if length > MAX_ANSWER => {
            return Err(Error::Protocol("ONVIF answer too large".into()));
        }
        Some(length) => {
            while buf.len() < head_end + length {
                let n = tcp.read(&mut chunk).await?;
                if n == 0 {
                    return Err(Error::Protocol("ONVIF answer ended early".into()));
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            buf[head_end..head_end + length].to_vec()
        }
        None => {
            // Without a length, take what follows the headers until the device closes.
            loop {
                if buf.len() > MAX_ANSWER {
                    return Err(Error::Protocol("ONVIF answer too large".into()));
                }
                let n = tcp.read(&mut chunk).await?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            buf[head_end..].to_vec()
        }
    };
    Ok((status, body))
}

fn parse_response((status, body): (u16, Vec<u8>)) -> Result<Identity> {
    let text = String::from_utf8_lossy(&body);
    if status != 200 {
        return Err(Error::Status { code: status, body: text.chars().take(256).collect() });
    }
    let manufacturer = tag_text(&text, "Manufacturer").unwrap_or_default();
    let model = tag_text(&text, "Model").unwrap_or_default();
    let firmware = tag_text(&text, "FirmwareVersion").unwrap_or_default();
    if manufacturer.is_empty() && model.is_empty() && firmware.is_empty() {
        return Err(Error::Protocol("ONVIF answer without device information".into()));
    }
    Ok(Identity { manufacturer, model, firmware })
}

/// The text of the first element with this local name, with any namespace prefix.
fn tag_text(xml: &str, name: &str) -> Option<String> {
    let mut index = 0;
    while let Some(offset) = xml[index..].find('<') {
        let start = index + offset;
        let rest = &xml[start + 1..];
        let Some(close) = rest.find('>') else { break };
        let raw = &rest[..close];
        index = start + 1 + close + 1;
        if raw.starts_with('/') || raw.starts_with('?') || raw.starts_with('!') {
            continue;
        }
        let tag_name = raw.split_whitespace().next().unwrap_or_default();
        let local = tag_name.rsplit(':').next().unwrap_or(tag_name);
        if local != name {
            continue;
        }
        if raw.trim_end().ends_with('/') {
            return None;
        }
        let content_start = start + 1 + close + 1;
        let content_end = xml[content_start..].find('<')? + content_start;
        return Some(unescape(xml[content_start..content_end].trim()));
    }
    None
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    const ANSWER: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:tds="http://www.onvif.org/ver10/device/wsdl">
 <s:Body>
  <tds:GetDeviceInformationResponse>
   <tds:Manufacturer>Technology</tds:Manufacturer>
   <tds:Model>IPC</tds:Model>
   <tds:FirmwareVersion>32.01.37</tds:FirmwareVersion>
   <tds:SerialNumber>0000000000</tds:SerialNumber>
   <tds:HardwareId>Ver 2.1</tds:HardwareId>
  </tds:GetDeviceInformationResponse>
 </s:Body>
</s:Envelope>"#;

    #[test]
    fn reads_namespaced_fields_without_mistaking_other_tags() {
        let identity = parse_response((200, ANSWER.as_bytes().to_vec())).unwrap();
        assert_eq!(
            identity,
            Identity {
                manufacturer: "Technology".into(),
                model: "IPC".into(),
                firmware: "32.01.37".into(),
            }
        );
    }

    #[test]
    fn unescapes_entities_and_ignores_self_closing_tags() {
        let xml = "<tds:Model/><tds:Manufacturer>A &amp; B &lt;c&gt;</tds:Manufacturer>\
                   <tds:FirmwareVersion>1</tds:FirmwareVersion>";
        assert_eq!(
            parse_response((200, xml.as_bytes().to_vec())).unwrap().manufacturer,
            "A & B <c>"
        );
        assert_eq!(tag_text(xml, "Model"), None);
    }

    #[test]
    fn rejects_refusals_and_answers_without_information() {
        assert!(matches!(
            parse_response((401, b"unauthorized".to_vec())),
            Err(Error::Status { code: 401, .. })
        ));
        assert!(matches!(
            parse_response((200, b"<Envelope><Body/></Envelope>".to_vec())),
            Err(Error::Protocol(_))
        ));
    }

    #[tokio::test]
    async fn asks_for_the_device_information_over_http() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 2048];
            loop {
                let n = tcp.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..n]);
                if request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let text = String::from_utf8_lossy(&request).into_owned();
                    let length = text
                        .lines()
                        .find_map(|l| l.strip_prefix("Content-Length: "))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    let head_end = request.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                    if request.len() >= head_end + length {
                        break;
                    }
                }
            }
            let text = String::from_utf8_lossy(&request);
            assert!(text.starts_with("POST /onvif/device_service HTTP/1.1"));
            assert!(text.contains("GetDeviceInformation"));
            let answer = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/soap+xml\r\nContent-Length: {}\r\n\r\n{ANSWER}",
                ANSWER.len()
            );
            tcp.write_all(answer.as_bytes()).await.unwrap();
        });
        let identity = identity("127.0.0.1", port).await.unwrap();
        assert_eq!(identity.model, "IPC");
        assert_eq!(identity.firmware, "32.01.37");
        server.await.unwrap();
    }
}
