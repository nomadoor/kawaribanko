//! `kwb feed`: the Windows widget's line to the daemon. The widget starts it through `wsl.exe`
//! and keeps it running; it talks the daemon's Unix socket like any other `kwb`, so the widget
//! needs no TCP port and no copy of the owner's secret.
//!
//! Out, one JSON object per line: `{"status": Status}` about once a second, and
//! `{"reply": {"id", "ok", "error"?}}` for each order taken. When the daemon stops answering it
//! says `{"error": "..."}` and ends with 1; starting it again wakes the daemon, as any `kwb` does.
//! In, one JSON object per line: `{"id", "op": "hold" | "release" | "auto"}` or
//! `{"id", "op": "move", "ids": [..], "before": ID | null, "version": V}`, which moves the jobs
//! in `ids`, in that order, in front of `before` (to the end when null).
//! It ends when the widget closes its side.

use kawaribanko_client::t;
use std::io::BufRead;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use kawaribanko_proto::CLIENT_HEADER;
use serde_json::{json, Map, Value};

use crate::daemon;
use crate::http;

const EVERY: Duration = Duration::from_secs(1);

/// One request to the daemon; a refusal is an error here, not the end of the process.
fn ask(method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
    let secret = daemon::read_token(&daemon::home()).unwrap_or_default();
    let data = body.map(|b| b.to_string().into_bytes());
    let r = http::call_unix(
        &daemon::socket_path(),
        method,
        path,
        &[("Content-Type", "application/json"), (CLIENT_HEADER, &secret)],
        data.as_deref(),
        Duration::from_secs(5),
    )
    .map_err(|e| t!("窓口に届かない: {e}", "the queue does not answer: {e}"))?;
    let v: Value = serde_json::from_slice(&r.body)
        .map_err(|e| t!("窓口の返事が読めない: {e}", "cannot read the queue's answer: {e}"))?;
    if r.status != 200 {
        let why = v.get("error").and_then(Value::as_str).unwrap_or("");
        return Err(t!("窓口が {} を返した: {why}", "the queue answered {}: {why}", r.status));
    }
    Ok(v)
}

fn ok_of(v: &Value) -> bool {
    v.get("ok") == Some(&Value::Bool(true))
}

/// Moves the jobs in `ids` in front of `before` (to the end when null) in one request, so the
/// daemon moves all of them or none. `before` must be given, even as null: a forgotten one must
/// not quietly send the jobs to the end. `order`, the queue as the widget saw it, is passed on.
fn move_group(order: &Map<String, Value>) -> Result<bool, String> {
    let ids = match order.get("ids").and_then(Value::as_array) {
        Some(ids) if !ids.is_empty() && ids.iter().all(Value::is_i64) => ids,
        _ => return Err("ids must be a list of job numbers".into()),
    };
    let version = order.get("version").and_then(Value::as_i64).ok_or("version must be a number")?;
    // One job goes as `id`, which a daemon from before group moves also takes.
    let mut body = if ids.len() == 1 { json!({"id": ids[0]}) } else { json!({"ids": ids}) };
    body["version"] = json!(version);
    match order.get("before") {
        Some(Value::Null) => body["last"] = json!(true),
        Some(b) if b.is_i64() => body["before"] = b.clone(),
        _ => return Err("before must be a job number or null".into()),
    }
    if let Some(seen) = order.get("order") {
        body["order"] = seen.clone();
    }
    Ok(ok_of(&ask("POST", "/move", Some(&body))?))
}

fn obey(line: &str) -> Value {
    let order: Map<String, Value> = match serde_json::from_str(line) {
        Ok(Value::Object(o)) => o,
        _ => return json!({"id": null, "ok": false, "error": "not a JSON object"}),
    };
    let id = order.get("id").cloned().unwrap_or(Value::Null);
    let done = match order.get("op").and_then(Value::as_str) {
        Some(op @ ("hold" | "release" | "auto")) => ask("POST", &format!("/{op}"), None).map(|v| ok_of(&v)),
        Some("move") => move_group(&order),
        _ => Err("unknown op".into()),
    };
    match done {
        Ok(ok) => json!({"id": id, "ok": ok}),
        Err(e) => json!({"id": id, "ok": false, "error": e}),
    }
}

/// The longest order line taken; a longer one is read to its end and refused.
const MAX_LINE: usize = 64 * 1024;
/// How long one message may wait for a widget that stopped reading.
const STUCK: Duration = Duration::from_secs(30);
/// How long, once the widget closed its side, the answers to orders already taken may wait.
const GRACE: Duration = Duration::from_secs(2);

