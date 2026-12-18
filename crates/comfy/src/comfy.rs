//! One ComfyUI generation as one job: `kwb comfy WORKFLOW --port N` queues
//! `kwb-comfy __run WORKFLOW --host H --port N`, which runs here in its turn.
//!
//! ComfyUI is a server that is always up, so the GPU work is not a process kwb could start and
//! wait for. Here the job is: send the workflow and wait until this prompt (and only this one)
//! has finished. The models stay loaded, so the next generation on the same ComfyUI starts at
//! once. The ComfyUI is a holder (`kwb holder`): before any other job starts,
//! `kwb-comfy __free` unloads them with `/free`.
//!
//! - The port and a mark are written to the log before sending. When the answer to the send is
//!   lost, the prompt is looked for by its mark, never sent again: a second send would run the
//!   same generation twice.
//! - `/free` unloads the models of everyone on that port, so it is skipped while anything else
//!   runs or waits there. ComfyUI unloads only once its queue is empty, so a generation queued
//!   right after the `/free` still runs with its models; it only loads them again next time.
//! - Stopped (the job cancelled), it takes this prompt out of the queue, or interrupts it when it
//!   is the one running, and leaves the others alone. A ComfyUI older than 0.3.57 stops whatever
//!   runs when told to interrupt, so there this prompt is left to finish instead.

use kawaribanko_client::t;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use kawaribanko_client as client;

static STOP: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_stop(sig: libc::c_int) {
    STOP.store(sig, Ordering::SeqCst);
}

struct Comfy {
    host: String,
    port: u16,
}

#[derive(Debug)]
enum Fail {
    /// Nothing reached ComfyUI (refused, no route): safe to say it was not sent.
    Unreached(std::io::Error),
    /// Sent, but the answer was lost or broke off: it may have been taken.
    Lost(std::io::Error),
    /// ComfyUI answered with an error.
    Refused(u16, Value),
}

impl Comfy {
    fn queue(&self) -> Option<Queue> {
        self.get("/queue").ok().and_then(|q| queue_of(&q))
    }

    fn call(&self, method: &str, path: &str, body: Option<&Value>, timeout: Duration) -> Result<Value, Fail> {
        let data = body.map(|b| b.to_string().into_bytes());
        let r = client::call_tcp(&self.host, self.port, method, path, data.as_deref(), timeout).map_err(|e| {
            use std::io::ErrorKind::*;
            match e.kind() {
                ConnectionRefused | NotFound | AddrNotAvailable | HostUnreachable | NetworkUnreachable => {
                    Fail::Unreached(e)
                }
                _ => Fail::Lost(e),
            }
        })?;
        let v = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
        if r.status != 200 {
            return Err(Fail::Refused(r.status, v));
        }
        Ok(v)
    }

    fn get(&self, path: &str) -> Result<Value, Fail> {
        self.call("GET", path, None, Duration::from_secs(10))
    }

    fn post(&self, path: &str, body: &Value) -> Result<Value, Fail> {
        self.call("POST", path, Some(body), Duration::from_secs(30))
    }
}

/// Whether this ComfyUI version stops only the prompt_id given to `/interrupt` (from 0.3.57).
/// An unreadable version counts as old.
pub fn interrupts_by_id(version: &str) -> bool {
    let mut parts = version.trim().trim_start_matches('v').split('.').map(|p| p.parse::<u64>());
    match (parts.next(), parts.next(), parts.next().unwrap_or(Ok(0))) {
        (Some(Ok(a)), Some(Ok(b)), Ok(c)) => (a, b, c) >= (0, 3, 57),
        _ => false,
    }
}

/// The prompt to send: a workflow saved in the API format, as is or under "prompt".
pub fn prompt_of(workflow: &Value) -> Result<Value, String> {
    if workflow.get("nodes").is_some_and(Value::is_array) {
        return Err(t!(
            "これは画面用の形のワークフロー。ComfyUIの「Export (API)」で保存したものを渡す",
            "this is a workflow in the UI format; give one saved with ComfyUI's \"Export (API)\""
        ));
    }
    let p = workflow.get("prompt").filter(|p| p.is_object()).unwrap_or(workflow);
    if !p.is_object() || p.as_object().is_some_and(|m| m.is_empty()) {
        return Err(t!("ワークフローが空か、形が違う", "the workflow is empty or not in the expected form"));
    }
    Ok(p.clone())
}

