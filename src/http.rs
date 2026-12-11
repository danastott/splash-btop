//! A minimal HTTP/1.1 GET over a direct TCP connection — the approach
//! splashmenubar's DirectLoopbackProtocol takes for the same reason: the
//! system's proxy resolution never runs, so a PAC config that routes
//! loopback through a proxy cannot break (or leak) a local poll. Only GET
//! is needed (/status, /v1/models); responses are read with
//! `Connection: close`, chunked or not, until EOF.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

/// Cap on each per-address connect attempt, so a hung address cannot eat
/// the whole timeout before the next one is tried.
const CONNECT_CAP: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum HttpError {
    Connect(String),
    Timeout,
    /// The server accepted the connection but closed it without sending
    /// anything back.
    Closed,
    Status(u16),
    Bad(String),
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HttpError::Connect(why) => write!(f, "connection failed: {why}"),
            HttpError::Timeout => write!(f, "timed out"),
            HttpError::Closed => write!(f, "server closed without a response"),
            HttpError::Status(code) => write!(f, "HTTP {code}"),
            HttpError::Bad(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for HttpError {}

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

/// GETs `url` (http://host:port/path) and reads the whole answer.
pub fn get(url: &str, timeout: Duration) -> Result<Response, HttpError> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| HttpError::Bad("only http:// is supported".to_string()))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (
            h,
            p.parse::<u16>()
                .map_err(|_| HttpError::Bad("bad port".to_string()))?,
        ),
        None => (authority, 80),
    };

    let addrs: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|e| HttpError::Connect(e.to_string()))?
        .collect();
    if addrs.is_empty() {
        return Err(HttpError::Connect("no address".to_string()));
    }

    let mut last_error = String::from("no address");
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout.min(CONNECT_CAP)) {
            Ok(stream) => {
                stream.set_read_timeout(Some(timeout)).ok();
                match exchange(stream, host, port, path, timeout) {
                    Ok(resp) => return Ok(resp),
                    Err(e @ HttpError::Connect(_)) => last_error = e.to_string(),
                    Err(e) => return Err(e),
                }
            }
            Err(e) => last_error = e.to_string(),
        }
    }
    Err(HttpError::Connect(format!("{host}:{port}: {last_error}")))
}

fn exchange(
    mut stream: TcpStream,
    host: &str,
    port: u16,
    path: &str,
    timeout: Duration,
) -> Result<Response, HttpError> {
    let host_header = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let port_part = if port == 80 {
        String::new()
    } else {
        format!(":{port}")
    };
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}{port_part}\r\n\
         User-Agent: splash-btop\r\nAccept: application/json\r\n\
         Connection: close\r\n\r\n"
    );
    // Bound the send as well as the read: a full send buffer must not
    // block past every timeout.
    stream.set_write_timeout(Some(timeout)).ok();
    stream.write_all(request.as_bytes()).map_err(|e| {
        if matches!(
            e.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
        ) {
            HttpError::Timeout
        } else if matches!(
            e.kind(),
            std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::NotConnected
        ) {
            // The peer tore the connection down before it would answer:
            // the same "closed without a response" as a clean EOF.
            HttpError::Closed
        } else {
            HttpError::Connect("send failed".to_string())
        }
    })?;

    // Overall deadline for the read loop, from the timeouts actually in
    // play: a connect burns at most CONNECT_CAP, one read blocks at most
    // `timeout`, plus a 1 s margin for scheduling. The response is a few
    // KB on loopback, so this is generous without cutting a slow-but-alive
    // server off mid-body. (The old 2*as_secs()+2 truncated sub-second
    // timeouts and was far too generous.)
    let overall = timeout.min(CONNECT_CAP) + timeout + Duration::from_secs(1);
    let start = std::time::Instant::now();
    let mut data: Vec<u8> = Vec::new();
    let mut buf = [0u8; 16_384];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break, // EOF (Connection: close)
            Ok(n) => {
                data.extend_from_slice(&buf[..n]);
                if data.len() > 16 * 1_024 * 1_024 {
                    return Err(HttpError::Bad("response too large".to_string()));
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(ref e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                return Err(HttpError::Timeout)
            }
            Err(ref e)
                if data.is_empty()
                    && matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::BrokenPipe
                            | std::io::ErrorKind::NotConnected
                    ) =>
            {
                // The peer reset the connection before answering anything:
                // "closed without a response", not a failed transfer.
                return Err(HttpError::Closed);
            }
            Err(e) => return Err(HttpError::Connect(e.to_string())),
        }
        if start.elapsed() > overall {
            return Err(HttpError::Timeout);
        }
    }
    if data.is_empty() {
        // The server accepted and closed without answering; that is not a
        // timeout.
        return Err(HttpError::Closed);
    }

    // Split headers from body.
    let header_end = data
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| HttpError::Bad("no header terminator".to_string()))?;
    let header_text = String::from_utf8_lossy(&data[..header_end]).into_owned();
    let mut body = data[header_end + 4..].to_vec();
    let mut lines = header_text.lines();
    let status_line = lines
        .next()
        .ok_or_else(|| HttpError::Bad("empty response".to_string()))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| HttpError::Bad(format!("bad status line: {status_line}")))?;
    let chunked = lines.any(|l| {
        let lower = l.to_ascii_lowercase();
        lower.starts_with("transfer-encoding:") && lower.contains("chunked")
    });
    if chunked {
        body = dechunk(&body)?;
    }
    Ok(Response { status, body })
}

