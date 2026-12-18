//! How a program talks to the kawaribanko daemon: where its state folder and socket are, the
//! owner's secret, and one HTTP request over the socket. `kwb` itself and the integrations
//! (`kwb-comfy`, `kwb-agents`) use this, so they reach the daemon only through its public doors.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub mod ask;

pub use kawaribanko_proto as proto;
pub use kawaribanko_proto::CLIENT_HEADER;

// --- places -----------------------------------------------------------------------------------

/// HOME, or the home in the user database when HOME is not set (a bare cron job, say).
pub fn user_home() -> PathBuf {
    if let Some(h) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        return PathBuf::from(h);
    }
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    let mut buf = vec![0 as libc::c_char; 16 << 10];
    // SAFETY: getpwuid_r writes into the buffers we own and sets `found` on success.
    let rc = unsafe { libc::getpwuid_r(libc::getuid(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut found) };
    if rc == 0 && !found.is_null() && !pw.pw_dir.is_null() {
        // SAFETY: pw_dir points into `buf`, NUL-terminated.
        let dir = unsafe { std::ffi::CStr::from_ptr(pw.pw_dir) };
        use std::os::unix::ffi::OsStrExt;
        return PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes()));
    }
    {
        eprintln!("kawaribanko: HOME is not set and the user database has no home for this user");
        std::process::exit(1)
    }
}

pub fn expand(path: &str) -> PathBuf {
    match path.strip_prefix("~") {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => user_home().join(rest.trim_start_matches('/')),
        _ => PathBuf::from(path),
    }
}

/// Absolute: the daemon runs with this folder as its working directory, so a relative path would
/// point somewhere else for it than for the CLI that started it.
pub fn home() -> PathBuf {
    let raw = std::env::var("KAWARIBANKO_HOME").ok().filter(|h| !h.is_empty());
    let path = raw.map(|h| expand(&h)).unwrap_or_else(|| user_home().join(".local/state/kawaribanko"));
    std::fs::canonicalize(&path).or_else(|_| std::path::absolute(&path)).unwrap_or(path)
}

pub fn socket_path() -> PathBuf {
    home().join("sock")
}

pub fn uid() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

/// The secret as written in `<home>/token`. Opened without following a link and without
/// blocking (a FIFO in its place must not hang the reader), and read only if it is a regular file.
pub fn read_token(home: &Path) -> std::io::Result<String> {
    Ok(open_token(home)?.0)
}

/// The value, and whether the file is the owner's alone.
pub fn open_token(home: &Path) -> std::io::Result<(String, bool)> {
    use std::io::Read;
    let mut f =
        OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(home.join("token"))?;
    let m = f.metadata()?;
    if !m.file_type().is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "token is not a regular file"));
    }
    let mine = m.uid() == uid() && m.mode() & 0o077 == 0;
    let mut raw = Vec::new();
    Read::by_ref(&mut f).take(1024).read_to_end(&mut raw)?;
    Ok((String::from_utf8_lossy(&raw).trim().to_string(), mine))
}

pub fn valid_secret(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

// --- requests ---------------------------------------------------------------------------------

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
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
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

/// One request to the daemon with the owner's secret, its JSON answer. Err when the daemon
/// could not be reached or did not answer in time.
pub fn call(
    method: &str,
    target: &str,
    body: Option<&serde_json::Value>,
    timeout: Duration,
) -> std::io::Result<(u16, serde_json::Value)> {
    let secret = read_token(&home()).unwrap_or_default();
    let raw = body.map(|b| b.to_string());
    let r = call_unix(
        &socket_path(),
        method,
        target,
        &[(CLIENT_HEADER, &secret)],
        raw.as_deref().map(str::as_bytes),
        timeout,
    )?;
    let value = serde_json::from_slice(&r.body).unwrap_or(serde_json::Value::Null);
    Ok((r.status, value))
}

/// The `kwb` an integration should call: `KWB` (set by `kwb` when it runs an integration), the
/// one beside this program, or the one on PATH.
pub fn kwb() -> PathBuf {
    if let Some(p) = std::env::var_os("KWB").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    if let Some(beside) = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("kwb"))) {
        if beside.is_file() {
            return beside;
        }
    }
    PathBuf::from("kwb")
}

use std::sync::atomic::{AtomicU8, Ordering};

// --- language ---------------------------------------------------------------------------------