/// Queue entries are [number, prompt_id, prompt, extra_data, outputs]; history entries carry the
/// same list under "prompt".
fn id_of(entry: &Value) -> Option<&str> {
    entry.get(1).and_then(Value::as_str)
}

fn mark_of(entry: &Value) -> Option<&str> {
    entry.get(3).and_then(|e| e.get("kawaribanko")).and_then(Value::as_str)
}

pub struct Queue {
    pub running: Vec<String>,
    pub pending: Vec<String>,
}

/// The queue's ids; None when the answer does not read as a queue.
pub fn queue_of(q: &Value) -> Option<Queue> {
    // An entry without an id makes the whole answer unreadable: it may be ours.
    let ids = |k: &str| -> Option<Vec<String>> {
        q.get(k)?.as_array()?.iter().map(|e| id_of(e).map(str::to_string)).collect()
    };
    Some(Queue { running: ids("queue_running")?, pending: ids("queue_pending")? })
}

/// The prompt sent with this mark, looked for in the queue and then in the history.
pub fn find_by_mark(queue: &Value, history: &Value, mark: &str) -> Option<String> {
    for k in ["queue_running", "queue_pending"] {
        for e in queue.get(k).and_then(Value::as_array).into_iter().flatten() {
            if mark_of(e) == Some(mark) {
                return id_of(e).map(str::to_string);
            }
        }
    }
    history.as_object()?.iter().find(|(_, h)| h.get("prompt").and_then(mark_of) == Some(mark)).map(|(id, _)| id.clone())
}

/// A finished prompt's word and the files it wrote; None while it is not finished.
pub fn finished(history: &Value, id: &str) -> Option<(bool, Vec<String>, Vec<String>)> {
    let h = history.get(id)?;
    let status = h.get("status");
    let word = status.and_then(|s| s.get("status_str")).and_then(Value::as_str).unwrap_or("");
    let ok =
        word == "success" || (word.is_empty() && status.and_then(|s| s.get("completed")) == Some(&Value::Bool(true)));
    let mut files = Vec::new();
    for out in h.get("outputs").and_then(Value::as_object).into_iter().flat_map(|m| m.values()) {
        for list in out.as_object().into_iter().flat_map(|m| m.values()) {
            for f in list.as_array().into_iter().flatten() {
                if let Some(name) = f.get("filename").and_then(Value::as_str) {
                    let sub = f.get("subfolder").and_then(Value::as_str).unwrap_or("");
                    let kind = f.get("type").and_then(Value::as_str).unwrap_or("output");
                    files.push(if sub.is_empty() { format!("{kind}/{name}") } else { format!("{kind}/{sub}/{name}") });
                }
            }
        }
    }
    let mut why = Vec::new();
    for m in status.and_then(|s| s.get("messages")).and_then(Value::as_array).into_iter().flatten() {
        if m.get(0).and_then(Value::as_str) == Some("execution_error") {
            let d = m.get(1);
            let text = |k: &str| d.and_then(|d| d.get(k)).and_then(Value::as_str).unwrap_or("").to_string();
            why.push(format!("{} ({}): {}", text("node_type"), text("node_id"), text("exception_message").trim()));
        }
    }
    Some((ok, files, why))
}

fn usage() -> i32 {
    eprintln!("usage: kwb-comfy __run WORKFLOW --host HOST --port PORT");
    2
}