/// Decodes a chunked-transfer body (HTTP/1.1 servers may chunk even with
/// `Connection: close`).
fn dechunk(data: &[u8]) -> Result<Vec<u8>, HttpError> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < data.len() {
        let rel = data[i..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| HttpError::Bad("truncated chunk".to_string()))?;
        let crlf = i + rel;
        let mut size_text = &data[i..crlf];
        if let Some(semi) = size_text.iter().position(|&b| b == b';') {
            size_text = &size_text[..semi];
        }
        let size = usize::from_str_radix(String::from_utf8_lossy(size_text).trim(), 16)
            .map_err(|_| HttpError::Bad("bad chunk size".to_string()))?;
        i = crlf + 2;
        if size == 0 {
            break;
        }
        if i + size > data.len() {
            return Err(HttpError::Bad("truncated chunk data".to_string()));
        }
        out.extend_from_slice(&data[i..i + size]);
        i += size;
        i = (i + 2).min(data.len()); // trailing CRLF after the chunk data
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    fn spawn_server(response: Vec<u8>) -> (u16, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                // Read the request headers (until the blank line), then reply.
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(&response);
                let _ = stream.flush();
            }
        });
        (port, handle)
    }

    #[test]
    fn test_get_plain_body() {
        let (port, handle) = spawn_server(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"ok\":true}".to_vec(),
        );
        let resp = get(
            &format!("http://127.0.0.1:{port}/status"),
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"{\"ok\":true}");
        handle.join().unwrap();
    }

    #[test]
    fn test_get_chunked_body() {
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
                       5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"
            .to_vec();
        let (port, handle) = spawn_server(chunked);
        let resp = get(
            &format!("http://127.0.0.1:{port}/x"),
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(resp.body, b"hello world");
        handle.join().unwrap();
    }

    #[test]
    fn test_get_non_200() {
        let (port, handle) =
            spawn_server(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n".to_vec());
        let resp = get(
            &format!("http://127.0.0.1:{port}/x"),
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(resp.status, 404);
        handle.join().unwrap();
    }

    #[test]
    fn test_get_server_closes_without_response() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                drop(stream); // close without sending anything
            }
        });
        let err = get(
            &format!("http://127.0.0.1:{port}/x"),
            Duration::from_secs(2),
        )
        .unwrap_err();
        assert!(matches!(err, HttpError::Closed));
        handle.join().unwrap();
    }

    #[test]
    fn test_dechunk() {
        assert_eq!(dechunk(b"5\r\nhello\r\n0\r\n\r\n").unwrap(), b"hello");
        assert_eq!(dechunk(b"a\r\n0123456789\r\n0\r\n").unwrap(), b"0123456789");
        assert!(dechunk(b"zz\r\nnope").is_err());
    }
}