/// Whether people are spoken to in Japanese, decided once: `KAWARIBANKO_LANG`, then `lang` in
/// `~/.config/kawaribanko/config.toml` (what `kwb setup` writes), then the locale (`LC_ALL`,
/// `LC_MESSAGES`, `LANG`). Anything but `ja…` is English.
pub fn ja() -> bool {
    match LANG_NOW.load(Ordering::Relaxed) {
        EN => false,
        JA => true,
        _ => {
            let ja = lang_from(|k| std::env::var(k).ok(), config_value("lang")).starts_with("ja");
            use_lang(if ja { "ja" } else { "en" });
            ja
        }
    }
}

/// Speaks `lang` (`ja…` or anything else for English) for the rest of this run, whatever
/// [`ja`] decided before. `kwb setup --lang` uses it so its own later lines follow the choice.
pub fn use_lang(lang: &str) {
    LANG_NOW.store(if lang.to_ascii_lowercase().starts_with("ja") { JA } else { EN }, Ordering::Relaxed);
}

const EN: u8 = 1;
const JA: u8 = 2;
/// 0 until decided, then [`EN`] or [`JA`].
static LANG_NOW: AtomicU8 = AtomicU8::new(0);

fn lang_from(env: impl Fn(&str) -> Option<String>, configured: Option<String>) -> String {
    let set = |v: Option<String>| v.filter(|v| !v.is_empty());
    set(env("KAWARIBANKO_LANG"))
        .or(set(configured))
        .or_else(|| ["LC_ALL", "LC_MESSAGES", "LANG"].iter().find_map(|k| set(env(k))))
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// `~/.config/kawaribanko` (or under `XDG_CONFIG_HOME`).
pub fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| user_home().join(".config"))
        .join("kawaribanko")
}

/// Sets `key = "value"` in `config.toml`, keeping its other lines.
pub fn set_config_value(key: &str, value: &str) -> std::io::Result<()> {
    let dir = config_dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("config.toml");
    let old = std::fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<String> =
        old.lines().filter(|l| l.split_once('=').is_none_or(|(k, _)| k.trim() != key)).map(str::to_string).collect();
    lines.push(format!("{key} = \"{value}\""));
    std::fs::write(&path, lines.join("\n") + "\n")
}

/// One `key = "value"` line of `config.toml`. Only flat string values: the file is kwb's own.
pub fn config_value(key: &str) -> Option<String> {
    let text = std::fs::read_to_string(config_dir().join("config.toml")).ok()?;
    text.lines().find_map(|line| {
        let (k, v) = line.split_once('=')?;
        (k.trim() == key).then(|| v.trim().trim_matches('"').to_string())
    })
}

/// `t!("日本語 {x}", "English {x}")`: the text in the language people are spoken to in.
/// Both are format strings and may capture the same variables.
#[macro_export]
macro_rules! t {
    ($ja:literal, $en:literal $(,)?) => {
        if $crate::ja() { format!($ja) } else { format!($en) }
    };
    ($ja:literal, $en:literal, $($arg:tt)*) => {
        if $crate::ja() { format!($ja, $($arg)*) } else { format!($en, $($arg)*) }
    };
}

/// A length of time for people: "45秒", "12分", "2時間5分", "不明" (or "45s", "12m", "2h 5m", "unknown").
pub fn human(seconds: Option<f64>) -> String {
    let Some(s) = seconds.filter(|s| s.is_finite()) else { return t!("不明", "unknown") };
    let s = s.max(0.0) as i64;
    let (h, m) = (s / 3600, s % 3600 / 60);
    if s < 60 {
        t!("{s}秒", "{s}s")
    } else if s < 3600 {
        t!("{m}分", "{m}m")
    } else {
        t!("{h}時間{m}分", "{h}h {m}m")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_language_comes_from_the_setting_then_the_config_then_the_locale() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
        };
        assert_eq!(lang_from(env(&[("LANG", "ja_JP.UTF-8")]), None), "ja_jp.utf-8");
        assert_eq!(lang_from(env(&[("LANG", "ja_JP.UTF-8")]), Some("en".into())), "en");
        assert_eq!(lang_from(env(&[("KAWARIBANKO_LANG", "ja"), ("LANG", "C")]), Some("en".into())), "ja");
        assert_eq!(lang_from(env(&[("LC_ALL", ""), ("LANG", "C.UTF-8")]), None), "c.utf-8");
        assert_eq!(lang_from(env(&[]), None), "");
    }

    #[test]
    fn a_response_is_cut_at_its_length() {
        let r = parse_response(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 2\r\n\r\n{}").unwrap();
        assert_eq!((r.status, r.body.as_slice()), (403, b"{}".as_slice()));
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{}").is_none());
    }
}