pub fn main(args: &[std::ffi::OsString]) -> i32 {
    let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let (mut workflow, mut host, mut port) = (None, "127.0.0.1".to_string(), None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--host" => host = it.next().cloned().unwrap_or_default(),
            "--port" => port = it.next().and_then(|p| p.parse::<u16>().ok()),
            _ if workflow.is_none() => workflow = Some(a.clone()),
            _ => return usage(),
        }
    }
    let (Some(workflow), Some(port)) = (workflow, port) else { return usage() };
    // SAFETY: the handler only stores into an atomic.
    unsafe {
        libc::signal(libc::SIGTERM, on_stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_stop as *const () as libc::sighandler_t);
    }
    let comfy = Comfy { host, port };
    let text = match std::fs::read_to_string(&workflow) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{}", t!("kawaribanko: {workflow} を読めない: {e}", "kawaribanko: cannot read {workflow}: {e}"));
            return 1;
        }
    };
    let prompt = match serde_json::from_str::<Value>(&text)
        .map_err(|_| t!("JSONとして読めない", "not readable as JSON"))
        .and_then(|w| prompt_of(&w))
    {
        Ok(p) => p,
        Err(why) => {
            eprintln!("kawaribanko: {workflow}: {why}");
            return 1;
        }
    };
    let mark = format!("kawaribanko-{}", random_hex(8));
    println!(
        "{}",
        t!(
            "kawaribanko: {}:{} に投げる（印 {mark}）",
            "kawaribanko: sending to {}:{} (mark {mark})",
            comfy.host,
            comfy.port
        )
    );
    // Listen before sending, so the first steps are not missed.
    let last_step = follow_progress(&comfy, &mark, &prompt);
    let body = json!({ "prompt": prompt, "client_id": mark, "extra_data": { "kawaribanko": mark } });
    let lost = |why: String| {
        // It may have been taken: look for it by its mark until the time is up, never send it
        // again. ComfyUI may still be checking the workflow when the first look comes back empty.
        eprintln!("{}", t!("kawaribanko: {why}。印で探す", "kawaribanko: {why}; looking for it by its mark"));
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            // Either one is enough to find it.
            let q = comfy.get("/queue").unwrap_or(Value::Null);
            let h = comfy.get("/history?max_items=64").unwrap_or(Value::Null);
            if let Some(id) = find_by_mark(&q, &h, &mark) {
                return Some(id);
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        None
    };
    let id = match comfy.post("/prompt", &body) {
        Ok(v) => match v.get("prompt_id").and_then(Value::as_str) {
            Some(id) => Some(id.to_string()),
            None => lost(t!("ComfyUIが prompt_id を返さなかった（{v}）", "ComfyUI returned no prompt_id ({v})")),
        },
        Err(Fail::Unreached(e)) => {
            eprintln!(
                "{}",
                t!(
                    "kawaribanko: {}:{} のComfyUIに届かない（投げていない）: {e}",
                    "kawaribanko: cannot reach ComfyUI at {}:{} (nothing sent): {e}",
                    comfy.host,
                    comfy.port
                )
            );
            return 1;
        }
        Err(Fail::Refused(code, v)) => {
            eprintln!("{}", t!("kawaribanko: ComfyUIが断った（{code}）", "kawaribanko: ComfyUI refused it ({code})"));
            let why = refusal_words(&v);
            if why.is_empty() {
                eprintln!("  {v}");
            }
            for w in why {
                eprintln!("  {w}");
            }
            return 1;
        }
        Err(Fail::Lost(e)) => lost(t!("投げた返事が来なかった（{e}）", "no answer to the send ({e})")),
    };
    let Some(id) = id else {
        eprintln!(
            "{}",
            t!(
                "kawaribanko: 届いたか分からないので、投げ直さずに終わる（印 {mark}）",
                "kawaribanko: unknown whether it arrived, so it is not sent again (mark {mark})"
            )
        );
        return 1;
    };
    println!("kawaribanko: prompt_id {id}");
    let code = watch(&comfy, &id);
    // Decoding, saving and unloading come after the steps; the next run of this workflow adds
    // this much to the time its steps leave (the daemon reads it from this log).
    if code == 0 {
        if let Some(t) = *last_step.lock().unwrap_or_else(|e| e.into_inner()) {
            let after = t.elapsed().as_secs_f64();
            println!(
                "{}",
                t!("kawaribanko: 最後のステップのあと {after:.1}秒", "kawaribanko: after the last step {after:.1}s")
            );
        }
    }
    code
}