/// Write one line to standard output without blocking for good: a widget that stops reading
/// ends feed instead of hanging it, and one that closed its side gets only a short grace.
fn send(v: &Value, gone: &AtomicBool) -> bool {
    let line = format!("{v}\n");
    let mut data = line.as_bytes();
    let mut until = Instant::now() + STUCK;
    while !data.is_empty() {
        if gone.load(Ordering::Relaxed) {
            until = until.min(Instant::now() + GRACE);
        }
        if Instant::now() > until {
            return false;
        }
        let mut pfd = libc::pollfd { fd: 1, events: libc::POLLOUT, revents: 0 };
        // SAFETY: poll on one pollfd we own.
        let ready = unsafe { libc::poll(&mut pfd, 1, 100) };
        if ready <= 0 {
            continue;
        }
        if pfd.revents & libc::POLLOUT == 0 {
            return false; // POLLERR or POLLHUP: the reader left
        }
        let n = data.len().min(libc::PIPE_BUF);
        // SAFETY: write from a slice we own.
        let k = unsafe { libc::write(1, data.as_ptr().cast(), n) };
        if k < 0 {
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) | Some(libc::EAGAIN) => continue,
                _ => return false, // EPIPE and the like
            }
        }
        data = &data[k as usize..];
    }
    true
}

/// One order line from stdin: Ok(None) at the end, Err for a line too long or not UTF-8.
fn read_order(input: &mut impl BufRead) -> std::io::Result<Option<Result<String, String>>> {
    let mut line = Vec::new();
    let mut too_long = false;
    loop {
        let buf = input.fill_buf()?;
        if buf.is_empty() {
            return Ok(if line.is_empty() && !too_long { None } else { Some(finish(line, too_long)) });
        }
        let (part, done, ended) = match buf.iter().position(|&b| b == b'\n') {
            Some(i) => (&buf[..i], i + 1, true),
            None => (buf, buf.len(), false),
        };
        if line.len() + part.len() > MAX_LINE {
            too_long = true;
            line.clear();
        } else if !too_long {
            line.extend_from_slice(part);
        }
        input.consume(done);
        if ended {
            return Ok(Some(finish(line, too_long)));
        }
    }
}

fn finish(line: Vec<u8>, too_long: bool) -> Result<String, String> {
    if too_long {
        return Err(format!("the line is longer than {MAX_LINE} bytes"));
    }
    String::from_utf8(line).map_err(|_| "the line is not UTF-8".to_string())
}

pub fn run() -> i32 {
    let gone = Arc::new(AtomicBool::new(false));
    // Bounded: a widget that floods orders waits for them to be done.
    let (tx, rx) = mpsc::sync_channel::<Result<String, String>>(16);
    {
        let gone = gone.clone();
        std::thread::spawn(move || {
            let mut input = std::io::stdin().lock();
            while let Ok(Some(order)) = read_order(&mut input) {
                if matches!(&order, Ok(l) if l.trim().is_empty()) {
                    continue;
                }
                if tx.send(order).is_err() {
                    break;
                }
            }
            gone.store(true, Ordering::Relaxed); // the widget is gone; dropping tx says so too
        });
    }
    let mut next = Instant::now();
    loop {
        // Once the widget closed its side, no more statuses: only answers to orders it sent
        // before, then the end (the channel says Disconnected when they are all taken).
        if Instant::now() >= next && !gone.load(Ordering::Relaxed) {
            match ask("GET", "/status", None) {
                Ok(s) => {
                    if !send(&json!({"status": s}), &gone) {
                        return 0; // the widget stopped reading
                    }
                }
                Err(e) => {
                    // The widget starts feed again, and that start wakes the daemon again.
                    send(&json!({"error": e}), &gone);
                    return 1;
                }
            }
            next = Instant::now() + EVERY;
        } else if Instant::now() >= next {
            next = Instant::now() + EVERY;
        }
        match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok(order) => {
                let reply = match order {
                    Ok(line) => obey(&line),
                    Err(why) => json!({"id": null, "ok": false, "error": why}),
                };
                if !send(&json!({"reply": reply}), &gone) {
                    return 0;
                }
                next = Instant::now(); // show what the order did at once
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn orders(input: &[u8]) -> Vec<Result<String, String>> {
        let mut r = std::io::BufReader::with_capacity(7, input); // small, so lines cross buffers
        std::iter::from_fn(|| read_order(&mut r).unwrap()).collect()
    }

    #[test]
    fn orders_are_lines_and_bad_ones_are_refused_without_ending_the_feed() {
        let long = vec![b'x'; MAX_LINE + 1];
        let mut input = b"{\"op\":\"hold\"}\n".to_vec();
        input.extend_from_slice(&long);
        input.extend_from_slice(b"\n\xff\xfe\nlast");
        let got = orders(&input);
        assert_eq!(got[0], Ok("{\"op\":\"hold\"}".into()));
        assert!(got[1].as_ref().unwrap_err().contains("longer"));
        assert!(got[2].as_ref().unwrap_err().contains("UTF-8"));
        assert_eq!(got[3], Ok("last".into())); // the end of input ends a line too
        assert_eq!(got.len(), 4);
    }
}
