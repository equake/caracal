//! One HTTP POST for each connection, which is all that SOAP needs here.

use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::{Error, Result};

const CONNECT: Duration = Duration::from_secs(4);
const ANSWER: Duration = Duration::from_secs(8);
const MAX_HEAD: usize = 32 * 1024;
const MAX_BODY: usize = 512 * 1024;

pub struct Answer {
    pub status: u16,
    /// What login it wants, if it refused for the lack of one.
    pub challenges: Vec<String>,
    pub body: Vec<u8>,
}

pub async fn post(
    host: &str,
    port: u16,
    path: &str,
    login: Option<&str>,
    body: &str,
) -> Result<Answer> {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let mut tcp = timeout(CONNECT, TcpStream::connect((bare, port)))
        .await
        .map_err(|_| Error::Timeout("connecting to ONVIF"))??;
    let shown = if bare.contains(':') { format!("[{bare}]") } else { bare.to_owned() };
    let login = login.map(|l| format!("Authorization: {l}\r\n")).unwrap_or_default();
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {shown}:{port}\r\n\
         Content-Type: application/soap+xml; charset=utf-8\r\n\
         Content-Length: {}\r\n{login}Connection: close\r\n\r\n{body}",
        body.len()
    );
    let exchange = async {
        tcp.write_all(request.as_bytes()).await?;
        read(&mut tcp).await
    };
    timeout(ANSWER, exchange).await.map_err(|_| Error::Timeout("waiting for ONVIF"))?
}

async fn read(from: &mut (impl AsyncRead + Unpin)) -> Result<Answer> {
    let mut input = Input { from, buf: vec![] };
    loop {
        let head = input.head().await?;
        let mut lines = head.lines();
        let status = lines
            .next()
            .filter(|l| l.starts_with("HTTP/"))
            .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
            .ok_or(Error::Protocol("not HTTP"))?;
        // "100 Continue" comes before the answer.
        if (100..200).contains(&status) {
            continue;
        }
        let header = |name: &str| {
            head.lines().skip(1).find_map(|l| {
                let (key, value) = l.split_once(':')?;
                key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
            })
        };
        let challenges = head
            .lines()
            .filter_map(|l| l.split_once(':'))
            .filter(|(key, _)| key.trim().eq_ignore_ascii_case("www-authenticate"))
            .map(|(_, value)| value.trim().to_owned())
            .collect();
        let chunked =
            header("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
        let body = if chunked {
            input.chunks().await?
        } else if let Some(length) = header("content-length") {
            let length = length.parse().map_err(|_| Error::Protocol("bad length"))?;
            input.take(length).await?
        } else {
            input.rest().await?
        };
        return Ok(Answer { status, challenges, body });
    }
}

struct Input<'a, R> {
    from: &'a mut R,
    buf: Vec<u8>,
}

impl<R: AsyncRead + Unpin> Input<'_, R> {
    /// `false` at the end.
    async fn fill(&mut self) -> Result<bool> {
        let mut chunk = [0; 4096];
        let n = self.from.read(&mut chunk).await?;
        self.buf.extend_from_slice(&chunk[..n]);
        Ok(n > 0)
    }

    async fn until(&mut self, end: &[u8], max: usize) -> Result<Vec<u8>> {
        loop {
            if let Some(at) = self.buf.windows(end.len()).position(|w| w == end) {
                let rest = self.buf.split_off(at + end.len());
                let mut taken = std::mem::replace(&mut self.buf, rest);
                taken.truncate(at);
                return Ok(taken);
            }
            if self.buf.len() > max {
                return Err(Error::Protocol("too long"));
            }
            if !self.fill().await? {
                return Err(Error::Protocol("ended early"));
            }
        }
    }

    async fn head(&mut self) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.until(b"\r\n\r\n", MAX_HEAD).await?).into_owned())
    }

    async fn take(&mut self, length: usize) -> Result<Vec<u8>> {
        if length > MAX_BODY {
            return Err(Error::Protocol("too long"));
        }
        while self.buf.len() < length {
            if !self.fill().await? {
                return Err(Error::Protocol("ended early"));
            }
        }
        let rest = self.buf.split_off(length);
        Ok(std::mem::replace(&mut self.buf, rest))
    }

    async fn rest(&mut self) -> Result<Vec<u8>> {
        while self.fill().await? {
            if self.buf.len() > MAX_BODY {
                return Err(Error::Protocol("too long"));
            }
        }
        Ok(std::mem::take(&mut self.buf))
    }

    async fn chunks(&mut self) -> Result<Vec<u8>> {
        let mut body = vec![];
        loop {
            let line = self.until(b"\r\n", 256).await?;
            let line = String::from_utf8_lossy(&line);
            let size = line.split(';').next().unwrap_or_default().trim();
            let size = usize::from_str_radix(size, 16).map_err(|_| Error::Protocol("bad chunk"))?;
            if size == 0 {
                return Ok(body);
            }
            if size > MAX_BODY - body.len() {
                return Err(Error::Protocol("too long"));
            }
            body.extend(self.take(size).await?);
            self.until(b"\r\n", 2).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn body(answer: &str) -> Result<String> {
        let answer = read(&mut answer.as_bytes()).await?;
        Ok(format!("{} {}", answer.status, String::from_utf8_lossy(&answer.body)))
    }

    #[tokio::test]
    async fn reads_each_kind_of_body() {
        let read = body("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nabcd").await;
        assert_eq!(read.unwrap(), "200 ab");
        assert_eq!(body("HTTP/1.0 500 No\r\n\r\nabcd").await.unwrap(), "500 abcd");
        let chunked = "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\n\
                       Transfer-Encoding: chunked\r\n\r\n3\r\nabc\r\nA;x=1\r\n0123456789\r\n0\r\n\r\n";
        assert_eq!(body(chunked).await.unwrap(), "200 abc0123456789");
    }

    #[tokio::test]
    async fn refuses_what_is_damaged_or_too_long() {
        for bad in [
            "",
            "RTSP/1.0 200 OK\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nshort",
            "HTTP/1.1 200 OK\r\nContent-Length: 99999999999\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: -1\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nFFFFFFFFFFFFFFFF\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
        ] {
            assert!(matches!(body(bad).await, Err(Error::Protocol(_))), "{bad:?}");
        }
    }
}
