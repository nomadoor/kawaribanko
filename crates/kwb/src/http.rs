//! A small HTTP/1.1 over a Unix socket or 127.0.0.1: one request per connection, JSON both ways.
//! Hand-made so every check the window relies on (the secret, the Host, browser headers, the
//! body's length) is in sight, and so the CLI needs no HTTP library to reach its own socket.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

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

/// A name for a Unix socket that fits the 107-byte limit: through an open handle on its folder
/// (/proc/self/fd/N/sock) when the real path is longer. The handle lives as long as the guard.
pub struct Reachable {
    pub name: PathBuf,
    _dir: Option<std::fs::File>,
}

pub fn reachable(path: &Path) -> std::io::Result<Reachable> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::AsRawFd;
    if path.as_os_str().as_bytes().len() < 100 {
        return Ok(Reachable { name: path.to_path_buf(), _dir: None });
    }
    let parent = path.parent().unwrap_or(Path::new("/"));
    let dir = std::fs::File::open(parent)?;
    let file = path.file_name().unwrap_or_default();
    let name = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(file);
    Ok(Reachable { name, _dir: Some(dir) })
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

/// A response: status code and body.
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

/// One request over the daemon's Unix socket.
pub fn call_unix(
    path: &Path,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> std::io::Result<Response> {
    let name = reachable(path)?;
    let mut stream = UnixStream::connect(&name.name)?;
    stream.set_timeouts(timeout);
    let mut head = format!("{method} {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    let body = body.unwrap_or_default();
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    parse_response(&raw)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "the daemon's answer broke off"))
}

/// One request over TCP, to a local server that is not the daemon (ComfyUI).
pub fn call_tcp(
    host: &str,
    port: u16,
    method: &str,
    target: &str,
    body: Option<&[u8]>,
    timeout: Duration,
) -> std::io::Result<Response> {
    use std::net::{TcpStream, ToSocketAddrs};
    let addr = (host, port)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no address"))?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let body = body.unwrap_or_default();
    let head = format!(
        "{method} {target} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    parse_response(&raw).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "the answer broke off"))
}

fn parse_response(raw: &[u8]) -> Option<Response> {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..end]).ok()?;
    let mut lines = head.split("\r\n");
    let status: u16 = lines.next()?.split(' ').nth(1)?.parse().ok()?;
    let mut body = raw[end + 4..].to_vec();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                let n: usize = v.trim().parse().ok()?;
                if body.len() < n {
                    return None;
                }
                body.truncate(n);
            }
        }
    }
    Some(Response { status, body })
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
    fn a_response_is_cut_at_its_length() {
        let r = parse_response(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 2\r\n\r\n{}").unwrap();
        assert_eq!((r.status, r.body.as_slice()), (403, b"{}".as_slice()));
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{}").is_none());
    }

    #[test]
    fn a_long_socket_path_is_reached_through_its_folder() {
        let short = reachable(Path::new("/tmp/x/sock")).unwrap();
        assert_eq!(short.name, Path::new("/tmp/x/sock"));
        let long = format!("/tmp/{}/sock", "a".repeat(120));
        assert!(reachable(Path::new(&long)).is_err()); // the folder does not exist
    }
}