/// Waits for the prompt to finish. 0 done, 1 failed or lost, 128+signal when stopped.
fn watch(comfy: &Comfy, id: &str) -> i32 {
    // Since when the prompt has not been seen, in the queue or finished.
    let mut unseen_since: Option<Instant> = None;
    let mut missing = 0;
    loop {
        let sig = STOP.load(Ordering::SeqCst);
        if sig != 0 {
            stop(comfy, id);
            return 128 + sig;
        }
        let mut seen = false;
        let history = comfy.get(&format!("/history/{id}"));
        if let Ok(h) = &history {
            if let Some((ok, files, why)) = finished(h, id) {
                if !files.is_empty() {
                    // ComfyUI says where a file is only relative to its output or temp folder.
                    println!(
                        "{}",
                        t!(
                            "kawaribanko: 書き出したファイル（ComfyUI の output・temp フォルダからの場所）",
                            "kawaribanko: files written (relative to ComfyUI's output or temp folder)"
                        )
                    );
                }
                for f in files {
                    println!("  {f}");
                }
                for w in &why {
                    eprintln!("kawaribanko: {w}");
                }
                if ok {
                    println!("{}", t!("kawaribanko: 生成が終わった", "kawaribanko: the generation finished"));
                    return 0;
                }
                eprintln!("{}", t!("kawaribanko: 生成が失敗した", "kawaribanko: the generation failed"));
                return 1;
            }
        }
        // Not finished: it should be in the queue. A restarted ComfyUI forgets it.
        match comfy.queue() {
            Some(q) if q.running.iter().chain(&q.pending).any(|p| p == id) => {
                missing = 0;
                seen = true;
            }
            // Gone only when the history was read too and did not have it.
            Some(_) if history.is_ok() => {
                missing += 1;
                if missing >= 5 {
                    eprintln!(
                        "{}",
                        t!(
                            "kawaribanko: {id} がキューにも履歴にもない（ComfyUIが立ち上げ直された？）",
                            "kawaribanko: {id} is neither in the queue nor in the history (was ComfyUI restarted?)"
                        )
                    );
                    return 1;
                }
            }
            _ => {}
        }
        if seen {
            unseen_since = None;
        } else if unseen_since.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(120) {
            eprintln!(
                "{}",
                t!(
                    "kawaribanko: 2分のあいだ {id} の様子が分からないので、見るのをやめる",
                    "kawaribanko: nothing known of {id} for 2 minutes; no longer watching it"
                )
            );
            return 1;
        }
        std::thread::sleep(Duration::from_millis(700));
    }
}

/// Stops this prompt only: out of the queue if waiting, interrupted if it is the one running.
/// Keeps at it until the prompt has left the queue, so the turn is not handed on while it
/// still runs. `/interrupt` carries the prompt_id, and a recent ComfyUI stops only that prompt.
/// An old one stops whatever runs: ours may end between our look and the interrupt, and the
/// next one be stopped. There ours is not interrupted but waited for, however long it takes.
fn stop(comfy: &Comfy, id: &str) {
    let version = comfy
        .get("/system_stats")
        .ok()
        .and_then(|s| s["system"]["comfyui_version"].as_str().map(str::to_string))
        .unwrap_or_default();
    let by_id = interrupts_by_id(&version);
    let mut deadline = Instant::now() + Duration::from_secs(30);
    let mut said = false;
    while Instant::now() < deadline {
        let Some(q) = comfy.queue() else {
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };
        if q.pending.iter().any(|p| p == id) {
            let _ = comfy.post("/queue", &json!({ "delete": [id] }));
            if !said {
                println!("{}", t!("kawaribanko: キューから {id} を外す", "kawaribanko: taking {id} out of the queue"));
            }
        } else if q.running.iter().any(|p| p == id) {
            if by_id {
                let _ = comfy.post("/interrupt", &json!({ "prompt_id": id }));
                if !said {
                    println!(
                        "{}",
                        t!("kawaribanko: 走っている {id} を止める", "kawaribanko: interrupting {id}, which is running")
                    );
                }
            } else {
                if !said {
                    let v = if version.is_empty() {
                        t!("版が分からない", "version unknown")
                    } else {
                        t!("版 {version}", "version {version}")
                    };
                    println!(
                        "{}",
                        t!(
                            "kawaribanko: このComfyUI（{v}）は止める相手を選べず、ほかの生成を止めかねないので、{id} は止めずに終わるまで待つ",
                            "kawaribanko: this ComfyUI ({v}) cannot interrupt one prompt alone and might stop others, so {id} is left to finish"
                        )
                    );
                }
                // Seen running: keep waiting as long as it is there.
                deadline = Instant::now() + Duration::from_secs(30);
            }
        } else {
            if said {
                println!("{}", t!("kawaribanko: {id} はキューを出た", "kawaribanko: {id} has left the queue"));
            }
            return;
        }
        said = true;
        std::thread::sleep(Duration::from_millis(500));
    }
    eprintln!(
        "{}",
        t!(
            "kawaribanko: 30秒たっても {id} がキューに残っている",
            "kawaribanko: {id} is still in the queue after 30 seconds"
        )
    );
}

