//! A small HTTP/1.1 over a Unix socket or 127.0.0.1: one request per connection, JSON both ways.
//! Hand-made so every check the window relies on (the secret, the Host, browser headers, the
//! body's length) is in sight, and so the CLI needs no HTTP library to reach its own socket.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub use kawaribanko_client::{call_unix, reachable};

pub const MAX_BODY: usize = 1 << 20;
const MAX_LINE: usize = 8 << 10;
const MAX_HEADERS: usize = 100;
pub const MAX_CONNECTIONS: usize = 32;
/// A half-sent request does not hold a thread forever.
const READ_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Request<S: Read> {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    reader: BufReader<S>,
}

impl<S: Read> Request<S> {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// The body as Content-Length gives it; refused when that is missing a number, negative, too
    /// big, or longer than what was sent.
    pub fn body(&mut self) -> Result<Vec<u8>, String> {
        let bad = || "bad Content-Length".to_string();
        if self.header("Transfer-Encoding").is_some() {
            return Err("Transfer-Encoding is not taken; send Content-Length".into());
        }
        let lengths: Vec<&str> = self
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .map(|(_, v)| v.as_str())
            .collect();
        let n: usize = match lengths.as_slice() {
            [] => 0,
            [v] if !v.is_empty() && v.len() <= 9 && v.bytes().all(|b| b.is_ascii_digit()) => {
                v.parse().map_err(|_| bad())?
            }
            _ => return Err(bad()),
        };
        if n > MAX_BODY {
            return Err(bad());
        }
        let mut buf = vec![0u8; n];
        let mut got = 0;
        while got < buf.len() {
            match self.reader.read(&mut buf[got..]) {
                Ok(0) => return Err("body shorter than Content-Length".into()),
                Ok(k) => got += k,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return Err("body shorter than Content-Length".into()),
            }
        }
        Ok(buf)
    }
}

fn read_line<S: Read>(reader: &mut BufReader<S>) -> Option<String> {
    let mut line = Vec::new();
    let n = reader.by_ref().take(MAX_LINE as u64 + 1).read_until(b'\n', &mut line).ok()?;
    if n == 0 || n > MAX_LINE || line.last() != Some(&b'\n') {
        return None;
    }
    while matches!(line.last(), Some(b'\n' | b'\r')) {
        line.pop();
    }
    String::from_utf8(line).ok()
}

/// The request line and headers; None for anything that is not a well-formed request.
pub fn read_request<S: Read>(stream: S) -> Option<Request<S>> {
    let mut reader = BufReader::new(stream);
    let line = read_line(&mut reader)?;
    let mut parts = line.split(' ');
    let (method, path, version) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || !version.starts_with("HTTP/1.") {
        return None;
    }
    let mut headers = Vec::new();
    loop {
        let line = read_line(&mut reader)?;
        if line.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADERS {
            return None;
        }
        let (k, v) = line.split_once(':')?;
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    Some(Request { method: method.into(), path: path.into(), headers, reader })
}

pub fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Internal Server Error",
    }
}

pub fn write_response(mut out: impl Write, code: u16, body: &[u8]) -> std::io::Result<()> {
    write!(
        out,
        "HTTP/1.1 {code} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        reason(code),
        body.len()
    )?;
    out.write_all(body)?;
    out.flush()
}

/// A connection the server can time out and answer.
pub trait Conn: Read + Write + Send + 'static {
    fn set_timeouts(&self, d: Duration);
    fn try_clone_conn(&self) -> std::io::Result<Self>
    where
        Self: Sized;
}

impl Conn for UnixStream {
    fn set_timeouts(&self, d: Duration) {
        let _ = self.set_read_timeout(Some(d));
        let _ = self.set_write_timeout(Some(d));
    }
    fn try_clone_conn(&self) -> std::io::Result<Self> {
        self.try_clone()
    }
}

impl Conn for std::net::TcpStream {
    fn set_timeouts(&self, d: Duration) {
        let _ = self.set_read_timeout(Some(d));
        let _ = self.set_write_timeout(Some(d));
    }
    fn try_clone_conn(&self) -> std::io::Result<Self> {
        self.try_clone()
    }
}

/// Answers one request: (status code, JSON body).
pub type Handler<S> = dyn Fn(&mut Request<S>) -> (u16, serde_json::Value) + Send + Sync;

/// Serve connections from `incoming` with at most MAX_CONNECTIONS at once; more are closed at once.
pub fn serve<S: Conn>(incoming: impl Iterator<Item = std::io::Result<S>>, handler: Arc<Handler<S>>) {
    let active = Arc::new(AtomicUsize::new(0));
    for conn in incoming {
        let conn = match conn {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                // Out of descriptors, say: wait instead of spinning.
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            active.fetch_sub(1, Ordering::SeqCst);
            drop(conn);
            continue;
        }
        // Taken before the thread starts, so the slot comes back even if the thread never runs.
        let release = Release(active.clone());
        let handler = handler.clone();
        let _ = std::thread::Builder::new().spawn(move || {
            let _release = release;
            conn.set_timeouts(READ_TIMEOUT);
            let Ok(out) = conn.try_clone_conn() else { return };
            let (code, body) = match read_request(conn) {
                Some(mut req) => handler(&mut req),
                None => (400, serde_json::json!({"error": "bad request"})),
            };
            let _ = write_response(out, code, body.to_string().as_bytes());
        });
    }
}

/// Gives a connection slot back when dropped.
struct Release(Arc<AtomicUsize>);

impl Drop for Release {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub fn bind_unix(path: &Path) -> std::io::Result<UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::remove_file(path) {
        // Left by a daemon that died; we hold the lock, so it is not live.
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let name = reachable(path)?;
    let listener = UnixListener::bind(&name.name)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_read_and_its_body_checked() {
        let raw = b"POST /hold HTTP/1.1\r\nHost: localhost\r\ncontent-length: 2\r\n\r\n{}".as_slice();
        let mut req = read_request(raw).unwrap();
        assert_eq!((req.method.as_str(), req.path.as_str()), ("POST", "/hold"));
        assert_eq!(req.header("Content-Length"), Some("2"));
        assert_eq!(req.body().unwrap(), b"{}");
        let short = b"POST / HTTP/1.1\r\nContent-Length: 100\r\n\r\n{}".as_slice();
        assert!(read_request(short).unwrap().body().is_err());
        for head in [
            "Content-Length: -1",
            "Content-Length: +2",
            "Content-Length:",
            "Transfer-Encoding: chunked",
            "Content-Length: 2\r\nContent-Length: 2",
        ] {
            let raw = format!("POST / HTTP/1.1\r\n{head}\r\n\r\n{{}}");
            assert!(read_request(raw.as_bytes()).unwrap().body().is_err(), "{head}");
        }
        assert!(read_request(b"nonsense\r\n\r\n".as_slice()).is_none());
    }

    #[test]
    fn a_long_socket_path_is_reached_through_its_folder() {
        let short = reachable(Path::new("/tmp/x/sock")).unwrap();
        assert_eq!(short.name, Path::new("/tmp/x/sock"));
        let long = format!("/tmp/{}/sock", "a".repeat(120));
        assert!(reachable(Path::new(&long)).is_err()); // the folder does not exist
    }
}