/// `kwb-comfy __free --host H --port N`: the release command of a ComfyUI holder.
pub fn free_main(args: &[std::ffi::OsString]) -> i32 {
    let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let (mut host, mut port) = ("127.0.0.1".to_string(), None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--host" => host = it.next().cloned().unwrap_or_default(),
            "--port" => port = it.next().and_then(|p| p.parse::<u16>().ok()),
            _ => port = None,
        }
    }
    let Some(port) = port else {
        eprintln!("usage: kwb-comfy __free --host HOST --port PORT");
        return 2;
    };
    free_if_alone(&Comfy { host, port });
    0
}

/// The whole card's VRAM in use (MiB), read now. With `KAWARIBANKO_FAKE_GPU` (tests), the second
/// field of that file, as the daemon reads it.
/// One reading of the memory in use from `program`, given up after 5 seconds (a driver stuck
/// after sleep would otherwise hold the next job up to the supervisor's limit).
fn smi_memory(program: &str) -> Option<String> {
    use std::io::Read;
    let mut child = std::process::Command::new(program)
        .args(["--query-gpu=memory.used", "--format=csv,noheader,nounits"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let until = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < until => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    Some(out.lines().next()?.trim().to_string()).filter(|l| !l.is_empty())
}

fn vram_used() -> Option<i64> {
    let text = match std::env::var_os("KAWARIBANKO_FAKE_GPU").filter(|v| !v.is_empty()) {
        Some(fake) => std::fs::read_to_string(fake).ok()?.split(',').nth(1)?.trim().to_string(),
        None => ["nvidia-smi", "/usr/lib/wsl/lib/nvidia-smi"].into_iter().find_map(smi_memory)?,
    };
    text.parse::<f64>().ok().map(|v| v as i64)
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("the system gives no random bytes");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// Unloads the models when nothing else runs or waits on this port, and waits a little for the
/// VRAM to go down, so the next job starts on an empty card.
fn free_if_alone(comfy: &Comfy) {
    match comfy.queue() {
        Some(q) if q.running.is_empty() && q.pending.is_empty() => {}
        Some(_) => {
            println!(
                "{}",
                t!(
                    "kawaribanko: ほかの生成が走っているか待っているので、/free はしない",
                    "kawaribanko: other generations run or wait there, so no /free"
                )
            );
            return;
        }
        None => return,
    }
    let before = vram_used();
    if comfy.post("/free", &json!({ "unload_models": true, "free_memory": true })).is_err() {
        eprintln!("{}", t!("kawaribanko: /free が通らなかった", "kawaribanko: /free did not go through"));
        return;
    }
    let Some(before) = before else { return };
    // The models leave the card over a few seconds, so wait until the reading stops falling.
    // ComfyUI unloads only once its queue is empty: if a generation came in, it goes first.
    let deadline = Instant::now() + Duration::from_secs(15);
    let (mut last, mut steady) = (before, 0);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
        if comfy.queue().is_some_and(|q| !q.running.is_empty() || !q.pending.is_empty()) {
            println!(
                "{}",
                t!(
                    "kawaribanko: /free のあとにほかの生成が来た。モデルはその生成が終わってから下ろされる",
                    "kawaribanko: another generation came in after /free; the models are unloaded once it ends"
                )
            );
            return;
        }
        let Some(now) = vram_used() else { continue };
        // Done once it stops falling, whether it fell or not: a ComfyUI with nothing loaded has
        // nothing to wait for.
        if now + 64 < last {
            steady = 0;
        } else {
            steady += 1;
            if steady >= 3 {
                break;
            }
        }
        last = last.min(now);
    }
    if last < before - 256 {
        println!(
            "{}",
            t!(
                "kawaribanko: モデルを下ろした（VRAM {before} → {last} MiB）",
                "kawaribanko: models unloaded (VRAM {before} → {last} MiB)"
            )
        );
    } else {
        // The reading is the whole card's: what it holds need not be this ComfyUI's.
        println!(
            "{}",
            t!(
                "kawaribanko: このComfyUIから下ろすものはなかった（カード全体の VRAM は {before} MiB）",
                "kawaribanko: nothing to unload from this ComfyUI (the whole card's VRAM is {before} MiB)"
            )
        );
    }
}

/// The steps of the node that is working, and the time left for it from how fast its steps went.
/// The first step is not timed: it also holds the loading of the model.
#[derive(Default)]
struct Steps {
    node: Option<String>,
    first: Option<(Instant, u64)>,
    last: Option<u64>,
}

impl Steps {
    /// A line for the log when the step changed. The daemon reads the last one for the time left.
    fn see(&mut self, node: &str, name: &str, value: u64, max: u64, now: Instant) -> Option<String> {
        if self.node.as_deref() != Some(node) {
            *self = Steps { node: Some(node.to_string()), ..Steps::default() };
        }
        if self.last == Some(value) || max < 2 {
            return None;
        }
        self.last = Some(value);
        let left = match self.first {
            None => {
                self.first = Some((now, value));
                None
            }
            Some((t0, v0)) if value > v0 => {
                let each = now.duration_since(t0).as_secs_f64() / (value - v0) as f64;
                Some(each * max.saturating_sub(value) as f64)
            }
            Some(_) => None,
        };
        // The daemon reads this line for the time left (both languages).
        let left = left.map(|l| l.round() as u64);
        Some(match left {
            Some(l) => t!(
                "kawaribanko: 進み {value}/{max}（{name}）、残り約{l}秒",
                "kawaribanko: progress {value}/{max} ({name}), about {l}s left"
            ),
            None => t!("kawaribanko: 進み {value}/{max}（{name}）", "kawaribanko: progress {value}/{max} ({name})"),
        })
    }
}

/// Prints the steps ComfyUI reports for this client, from a thread, until the socket closes.
/// Without the socket (an old ComfyUI, a proxy) the job runs the same, only without them.
/// Returns when the last step was seen.
fn follow_progress(comfy: &Comfy, client: &str, prompt: &Value) -> Arc<Mutex<Option<Instant>>> {
    let last = Arc::new(Mutex::new(None));
    let path = format!("/ws?clientId={client}");
    let Ok(mut ws) = crate::ws::Ws::connect(&comfy.host, comfy.port, &path, Duration::from_secs(5)) else {
        return last;
    };
    let prompt = prompt.clone();
    let last_step = last.clone();
    std::thread::spawn(move || {
        let mut steps = Steps::default();
        while let Ok(Some(text)) = ws.next_text() {
            let Ok(m) = serde_json::from_str::<Value>(&text) else { continue };
            if m.get("type").and_then(Value::as_str) != Some("progress") {
                continue;
            }
            let d = &m["data"];
            let (Some(value), Some(max)) = (d["value"].as_u64(), d["max"].as_u64()) else { continue };
            let node = d["node"].as_str().unwrap_or("");
            let name = prompt.get(node).and_then(|n| n["class_type"].as_str()).unwrap_or(node);
            if let Some(line) = steps.see(node, name, value, max, Instant::now()) {
                println!("{line}");
                *last_step.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            }
        }
    });
    last
}

/// What ComfyUI's refusal says, one line per broken input: the message and each node's errors.
fn refusal_words(v: &Value) -> Vec<String> {
    let text = |e: &Value, k: &str| e.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let mut words = Vec::new();
    if let Some(e) = v.get("error") {
        let m = text(e, "message");
        if !m.is_empty() {
            words.push(m);
        }
    }
    if let Some(nodes) = v.get("node_errors").and_then(Value::as_object) {
        for (id, n) in nodes {
            let class = text(n, "class_type");
            for e in n.get("errors").and_then(Value::as_array).into_iter().flatten() {
                let d = text(e, "details");
                let m = text(e, "message");
                words.push(format!("{class} ({id}): {}", if d.is_empty() { m } else { d }));
            }
        }
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_time_the_rest_from_the_second_step() {
        let t = Instant::now();
        let mut s = Steps::default();
        assert_eq!(
            s.see("64", "KSampler", 1, 8, t),
            Some(t!("kawaribanko: 進み 1/8（KSampler）", "kawaribanko: progress 1/8 (KSampler)"))
        );
        assert_eq!(s.see("64", "KSampler", 1, 8, t), None);
        let at = t + Duration::from_secs(2);
        assert_eq!(
            s.see("64", "KSampler", 3, 8, at),
            Some(t!(
                "kawaribanko: 進み 3/8（KSampler）、残り約5秒",
                "kawaribanko: progress 3/8 (KSampler), about 5s left"
            ))
        );
        // Another node starts over; one-step nodes say nothing.
        assert_eq!(s.see("9", "VAEDecode", 1, 1, at), None);
        assert_eq!(
            s.see("70", "Upscale", 2, 4, at),
            Some(t!("kawaribanko: 進み 2/4（Upscale）", "kawaribanko: progress 2/4 (Upscale)"))
        );
    }

    #[test]
    fn a_refusal_reads_as_lines() {
        let v = json!({"error": {"message": "Prompt outputs failed validation"},
            "node_errors": {"37": {"class_type": "UNETLoader", "errors": [
                {"message": "Value not in list", "details": "unet_name: 'x' not in (list of length 56)"}]}}});
        assert_eq!(
            refusal_words(&v),
            vec![
                "Prompt outputs failed validation".to_string(),
                "UNETLoader (37): unet_name: 'x' not in (list of length 56)".to_string(),
            ]
        );
        assert!(refusal_words(&json!("odd")).is_empty());
    }

    #[test]
    fn interrupting_by_prompt_id_came_with_0_3_57() {
        assert!(interrupts_by_id("0.48.0"));
        assert!(interrupts_by_id("0.3.57"));
        assert!(interrupts_by_id("v1.2"));
        assert!(!interrupts_by_id("0.3.56"));
        assert!(!interrupts_by_id(""));
        assert!(!interrupts_by_id("nightly"));
    }

    #[test]
    fn only_the_api_format_is_sent() {
        assert!(prompt_of(&json!({"nodes": [], "links": []})).is_err());
        assert!(prompt_of(&json!({})).is_err());
        let api = json!({"3": {"class_type": "KSampler", "inputs": {}}});
        assert_eq!(prompt_of(&api).unwrap(), api);
        assert_eq!(prompt_of(&json!({ "prompt": api })).unwrap(), api);
    }

    #[test]
    fn a_lost_send_is_found_by_its_mark_in_the_queue_or_the_history() {
        let q = json!({"queue_running": [[1, "a", {}, {"kawaribanko": "m1"}, []]],
                       "queue_pending": [[2, "b", {}, {"kawaribanko": "m2"}, []]]});
        let h = json!({"c": {"prompt": [0, "c", {}, {"kawaribanko": "m3"}, []]}});
        assert_eq!(find_by_mark(&q, &h, "m2").as_deref(), Some("b"));
        assert_eq!(find_by_mark(&q, &h, "m3").as_deref(), Some("c"));
        assert_eq!(find_by_mark(&q, &h, "m9"), None);
        let q = queue_of(&q).unwrap();
        assert_eq!((q.running, q.pending), (vec!["a".to_string()], vec!["b".to_string()]));
    }

    #[test]
    fn a_finished_prompt_tells_its_files_and_its_error() {
        let h = json!({"p": {"status": {"status_str": "success", "completed": true},
            "outputs": {"9": {"images": [{"filename": "a.png", "subfolder": "x", "type": "output"}]}}}});
        assert_eq!(finished(&h, "p"), Some((true, vec!["output/x/a.png".to_string()], vec![])));
        let h = json!({"p": {"status": {"status_str": "error", "completed": false, "messages": [
            ["execution_error", {"node_id": "4", "node_type": "CheckpointLoader", "exception_message": "no file\n"}]]},
            "outputs": {}}});
        assert_eq!(finished(&h, "p"), Some((false, vec![], vec!["CheckpointLoader (4): no file".to_string()])));
        assert_eq!(finished(&json!({}), "p"), None);
    }
}
