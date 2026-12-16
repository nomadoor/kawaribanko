//! The daemon: one per PC. It keeps the queue in SQLite, starts jobs when it is their turn,
//! watches them to the end, and answers the CLI (and later the Windows widget) over HTTP.
//!
//! Every job gets a random token that is written to the database before the job is launched and
//! passed to it as KAWARIBANKO_JOB. Children inherit it, so the job's processes are found by that
//! token wherever they move (another session, another process group), a crash between writing
//! and launching cannot lose a job, and a reused PID is never mistaken for one. The process the
//! daemon launched (the leader) is also watched by its PID and start time, so a job that rebuilds
//! its environment keeps the turn while its leader lives. The turn is returned only after two
//! scans in a row find neither the leader nor a process with the token. A restarted daemon issues
//! no new turn until it has matched the jobs in the database with what is really running.
//!
//! Only one daemon may run per user: it holds a lock outside its state folder. Requests must
//! carry the secret from `<home>/token`, which only the owner can read, and must not come from a
//! browser.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{DirBuilder, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kawaribanko_proto::{
    state_words, Estimate, Gpu, GpuState, GpuUser, JobDetail, JobView, QueuedJob, RunningJob, Status, CLIENT_HEADER,
};
use rusqlite::params;
use serde_json::{json, Map, Value};

use crate::estimate::{estimate, remaining, written_after_steps, written_fraction, written_left, Pace};
use crate::gpu::{gpu_users, read_sample, OutsideDetector, Sample};
use crate::http::{self, Request};
use crate::order::{next_to_start, order, patience, Waiting};
use crate::procs::{carries_token, cpu_seconds, describe_process, descendants, job_processes, process_start, signal_process, JOB_ENV};
use crate::store::{random_hex, Job, Store, MAX_ETA};

const AGING_S: f64 = 600.0;
/// CPU a job's leftovers may use (cores, on average) and still count as only waiting.
const LEFT_CPU: f64 = 0.05;
const EMPTY_SCANS_TO_END: u32 = 2;
const KEEP_LOGS_DAYS: f64 = 14.0;
/// VRAM (MiB) a job may leave held after it before the one who queued it is told.
const LEFT_MIB: i64 = 1024;

// --- places -----------------------------------------------------------------------------------

/// HOME, or the home in the user database when HOME is not set (a bare cron job, say).
fn user_home() -> PathBuf {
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
    die("kawaribanko: HOME is not set and the user database has no home for this user".into())
}

fn expand(path: &str) -> PathBuf {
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

pub fn port() -> u16 {
    std::env::var("KAWARIBANKO_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(7419)
}

/// Outside the state folder, so a second daemon with another home or port still collides; in a
/// folder only the owner can write, so nobody else can take it first (not /tmp); and the same
/// path whatever the environment (not XDG_RUNTIME_DIR, which a cron job or `wsl.exe -e` may
/// lack), or two daemons could each hold "the" lock.
pub fn lock_path() -> PathBuf {
    match std::env::var_os("KAWARIBANKO_LOCK").filter(|v| !v.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => user_home().join(".local/state/kawaribanko.lock"),
    }
}

/// A line for daemon.log; a failure to write it (a full disk) is ignored, never a panic.
fn say(line: &str) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn die(msg: String) -> ! {
    eprintln!("{msg}");
    std::process::exit(1)
}

fn uid() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

/// Open the lock file, making its folder if needed, refusing a folder others can write to and a
/// symlink in the file's place.
pub fn open_lock(path: &Path) -> std::fs::File {
    let parent = path.parent().unwrap_or(Path::new("/"));
    let _ = DirBuilder::new().recursive(true).mode(0o700).create(parent);
    match std::fs::metadata(parent) {
        Ok(m) if m.uid() == uid() && m.mode() & 0o022 == 0 => {}
        _ => die(format!("kawaribanko: {} must be yours and not writable by others", parent.display())),
    }
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .unwrap_or_else(|e| die(format!("kawaribanko: cannot open the lock {}: {e}", path.display())))
}

pub fn prepare_home(path: &Path) {
    // Two first runs at once both get here; the second finds the folder made.
    let _ = DirBuilder::new().recursive(true).mode(0o700).create(path);
    let m =
        std::fs::metadata(path).unwrap_or_else(|e| die(format!("kawaribanko: cannot make {}: {e}", path.display())));
    if !m.is_dir() {
        die(format!("kawaribanko: {} is not a folder", path.display()));
    }
    if m.uid() != uid() || m.mode() & 0o077 != 0 {
        die(format!(
            "kawaribanko: {} must be yours and closed to others (chmod 700); it holds job environments",
            path.display()
        ));
    }
}

/// The secret as written in `<home>/token`. Opened without following a link and without
/// blocking (a FIFO in its place must not hang the reader), and read only if it is a regular file.
pub fn read_token(home: &Path) -> std::io::Result<String> {
    Ok(open_token(home)?.0)
}

/// The value, and whether the file is the owner's alone.
fn open_token(home: &Path) -> std::io::Result<(String, bool)> {
    use std::io::Read;
    let mut f =
        OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(home.join("token"))?;
    let m = f.metadata()?;
    if !m.file_type().is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "token is not a regular file"));
    }
    let mine = m.uid() == uid() && m.mode() & 0o077 == 0;
    let mut raw = Vec::new();
    f.by_ref().take(1024).read_to_end(&mut raw)?;
    Ok((String::from_utf8_lossy(&raw).trim().to_string(), mine))
}

pub fn valid_secret(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

/// The owner's secret. It appears whole or not at all: written to a temporary file, then renamed
/// into place. A missing, empty or damaged file (a crash, a hand edit) is replaced.
pub fn ensure_token(home: &Path) -> std::io::Result<String> {
    if let Ok((value, true)) = open_token(home) {
        if valid_secret(&value) {
            return Ok(value);
        }
    }
    let tmp = home.join(format!("token.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp); // a leftover with other permissions is not reused
    {
        let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        std::io::Write::write_all(&mut f, random_hex(32).as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, home.join("token"))?;
    match open_token(home)? {
        (value, true) if valid_secret(&value) => Ok(value),
        _ => Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "the new token did not read back as written")),
    }
}

// --- time ---------------------------------------------------------------------------------------

/// The end of a log (a log can be gigabytes) and when it was last written.
fn log_tail(path: &str) -> Option<(String, f64)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let meta = f.metadata().ok()?;
    f.seek(SeekFrom::Start(meta.len().saturating_sub(4096))).ok()?;
    let mut tail = Vec::new();
    f.read_to_end(&mut tail).ok()?;
    let written = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64();
    Some((String::from_utf8_lossy(&tail).into_owned(), written))
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Seconds on a clock that never jumps (unlike the wall clock after sleep).
fn mono() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

// --- errors -------------------------------------------------------------------------------------

#[derive(Debug)]
pub enum Error {
    /// The request was wrong: 400.
    Bad(String),
    Db(rusqlite::Error),
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Db(e)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Error::Bad(m) => write!(f, "{m}"),
            Error::Db(e) => write!(f, "database: {e}"),
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

fn bad<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::Bad(msg.into()))
}

/// What a value counts as in a yes/no field: null, false, 0, "" and empty lists are no.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// A string field that may be absent or null.
fn opt_str<'a>(body: &'a Map<String, Value>, field: &str) -> Result<Option<&'a str>> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => bad(format!("{field} must be a string")),
    }
}

fn eta_of(v: Option<&Value>) -> Result<Option<f64>> {
    let msg = format!("eta must be a number of seconds from 0 to {MAX_ETA:.0}");
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => match n.as_f64() {
            Some(x) if x.is_finite() && (0.0..=MAX_ETA).contains(&x) => Ok(Some(x)),
            _ => bad(msg),
        },
        Some(_) => bad(msg),
    }
}

// --- the daemon ---------------------------------------------------------------------------------

pub struct Config {
    pub home: PathBuf,
    pub tick: f64,
    pub high: i64,
    pub stop_after: u32,
    pub resume_after: u32,
    /// Seconds without a fresh GPU reading before it reads as unmeasurable.
    pub stale_after: f64,
    /// The umask jobs get: the caller's, not the daemon's own 077.
    pub user_umask: u32,
    /// Seconds the GPU stays quiet after a job's command ended, with only what it started left
    /// running, before the job gives its turn back and leaves those running.
    pub left_quiet: f64,
}

fn setting<T: std::str::FromStr>(name: &str, default: T) -> T {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => {
            v.trim().parse().unwrap_or_else(|_| die(format!("kawaribanko: {name}={v} is not a valid value")))
        }
        _ => default,
    }
}

impl Config {
    pub fn from_env() -> Config {
        let cfg = Config {
            home: home(),
            tick: setting("KAWARIBANKO_TICK", 1.0),
            high: setting("KAWARIBANKO_HIGH", 20),
            stop_after: setting("KAWARIBANKO_STOP_AFTER", 5),
            resume_after: setting("KAWARIBANKO_RESUME_AFTER", 10),
            stale_after: setting("KAWARIBANKO_STALE", 10.0),
            user_umask: 0o022,
            left_quiet: setting("KAWARIBANKO_LEFT_QUIET", 600.0),
        };
        // A bad value must stop the start, not kill the watching threads later.
        let sane = cfg.tick.is_finite()
            && (0.001..=3600.0).contains(&cfg.tick)
            && cfg.stale_after.is_finite()
            && cfg.stale_after >= 0.0
            && (0..=100).contains(&cfg.high)
            && cfg.stop_after >= 1
            && cfg.resume_after >= 1
            && cfg.left_quiet.is_finite()
            && cfg.left_quiet >= 0.0;
        if !sane {
            die("kawaribanko: KAWARIBANKO_TICK, _STALE, _HIGH, _STOP_AFTER, _RESUME_AFTER or _LEFT_QUIET is out of range".into());
        }
        cfg
    }
}

/// The latest GPU reading: its number, the sample, and when reading it began and finished
/// (monotonic seconds).
#[derive(Clone, Copy)]
pub struct Reading {
    pub number: u64,
    pub sample: Option<Sample>,
    pub began: f64,
    pub finished: f64,
}

/// Everything the daemon decides about, behind one lock.
pub struct Core {
    pub cfg: Config,
    pub store: Store,
    pub detector: OutsideDetector,
    procs: HashMap<i64, Child>,
    exit_codes: HashMap<i64, i32>,
    empty_scans: HashMap<i64, u32>,
    /// When a job's processes were first found gone, and whether it had been told to stop by then.
    gone_at: HashMap<i64, (f64, bool)>,
    /// The lowest VRAM read while each job ran (MiB), for a job that ran alone.
    vram_low: HashMap<i64, i64>,
    /// Jobs that ran beside another of ours: what is left after them may be the other's.
    crowded: HashSet<i64>,
    /// Since when the GPU has been quiet while a job's command was over and only what it started
    /// still ran (monotonic), and the CPU seconds those had used by then.
    quiet_since: HashMap<i64, (f64, f64)>,
    /// Supervisors of jobs that gave their turn back while what they started still runs: reaped
    /// once those end, so none stays a zombie of the daemon.
    let_go: Vec<Child>,
    /// A quiet reading came after our last job ended (or our own load hides it): the next may go.
    looked: bool,
    sample: Option<Sample>,
    /// The number of the last reading given to the detector.
    fed: u64,
    /// When one of our jobs last ended (monotonic).
    last_end: f64,
    reconciled: bool,
    tidied: f64,
    /// For each running job, the last progress line in its log and when it was first seen there:
    /// the time left counts down from then. The log's own time moves with every later line.
    progress_seen: std::cell::RefCell<HashMap<i64, (String, f64)>>,
    /// Per running job, the pace of the progress its log shows.
    progress_pace: std::cell::RefCell<HashMap<i64, Pace>>,
}

type Ordered = (Vec<i64>, HashMap<i64, Job>, HashMap<i64, Estimate>);

impl Core {
    pub fn new(cfg: Config) -> std::result::Result<Core, String> {
        let store = Store::open(&cfg.home.join("kawaribanko.db")).map_err(|e| format!("database: {e}"))?;
        let logs = cfg.home.join("logs");
        if let Err(e) = DirBuilder::new().mode(0o700).create(&logs) {
            if !logs.is_dir() {
                return Err(format!("cannot make {}: {e}", logs.display()));
            }
        }
        Ok(Core {
            detector: OutsideDetector::new(cfg.high, cfg.stop_after, cfg.resume_after),
            cfg,
            store,
            procs: HashMap::new(),
            exit_codes: HashMap::new(),
            empty_scans: HashMap::new(),
            gone_at: HashMap::new(),
            vram_low: HashMap::new(),
            crowded: HashSet::new(),
            quiet_since: HashMap::new(),
            let_go: Vec::new(),
            looked: true,
            progress_seen: Default::default(),
            progress_pace: Default::default(),
            sample: None,
            fed: 0,
            last_end: f64::NEG_INFINITY,
            reconciled: false,
            tidied: f64::NEG_INFINITY,
        })
    }

    // --- jobs -----------------------------------------------------------------------------------

    pub fn submit(&mut self, body: &Map<String, Value>) -> Result<i64> {
        let cmd: Vec<String> = match body.get("cmd") {
            Some(Value::Array(a)) if !a.is_empty() && a.iter().all(Value::is_string) => {
                a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()
            }
            _ => return bad("cmd must be a non-empty list of strings"),
        };
        let env: Map<String, Value> = match body.get("env") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(o)) if o.iter().all(|(k, v)| v.is_string() && !k.is_empty() && !k.contains('=')) => {
                o.clone()
            }
            _ => return bad("env must map names (no '=') to strings"),
        };
        let cwd = opt_str(body, "cwd")?;
        let label = opt_str(body, "label")?;
        let key = opt_str(body, "key")?;
        let session = opt_str(body, "session")?;
        let uses = opt_str(body, "uses")?.filter(|u| !u.is_empty());
        if let Some(u) = uses {
            holder_name(u)?;
        }
        let serve = opt_str(body, "serve")?.filter(|n| !n.is_empty());
        let ready = opt_str(body, "ready")?.filter(|r| !r.trim().is_empty());
        if let Some(n) = serve {
            holder_name(n)?;
        }
        let submit_id = opt_str(body, "submit_id")?.filter(|s| !s.is_empty());
        let texts = cmd
            .iter()
            .map(String::as_str)
            .chain(env.iter().flat_map(|(k, v)| [k.as_str(), v.as_str().unwrap_or("")]))
            .chain([cwd, label, key, session, serve, ready].into_iter().flatten());
        if texts.into_iter().any(|t| t.contains('\0')) {
            return bad("NUL characters are not allowed");
        }
        let eta = eta_of(body.get("eta"))?;
        let after = match body.get("after") {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) if n.is_i64() => n.as_i64(),
            Some(_) => return bad("after must be a job number"),
        };
        if let Some(sid) = submit_id {
            let found = self.store.ids("SELECT id FROM jobs WHERE submit_id=?", [sid])?;
            if let Some(&id) = found.first() {
                return Ok(id); // a resent request: same job
            }
        }
        if let Some(a) = after {
            if self.store.job(a)?.is_none() {
                return bad(format!("no job #{a} to come after"));
            }
        }
        if let Some(n) = serve {
            let same = self
                .store
                .ids("SELECT id FROM jobs WHERE serve=? AND state IN ('queued','starting','running','serving')", [n])?;
            if let Some(other) = same.first() {
                return bad(format!("{n} is already #{other}"));
            }
            if self.registered()?.contains_key(n) {
                return bad(format!("{n} is already a holder (kwb holder {n} --remove first)"));
            }
        }
        let joined = cmd.join(" ");
        let key = key.filter(|k| !k.is_empty()).or(label.filter(|l| !l.is_empty())).unwrap_or(&joined);
        let cwd = cwd.filter(|c| !c.is_empty()).unwrap_or("/");
        // Bringing a server up loads its models: never beside another job.
        let light = truthy(body.get("light")) && serve.is_none();
        let id = self.store.tx(|s| {
            s.exec(
                "INSERT INTO jobs(submit_id, token, label, key, cmd, cwd, env, session, light, after, eta_declared,
                 uses, serve, ready, state, submitted_at) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?, 'queued', ?)",
                params![
                    submit_id,
                    random_hex(16),
                    label,
                    key,
                    json!(cmd).to_string(),
                    cwd,
                    Value::Object(env.clone()).to_string(),
                    session,
                    light as i64,
                    after,
                    eta,
                    uses,
                    serve,
                    ready,
                    now()
                ],
            )?;
            let id = s.db.last_insert_rowid();
            s.bump_version()?;
            Ok(id)
        })?;
        Ok(id)
    }

    pub fn job(&self, id: i64) -> Result<Option<JobDetail>> {
        Ok(self.store.job(id)?.map(|j| {
            let left = if self.main_over(&j).is_some() { Self::left_running(&j) } else { Vec::new() };
            let main = self.main_over(&j).filter(|_| !left.is_empty());
            JobDetail {
            id: j.id,
            label: j.label,
            key: j.key,
            cmd: j.cmd,
            cwd: j.cwd,
            session: j.session,
            light: j.light,
            after: j.after,
            eta_declared: j.eta_declared,
            state: j.state,
            submitted_at: j.submitted_at,
            started_at: j.started_at,
            ended_at: j.ended_at,
            exit_code: j.exit_code,
            pid: j.pid,
            cancel: j.cancel,
            log: j.log,
            reason: j.reason,
            serve: j.serve,
            vram_left: j.vram_left,
            main_ended: main.map(|(_, at)| at),
            left,
        }}))
    }

    /// "cancelled" (it was waiting), "stopping" (signalled), "running" (it started and only the
    /// waiting was to be undone), "ended" (already over) or "missing". `force` sends SIGKILL
    /// instead of SIGTERM, now and on every later scan.
    pub fn cancel(&mut self, id: i64, reason: Option<&str>, force: bool, if_queued: bool) -> Result<&'static str> {
        let Some(job) = self.store.job(id)? else { return Ok("missing") };
        match job.state.as_str() {
            "queued" => {
                self.store.tx(|s| {
                    s.exec(
                        "UPDATE jobs SET state='cancelled', ended_at=?, reason=?, env='{}' WHERE id=?",
                        params![now(), reason, id],
                    )?;
                    s.bump_version()
                })?;
                Ok("cancelled")
            }
            // The caller only wanted it out of the queue; it has started.
            "starting" | "running" | "serving" if if_queued => Ok("running"),
            // Its processes are gone; it is being written down as it ended.
            "starting" | "running" | "serving" if self.gone_at.contains_key(&id) => Ok("ended"),
            "starting" | "running" | "serving" => {
                self.store.exec(
                    "UPDATE jobs SET cancel=MAX(cancel, ?), reason=COALESCE(reason, ?) WHERE id=?",
                    params![if force { 2 } else { 1 }, reason, id],
                )?;
                self.terminate(id)?;
                Ok("stopping")
            }
            _ => Ok("ended"),
        }
    }

    /// SIGTERM to every process of the job, wherever it moved. Sent again on every scan while the
    /// job lives, so children started later (or after a restart) get it too.
    fn terminate(&mut self, id: i64) -> Result<()> {
        let Some(job) = self.store.job(id)? else { return Ok(()) };
        let sig = if job.cancel >= 2 { libc::SIGKILL } else { libc::SIGTERM };
        let leader = job.pid.filter(|_| job.leader_alive_by_pid()).map(|p| p as i32);
        let token = job.token.clone();
        let leader_start = job.pid_start.clone();
        let is_job = |p: i32| {
            carries_token(p, &token)
                || (Some(p) == leader && process_start(p).is_some() && process_start(p) == leader_start)
        };
        let mut roots: HashSet<i32> = job_processes(&token).into_iter().collect();
        roots.extend(leader);
        // Each root's descendants first, deepest first: children that dropped the token are found
        // only through their parents. With SIGKILL the supervisor, while it still has live
        // descendants, is spared this round: as a subreaper it keeps collecting orphans until the
        // tree is gone, and a later scan kills what is left. Any other root goes now, or a loop
        // that keeps starting children would never be killed; its orphans go to the supervisor.
        // With the supervisor not known, every root with live descendants is spared, as before.
        let mut spared = HashSet::new();
        let mut seen = HashSet::new();
        for &root in &roots {
            let under: Vec<(i32, Option<String>)> = descendants(root);
            for (pid, started) in &under {
                let Some(started) = started else { continue };
                if roots.contains(pid) || !seen.insert(*pid) {
                    continue; // roots get theirs below
                }
                signal_process(*pid, sig, |p| process_start(p).as_ref() == Some(started));
            }
            if sig == libc::SIGKILL
                && (leader.is_none() || leader == Some(root))
                && under.iter().any(|(_, s)| s.is_some())
            {
                spared.insert(root);
            }
        }
        for &pid in roots.difference(&spared) {
            signal_process(pid, sig, is_job); // once per process
        }
        Ok(())
    }

    fn leader_alive(&mut self, job: &Job) -> bool {
        match self.procs.get_mut(&job.id) {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => job.leader_alive_by_pid(),
        }
    }

    fn exit_file(&self, id: i64) -> PathBuf {
        self.cfg.home.join("logs").join(format!("{id}.exit"))
    }

    /// What lets a server of `kwb serve` go: stopping job `id`, through this daemon (the release
    /// runs with the next job's environment, which may name no home or another).
    fn serve_release(&self, id: i64) -> Vec<String> {
        vec![crate::cli::me(), "__unserve".into(), id.to_string(), self.cfg.home.to_string_lossy().into_owned()]
    }

    /// Where the supervisor of a `kwb serve` job says its server is ready.
    fn ready_file(&self, id: i64) -> PathBuf {
        self.cfg.home.join("logs").join(format!("{id}.ready"))
    }

    fn main_file(&self, id: i64) -> PathBuf {
        self.cfg.home.join("logs").join(format!("{id}.main"))
    }

    /// The command's own exit code and when it ended (epoch seconds), once it ended while what it
    /// started still runs.
    fn main_ended(&self, id: i64) -> Option<(i32, f64)> {
        let file = self.main_file(id);
        let code = std::fs::read_to_string(&file).ok()?.trim().parse().ok()?;
        let at = std::fs::metadata(&file).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some((code, at.as_secs_f64()))
    }

    /// What a job whose command is over still has running, besides its supervisor: by its mark,
    /// and under its supervisor for what dropped the mark (`env -i`).
    fn left_pids(job: &Job) -> Vec<i32> {
        let mut pids = job_processes(&job.token);
        if job.leader_alive_by_pid() {
            let shim = job.pid.expect("alive means known") as i32;
            // Not zombies: nothing runs in them.
            pids.extend(descendants(shim).into_iter().filter(|(_, start)| start.is_some()).map(|(p, _)| p));
            pids.retain(|&p| p != shim);
        }
        pids.sort_unstable();
        pids.dedup();
        pids
    }

    fn left_running(job: &Job) -> Vec<String> {
        Self::left_pids(job).into_iter().map(describe_process).collect()
    }

    /// The command of a job that may still give its turn back early: over, with what it started
    /// still running. Not a server (it is meant to stay) nor a job being stopped.
    fn main_over(&self, job: &Job) -> Option<(i32, f64)> {
        (job.state == "running" && job.serve.is_none() && job.cancel == 0).then(|| self.main_ended(job.id)).flatten()
    }

    /// The command ended, and since then the GPU has stayed quiet and what it started has hardly
    /// used the CPU either: those are no work, only something left waiting (a runner, a
    /// connection). The job gives its turn back and leaves them running; if they take the GPU
    /// later, that is work outside the window, as anyone's. Work in a CPU stage (preparing data,
    /// downloading) uses the CPU, and keeps the turn.
    fn maybe_let_go(&mut self, job: &Job, latest: &impl Fn() -> Reading) -> Result<()> {
        let id = job.id;
        let Some((code, at)) = self.main_over(job) else {
            self.quiet_since.remove(&id);
            return Ok(());
        };
        let reading = latest();
        let quiet = mono() - reading.finished <= self.cfg.stale_after
            && reading.sample.is_some_and(|s| self.detector.quiet(&s));
        if !quiet {
            self.quiet_since.remove(&id);
            return Ok(());
        }
        let pids = Self::left_pids(job);
        // With the supervisor: what ends is reaped by it or by one still here, and counted on. A
        // zombie not reaped yet still holds its own time.
        let mut counted = pids.clone();
        if job.leader_alive_by_pid() {
            let shim = job.pid.expect("alive means known") as i32;
            counted.push(shim);
            counted.extend(descendants(shim).into_iter().filter(|(_, start)| start.is_none()).map(|(p, _)| p));
        }
        let cpu: f64 = counted.iter().map(|&p| cpu_seconds(p)).sum();
        let (since, cpu_then) = *self.quiet_since.entry(id).or_insert_with(|| (mono(), cpu));
        let span = mono() - since;
        if span < self.cfg.left_quiet {
            return Ok(());
        }
        if cpu - cpu_then > LEFT_CPU * span {
            // Busy on the CPU: counted again from now.
            self.quiet_since.insert(id, (mono(), cpu));
            return Ok(());
        }
        let left: Vec<String> = pids.into_iter().map(describe_process).collect();
        let mut why = format!(
            "コマンドは終わり、GPUもCPUも{}静かだったので、残った{}個のプロセスを置いて順番を返した: {}",
            crate::cli::human(Some(self.cfg.left_quiet)),
            left.len(),
            left.join(" / ")
        );
        if let Some((cut, _)) = why.char_indices().nth(600) {
            why.truncate(cut);
        }
        let state = if code == 0 { "done" } else { "failed" };
        self.store.tx(|s| {
            // Timed to the command's end: the estimates of the next ones are not stretched.
            s.exec(
                "UPDATE jobs SET state=?, exit_code=?, ended_at=?, reason=?, env='{}' WHERE id=?",
                params![state, code, at, why, id],
            )?;
            s.bump_version()
        })?;
        let _ = std::fs::remove_file(self.main_file(id));
        if let Some(child) = self.procs.remove(&id) {
            self.let_go.push(child);
        }
        self.forget(id);
        self.job_ended(mono());
        Ok(())
    }

    /// Drops what the daemon kept about a job that has ended.
    fn forget(&mut self, id: i64) {
        if let Some(mut child) = self.procs.remove(&id) {
            let _ = child.try_wait();
        }
        self.exit_codes.remove(&id);
        self.empty_scans.remove(&id);
        self.gone_at.remove(&id);
        self.vram_low.remove(&id);
        self.crowded.remove(&id);
        self.quiet_since.remove(&id);
    }

    fn recorded_exit(&self, id: i64) -> Option<i32> {
        std::fs::read_to_string(self.exit_file(id)).ok()?.trim().parse().ok()
    }

    fn start(&mut self, job: &Job) -> Result<()> {
        let id = job.id;
        let log = self.cfg.home.join("logs").join(format!("{id}.log"));
        let log_text = log.to_string_lossy().into_owned();
        // Written before launch: a crash right after leaves "starting" with the token known.
        self.store.tx(|s| {
            s.exec("UPDATE jobs SET state='starting', started_at=?, log=? WHERE id=?", params![now(), log_text, id])?;
            s.bump_version()
        })?;
        // Unbuffered Python, so the log (and `kwb run`, `kwb logs -f`) shows progress as it happens.
        let mut env: Vec<(String, String)> = vec![("PYTHONUNBUFFERED".into(), "1".into())];
        if let Ok(Value::Object(o)) = serde_json::from_str::<Value>(&job.env) {
            env.extend(o.into_iter().filter_map(|(k, v)| Some((k, v.as_str()?.to_string()))));
        }
        env.push((JOB_ENV.into(), job.token.clone()));
        // Whatever holds the GPU loaded and idle is let go first, unless this job or one already
        // running (a light one beside it) works through it.
        let mut used: Vec<String> = self
            .store
            .jobs("WHERE state IN ('starting','running') AND uses IS NOT NULL", [])?
            .into_iter()
            .filter_map(|j| j.uses)
            .collect();
        used.extend(job.uses.clone());
        let release: Vec<(String, Vec<String>)> =
            self.holders()?.into_iter().filter(|(name, _)| !used.contains(name)).collect();
        if !release.is_empty() {
            env.push((crate::shim::RELEASE_ENV.into(), json!(release).to_string()));
        }
        if job.serve.is_some() {
            let file = self.ready_file(id);
            let _ = std::fs::remove_file(&file);
            env.push((crate::shim::READY_FILE_ENV.into(), file.to_string_lossy().into_owned()));
            env.push((crate::shim::READY_ENV.into(), job.ready.clone().unwrap_or_default()));
        }
        // Beside one of ours, even one whose processes are gone: what is left is either's.
        let beside = self.store.ids("SELECT id FROM jobs WHERE state IN ('starting','running') AND id != ?", [id])?;
        let launched = self.launch(job, &log, &env);
        match launched {
            Ok(child) => {
                // From the reading before it started: a job may fill the card before the next one.
                if let Some(mib) = self.sample.and_then(|s| s.mem_used) {
                    self.vram_low.insert(id, mib);
                }
                if !beside.is_empty() {
                    self.crowded.insert(id);
                    self.crowded.extend(beside);
                }
                let pid = child.id() as i64;
                self.procs.insert(id, child);
                self.store.tx(|s| {
                    // The environment (API keys) has done its work once launched; it is not kept.
                    s.exec(
                        "UPDATE jobs SET state='running', pid=?, pid_start=?, env='{}' WHERE id=?",
                        params![pid, process_start(pid as i32), id],
                    )?;
                    s.bump_version()
                })?;
            }
            Err(e) => {
                if let Ok(mut out) = OpenOptions::new().append(true).create(true).mode(0o600).open(&log) {
                    let _ =
                        std::io::Write::write_all(&mut out, format!("kawaribanko: could not start: {e}\n").as_bytes());
                }
                self.store.tx(|s| {
                    s.exec(
                        "UPDATE jobs SET state='failed', ended_at=?, exit_code=127, env='{}' WHERE id=?",
                        params![now(), id],
                    )?;
                    s.bump_version()
                })?;
                self.job_ended(mono());
            }
        }
        Ok(())
    }

    /// The job runs under the supervisor (`kwb __shim`), which holds the token to the end, adopts
    /// orphaned descendants, and writes the exit code where a restarted daemon finds it.
    fn launch(&self, job: &Job, log: &Path, env: &[(String, String)]) -> std::io::Result<Child> {
        let out = OpenOptions::new().append(true).create(true).mode(0o600).open(log)?;
        let err = out.try_clone()?;
        let umask = self.cfg.user_umask;
        // This very program, even if replaced on disk; named kwb in ps.
        let mut command = Command::new("/proc/self/exe");
        command.arg0("kwb");
        command
            .arg("__shim")
            .arg(self.exit_file(job.id))
            .arg("--")
            .args(&job.cmd)
            .current_dir(&job.cwd)
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err);
        // SAFETY: setsid and umask are async-signal-safe.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::umask(umask as libc::mode_t);
                Ok(())
            });
        }
        command.spawn()
    }

    /// Match active jobs with reality; a job ends when none of its processes is left. A server
    /// started with `kwb serve` gives its turn back once ready and becomes a holder; it ends, and
    /// stops being one, when its processes are gone. `latest` gives the newest GPU reading.
    fn reconcile(&mut self, latest: &impl Fn() -> Reading) -> Result<()> {
        for job in self.store.jobs("WHERE state IN ('starting','running','serving')", [])? {
            let id = job.id;
            if let Some(child) = self.procs.get_mut(&id) {
                if let std::collections::hash_map::Entry::Vacant(slot) = self.exit_codes.entry(id) {
                    if let Ok(Some(status)) = child.try_wait() {
                        slot.insert(status.code().unwrap_or_else(|| -status.signal().unwrap_or(1)));
                    }
                }
            }
            if self.leader_alive(&job) || !job_processes(&job.token).is_empty() {
                self.empty_scans.insert(id, 0);
                self.gone_at.remove(&id);
                if job.state == "starting" {
                    // Launched before a crash: it is running.
                    self.store.exec("UPDATE jobs SET state='running', env='{}' WHERE id=?", [id])?;
                }
                if job.state != "serving" && job.serve.is_some() && job.cancel == 0 && self.ready_file(id).exists() {
                    self.now_serving(&job)?;
                }
                if job.cancel != 0 {
                    self.terminate(id)?;
                }
                self.maybe_let_go(&job, latest)?;
                continue;
            }
            // A child may be forking a grandchild just as we scan; one empty scan is not enough.
            // A stop asked after this comes too late to stop anything.
            let (gone, told) = *self.gone_at.entry(id).or_insert_with(|| (mono(), job.cancel != 0));
            let scans = self.empty_scans.entry(id).or_insert(0);
            *scans += 1;
            if *scans < EMPTY_SCANS_TO_END {
                continue;
            }
            // The end waits for a reading begun after the processes were gone (a tick or two): it
            // tells what the job left behind, and the next job's look is that same reading.
            let reading = latest();
            let fresh = mono() - reading.finished <= self.cfg.stale_after;
            // A server let go is followed by the job that let it go, already started: no look.
            if job.state != "serving" && fresh && reading.began < gone && mono() - gone < 10.0 {
                continue;
            }
            let vram_left = self.left_behind(&job, &reading, fresh && reading.began >= gone)?;
            // From the supervisor; survives a daemon restart.
            let code = self.recorded_exit(id).or_else(|| self.exit_codes.get(&id).copied());
            let (state, why) = match code {
                // A server ends when it is let go: that is how it is meant to end.
                _ if job.state == "serving" && told => ("done", None),
                _ if told => ("cancelled", None),
                // Whatever its command returned, a server that never came up did not do its work.
                _ if job.serve.is_some() && job.state != "serving" => ("failed", Some("準備ができる前に終わった")),
                Some(0) => ("done", None),
                Some(_) => ("failed", None),
                None => ("lost", None), // the supervisor itself was killed: result unknown
            };
            // Stopped is how a server is let go; its signal is no failure to report.
            let code = match code {
                _ if job.state == "serving" && told => Some(0),
                // Failed, so not 0, whatever the command returned.
                Some(0) if why.is_some() => Some(1),
                c => c,
            };
            self.store.tx(|s| {
                s.exec(
                    "UPDATE jobs SET state=?, exit_code=?, ended_at=?, vram_left=?, reason=COALESCE(?, reason),
                     env='{}' WHERE id=?",
                    params![state, code, now(), vram_left, why, id],
                )?;
                s.bump_version()
            })?;
            let _ = std::fs::remove_file(self.exit_file(id)); // the result is in the database now
            let _ = std::fs::remove_file(self.ready_file(id));
            let _ = std::fs::remove_file(self.main_file(id));
            self.forget(id);
            self.job_ended(gone);
        }
        Ok(())
    }

    /// The server is ready: it gives the turn back and is let go, by stopping it, before a job
    /// that does not use it.
    fn now_serving(&mut self, job: &Job) -> Result<()> {
        self.store.tx(|s| {
            // The time to come up, not the time it stayed up, is what the next one is estimated by.
            s.exec("UPDATE jobs SET state='serving', ready_at=? WHERE id=?", params![now(), job.id])?;
            s.bump_version()
        })?;
        let _ = std::fs::remove_file(self.ready_file(job.id));
        self.vram_low.remove(&job.id);
        self.job_ended(mono());
        Ok(())
    }

    /// MiB the card holds more than at its lowest while the job ran, when that is a lot: something
    /// it started kept its memory. Only from a reading begun after its processes were gone
    /// (`after`), and only when no other job of ours could hold that memory. A server, or a job
    /// through a holder, is meant to leave memory behind.
    fn left_behind(&self, job: &Job, reading: &Reading, after: bool) -> Result<Option<i64>> {
        if !after
            || job.state == "serving"
            || job.serve.is_some()
            || job.uses.is_some()
            || self.crowded.contains(&job.id)
        {
            return Ok(None);
        }
        let others =
            self.store.ids("SELECT id FROM jobs WHERE state IN ('starting','running') AND id != ?", [job.id])?;
        let (Some(now_mib), Some(low)) = (reading.sample.and_then(|s| s.mem_used), self.vram_low.get(&job.id)) else {
            return Ok(None);
        };
        Ok((others.is_empty() && now_mib - low >= LEFT_MIB).then_some(now_mib - low))
    }

    // --- turns ----------------------------------------------------------------------------------

    fn history(&self, key: Option<&str>) -> Result<Vec<(f64, Option<f64>)>> {
        // Only sane durations: a clock that jumped back gives a negative one.
        let mut rows: Vec<(f64, Option<f64>)> = self
            .store
            .db
            .prepare(
                "SELECT COALESCE(ready_at, ended_at) - started_at, eta_declared FROM jobs WHERE key=? AND state='done'
                 AND started_at IS NOT NULL AND COALESCE(ready_at, ended_at) > started_at
                 ORDER BY ended_at DESC LIMIT 50",
            )?
            .query_map([key], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        rows.reverse();
        Ok(rows)
    }

    /// How long the last successful run of this kind went on after its last step.
    fn after_steps(&self, key: Option<&str>) -> Option<f64> {
        let log: String = self
            .store
            .db
            .query_row(
                "SELECT log FROM jobs WHERE key=? AND state='done' AND log IS NOT NULL ORDER BY ended_at DESC LIMIT 1",
                [key?],
                |r| r.get(0),
            )
            .ok()?;
        written_after_steps(&log_tail(&log)?.0)
    }

    fn estimate_of(&self, job: &Job) -> Result<Estimate> {
        Ok(estimate(&self.history(job.key.as_deref())?, job.eta_declared))
    }

    fn waiting(job: &Job, e: &Estimate) -> Waiting {
        Waiting { id: job.id, submitted_at: job.submitted_at, eta: e.seconds, light: job.light, after: job.after }
    }

    fn ordered(&self, now: f64) -> Result<Ordered> {
        let rows: HashMap<i64, Job> =
            self.store.jobs("WHERE state='queued'", [])?.into_iter().map(|j| (j.id, j)).collect();
        let mut estimates = HashMap::new();
        for (&id, job) in &rows {
            estimates.insert(id, self.estimate_of(job)?);
        }
        let waiting: Vec<Waiting> = rows.values().map(|j| Self::waiting(j, &estimates[&j.id])).collect();
        let ids = order(&waiting, now, &self.store.mode()?, &self.store.manual()?, AGING_S);
        Ok((ids, rows, estimates))
    }

    /// The dependencies of waiting jobs that have succeeded (not every job ever done).
    fn done_deps(&self) -> Result<HashSet<i64>> {
        Ok(self
            .store
            // A server is there for what comes after it once it is up.
            .ids(
                "SELECT a.id FROM jobs j JOIN jobs a ON a.id = j.after WHERE j.state='queued'
                 AND a.state IN ('done','serving')",
                [],
            )?
            .into_iter()
            .collect())
    }

    /// A job whose dependency failed can never start; settled whatever the GPU is doing.
    fn drop_orphans(&mut self, now: f64) -> Result<()> {
        let rows: Vec<(i64, i64, String)> = self
            .store
            .db
            .prepare(
                "SELECT j.id, a.id, a.state FROM jobs j JOIN jobs a ON a.id = j.after
                 WHERE j.state='queued' AND a.state IN ('failed','cancelled','lost')",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        if rows.is_empty() {
            return Ok(());
        }
        self.store.tx(|s| {
            for (id, dep, dep_state) in &rows {
                let reason = format!("先に終わるはずの #{dep} が {}", state_words(dep_state));
                s.exec(
                    "UPDATE jobs SET state='cancelled', ended_at=?, reason=?, env='{}' WHERE id=?",
                    params![now, reason, id],
                )?;
            }
            s.bump_version()
        })?;
        Ok(())
    }

    fn dispatch(&mut self) -> Result<()> {
        let now = now();
        self.drop_orphans(now)?;
        if self.store.hold()? || self.detector.state != GpuState::Free || !self.looked {
            return Ok(());
        }
        let (ids, mut rows, estimates) = self.ordered(now)?;
        if ids.is_empty() {
            if self.store.mode()? != "auto" {
                self.set_auto()?; // a hand-made order is about the jobs it was made for
            }
            return Ok(());
        }
        let running: Vec<(i64, bool)> =
            self.store.jobs("WHERE state IN ('starting','running')", [])?.iter().map(|j| (j.id, j.light)).collect();
        let done_ok = self.done_deps()?;
        let jobs: HashMap<i64, Waiting> = ids.iter().map(|i| (*i, Self::waiting(&rows[i], &estimates[i]))).collect();
        if let Some(pick) = next_to_start(&ids, &jobs, &running, &done_ok) {
            let job = rows.remove(&pick).expect("picked from the waiting rows");
            self.start(&job)?;
        }
        Ok(())
    }

    /// `at`: when its processes were found gone (monotonic). Nothing new starts until a reading
    /// begun after that is quiet.
    fn job_ended(&mut self, at: f64) {
        self.last_end = self.last_end.max(at);
        self.looked = false;
    }

    /// Each reading counts once, and a reading begun before our last job ended does not count as
    /// quiet after it: the detector counts readings, not ticks. The first one after a job ended
    /// decides whether the next may start: power left on means the job's work goes on outside it.
    fn feed(&mut self, reading: Reading, running: bool) {
        if mono() - reading.finished > self.cfg.stale_after {
            self.detector.feed(None, running);
        } else if reading.number != self.fed && reading.began >= self.last_end {
            self.fed = reading.number;
            self.detector.feed(reading.sample, running);
            // Under our own load nothing can be seen; the jobs beside it go on as before.
            if !self.looked {
                self.looked = running || reading.sample.is_some_and(|s| self.detector.quiet(&s));
            }
        }
    }

    /// One round of watching: match jobs with reality, read the GPU, start what may start.
    /// `latest` gives the newest GPU reading; it is asked only after the jobs are matched, so the
    /// decision uses the reading of this moment, not one from before a slow round.
    pub fn step(&mut self, latest: impl Fn() -> Reading) -> Result<()> {
        self.let_go.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
        self.reconcile(&latest)?;
        self.reconciled = true;
        let reading = latest();
        let fresh = mono() - reading.finished <= self.cfg.stale_after;
        let active = self.store.ids("SELECT id FROM jobs WHERE state IN ('starting','running')", [])?;
        let running = !active.is_empty();
        self.sample = if fresh { reading.sample } else { None };
        if active.len() > 1 {
            self.crowded.extend(&active);
        }
        if let Some(mib) = self.sample.and_then(|s| s.mem_used) {
            for id in &active {
                let low = self.vram_low.entry(*id).or_insert(mib);
                *low = (*low).min(mib);
            }
        }
        self.feed(reading, running);
        self.dispatch()?;
        self.tidy()
    }

    /// Once an hour: drop the logs and exit files of jobs that ended over KEEP_LOGS_DAYS ago.
    fn tidy(&mut self) -> Result<()> {
        if mono() - self.tidied < 3600.0 {
            return Ok(());
        }
        self.tidied = mono();
        let cutoff = now() - KEEP_LOGS_DAYS * 86400.0;
        for job in self.store.jobs("WHERE ended_at < ? AND log IS NOT NULL", [cutoff])? {
            if let Some(log) = &job.log {
                let _ = std::fs::remove_file(log);
            }
            let _ = std::fs::remove_file(self.exit_file(job.id));
            self.store.exec("UPDATE jobs SET log=NULL WHERE id=?", [job.id])?;
        }
        Ok(())
    }

    // --- owner controls -------------------------------------------------------------------------

    /// Moves one job (`id`) or several (`ids`, kept in that order) to the top, the end or in
    /// front of `before`, all at once: either every job moves or none does. `version`, and
    /// `order` when given, must match what the queue is now.
    pub fn move_job(&mut self, body: &Map<String, Value>) -> Result<bool> {
        if body.get("version").and_then(Value::as_i64) != Some(self.store.version()?) {
            return Ok(false); // the caller looked at an older queue
        }
        let (mut ids, _, _) = self.ordered(now())?;
        // The auto order can change with time alone (a job waited long enough to go first), with
        // no new version: a caller that says what order it looked at is held to it.
        match body.get("order") {
            None | Some(Value::Null) => {}
            Some(Value::Array(seen)) => {
                if seen.len() != ids.len() || seen.iter().zip(&ids).any(|(s, i)| s.as_i64() != Some(*i)) {
                    return Ok(false);
                }
            }
            Some(_) => return Ok(false),
        }
        let moving: Vec<i64> = match (body.get("ids"), body.get("id")) {
            (Some(Value::Array(list)), _) => match list.iter().map(Value::as_i64).collect::<Option<Vec<_>>>() {
                Some(m) => m,
                None => return Ok(false),
            },
            (None, Some(v)) => match v.as_i64() {
                Some(id) => vec![id],
                None => return Ok(false),
            },
            _ => return Ok(false),
        };
        let before = match body.get("before") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_i64() {
                Some(b) => Some(b),
                None => return Ok(false),
            },
        };
        let distinct: std::collections::HashSet<i64> = moving.iter().copied().collect();
        if moving.is_empty()
            || distinct.len() != moving.len()
            || !moving.iter().all(|m| ids.contains(m))
            || before.is_some_and(|b| !ids.contains(&b) || distinct.contains(&b))
        {
            return Ok(false);
        }
        ids.retain(|i| !distinct.contains(i));
        let at = if truthy(body.get("top")) {
            0
        } else if truthy(body.get("last")) {
            ids.len()
        } else if let Some(b) = before {
            ids.iter().position(|&i| i == b).expect("checked above")
        } else {
            return Ok(false);
        };
        ids.splice(at..at, moving);
        self.store.tx(|s| {
            s.set_meta("mode", &json!("manual"))?;
            s.set_meta("manual", &json!(ids))?;
            s.bump_version()
        })?;
        Ok(true)
    }

    pub fn set_auto(&mut self) -> Result<()> {
        self.store.tx(|s| {
            s.set_meta("mode", &json!("auto"))?;
            s.set_meta("manual", &json!([]))?;
            s.bump_version()
        })?;
        Ok(())
    }

    // --- holders -------------------------------------------------------------------------------

    /// Things that keep the GPU loaded while idle (a ComfyUI with its models, a model server),
    /// each with the command that lets go. Before a job starts, every holder it does not work
    /// through is let go, so it finds the VRAM free; a job through the same holder keeps it loaded.
    /// The servers of `kwb serve` that are up are holders too, for as long as their job says so.
    pub fn holders(&self) -> Result<BTreeMap<String, Vec<String>>> {
        let mut all = self.registered()?;
        for job in self.store.jobs("WHERE state='serving' AND serve IS NOT NULL", [])? {
            all.insert(job.serve.clone().expect("selected"), self.serve_release(job.id));
        }
        Ok(all)
    }

    /// The names of `kwb serve` servers queued, coming up or up.
    pub fn servers(&self) -> Result<Vec<String>> {
        Ok(self
            .store
            .jobs("WHERE serve IS NOT NULL AND state IN ('queued','starting','running','serving')", [])?
            .into_iter()
            .filter_map(|j| j.serve)
            .collect())
    }

    /// The holders registered with `kwb holder` (or by `kwb comfy`).
    fn registered(&self) -> Result<BTreeMap<String, Vec<String>>> {
        Ok(self.store.meta("holders")?.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default())
    }

    /// Adds or replaces a holder, or takes it away when `release` is null.
    pub fn set_holder(&mut self, body: &Map<String, Value>) -> Result<()> {
        let name = holder_name(opt_str(body, "name")?.unwrap_or(""))?.to_string();
        let server = self
            .store
            .ids("SELECT id FROM jobs WHERE serve=? AND state IN ('queued','starting','running','serving')", [&name])?;
        if let Some(id) = server.first() {
            return bad(format!("{name} is #{id} of kwb serve; it goes when that job ends"));
        }
        let mut all = self.registered()?;
        match body.get("release") {
            None | Some(Value::Null) => {
                all.remove(&name);
            }
            Some(Value::Array(a))
                if !a.is_empty() && a.iter().all(|v| v.as_str().is_some_and(|s| !s.contains('\0'))) =>
            {
                all.insert(name, a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect());
            }
            Some(_) => return bad("release must be a non-empty list of strings, or null"),
        }
        Ok(self.store.set_meta("holders", &json!(all))?)
    }

    pub fn set_hold(&mut self, on: bool) -> Result<()> {
        self.store.tx(|s| {
            s.set_meta("hold", &json!(on))?;
            s.bump_version()
        })?;
        Ok(())
    }

    fn view(job: &Job, e: Estimate) -> JobView {
        JobView {
            id: job.id,
            label: job.label.clone(),
            cmd: job.cmd.clone(),
            session: job.session.clone(),
            light: job.light,
            after: job.after,
            submitted_at: job.submitted_at,
            started_at: job.started_at,
            ended_at: job.ended_at,
            state: job.state.clone(),
            exit_code: job.exit_code,
            reason: job.reason.clone(),
            log: job.log.clone(),
            estimate: e,
            main_ended: None,
            left: Vec::new(),
        }
    }

    pub fn status(&self) -> Result<Status> {
        let now = now();
        let mut running = Vec::new();
        // Seconds until the GPU is expected to be free; None once unknown.
        let mut ahead: Option<f64> = Some(0.0);
        for job in self.store.jobs("WHERE state IN ('starting','running') ORDER BY started_at", [])? {
            let e = self.estimate_of(&job)?;
            let elapsed = (now - job.started_at.unwrap_or(now)).max(0.0);
            let durations: Vec<f64> = self.history(job.key.as_deref())?.into_iter().map(|(d, _)| d).collect();
            // The steps the job itself reports win over the earlier runs: they know this run. What
            // comes after the steps (decoding, saving) is taken from the last run of this kind.
            let tail = job.log.as_deref().and_then(log_tail);
            let left = match tail.as_ref().and_then(|(tail, _)| written_left(tail)) {
                Some((line, steps_left)) => {
                    let mut seen = self.progress_seen.borrow_mut();
                    let since = match seen.get(&job.id) {
                        Some((l, at)) if *l == line => *at,
                        _ => {
                            seen.insert(job.id, (line, now));
                            now
                        }
                    };
                    let after = self.after_steps(job.key.as_deref()).unwrap_or(0.0);
                    Some((steps_left + after - (now - since)).max(0.0))
                }
                // Any other progress the job shows, timed as it moves; else the earlier runs.
                None => tail
                    .as_ref()
                    .and_then(|(tail, written)| Some((written_fraction(tail)?, *written)))
                    .and_then(|(fraction, written)| {
                        let mut paces = self.progress_pace.borrow_mut();
                        let pace = paces.entry(job.id).or_insert_with(|| Pace::new(fraction, written));
                        pace.see(fraction, written);
                        pace.left(now)
                    })
                    .or_else(|| remaining(e.seconds, elapsed, &durations)),
            };
            ahead = match (ahead, left) {
                (Some(a), Some(l)) => Some(a.max(l)),
                _ => None,
            };
            let mut view = Self::view(&job, e);
            if let Some((_, at)) = self.main_over(&job) {
                let left = Self::left_running(&job);
                if !left.is_empty() {
                    view.main_ended = Some(at);
                    view.left = left;
                }
            }
            running.push(RunningJob { job: view, elapsed, remaining: left });
        }
        self.progress_seen.borrow_mut().retain(|id, _| running.iter().any(|r| r.job.id == *id));
        self.progress_pace.borrow_mut().retain(|id, _| running.iter().any(|r| r.job.id == *id));
        ahead = ahead.filter(|a| a.is_finite());
        // Why "starts_in" is unknown, for the reader. This is a rough sum of the estimates ahead in
        // queue order; the real choice (light jobs side by side, dependencies pulled forward) is
        // next_to_start in order.rs, which this does not replay.
        let mut why: Option<String> = ahead.is_none().then(|| "走っている作業の残りが分からない".into());
        let hold = self.store.hold()?;
        if hold {
            ahead = None;
            why = Some("本人が止めている".into());
        } else if self.detector.state != GpuState::Free {
            ahead = None;
            why = Some(if self.detector.state == GpuState::Outside {
                "窓口の外でGPUが使われている".into()
            } else {
                "GPUを測れない".into()
            });
        }
        let (ids, rows, estimates) = self.ordered(now)?;
        let done_ok = self.done_deps()?;
        let mode = self.store.mode()?;
        let mut queue = Vec::new();
        for i in ids {
            let job = &rows[&i];
            if let Some(after) = job.after.filter(|a| !done_ok.contains(a)) {
                if ahead.is_some() {
                    ahead = None;
                    why = Some(format!("#{after} を待つ作業があり、順番が前後する"));
                }
            }
            let e = estimates[&i].clone();
            let seconds = e.seconds;
            queue.push(QueuedJob {
                starts_in: ahead,
                starts_in_unknown_because: why.clone(),
                waited: (now - job.submitted_at).max(0.0),
                moved_up_for_waiting: mode == "auto" && now - job.submitted_at >= patience(seconds, AGING_S),
                job: Self::view(job, e),
            });
            if let Some(a) = ahead {
                match seconds {
                    Some(s) if (a + s).is_finite() => ahead = Some(a + s),
                    _ => {
                        why = Some(format!("#{i} の見込みがない"));
                        ahead = None;
                    }
                }
            }
        }
        let recent = self
            .store
            .jobs("WHERE state NOT IN ('queued','starting','running','serving') ORDER BY ended_at DESC LIMIT 5", [])?
            .iter()
            .map(|j| Self::view(j, Estimate::unknown()))
            .collect();
        let s = self.sample;
        Ok(Status {
            gpu: Gpu {
                state: self.detector.state,
                util: s.map(|s| s.util),
                mem_used: s.and_then(|s| s.mem_used),
                mem_total: s.and_then(|s| s.mem_total),
            },
            hold,
            mode,
            version: self.store.version()?,
            ready: self.reconciled,
            running,
            queue,
            recent,
            serving: self
                .store
                .jobs("WHERE state='serving' ORDER BY started_at", [])?
                .iter()
                .map(|j| Self::view(j, Estimate::unknown()))
                .collect(),
        })
    }

    pub fn own_pids(&self) -> Result<HashSet<i32>> {
        let mut pids = HashSet::new();
        for job in self.store.jobs("WHERE state IN ('starting','running','serving')", [])? {
            pids.extend(job_processes(&job.token));
            if job.leader_alive_by_pid() {
                let pid = job.pid.expect("alive means known") as i32;
                pids.insert(pid);
                pids.extend(descendants(pid).into_iter().map(|(p, _)| p)); // children that dropped the token (env -i)
            }
        }
        Ok(pids)
    }
}

pub struct Daemon {
    secret: String,
    tick: f64,
    core: Mutex<Core>,
    latest: Mutex<Reading>,
    users_cache: Mutex<(f64, Vec<GpuUser>)>,
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic in one request must not stop the window for good.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Daemon {
    pub fn new(cfg: Config) -> Daemon {
        prepare_home(&cfg.home);
        let secret = ensure_token(&cfg.home)
            .unwrap_or_else(|e| die(format!("kawaribanko: cannot write {}: {e}", cfg.home.join("token").display())));
        let tick = cfg.tick;
        let core = Core::new(cfg).unwrap_or_else(|e| die(format!("kawaribanko: {e}")));
        Daemon {
            secret,
            tick,
            core: Mutex::new(core),
            latest: Mutex::new(Reading {
                number: 0,
                sample: None,
                began: f64::NEG_INFINITY,
                finished: f64::NEG_INFINITY,
            }),
            users_cache: Mutex::new((f64::NEG_INFINITY, Vec::new())),
        }
    }

    /// nvidia-smi on its own thread, one kept running: when it hangs (a driver stuck after
    /// sleep), the watching of jobs goes on and the GPU reads as unmeasurable instead of stale,
    /// and a new one is started. With a fake GPU, a file is read each tick.
    fn sample_loop(&self) {
        let tick = Duration::from_secs_f64(self.tick);
        let mut number = 0;
        let mut put = |sample: Option<Sample>, began: f64| {
            number += 1;
            let finished = mono();
            *locked(&self.latest) = Reading { number, sample, began, finished };
            finished
        };
        loop {
            match crate::gpu::SampleStream::start(tick) {
                Some(stream) => {
                    // A reading was taken somewhere since the one before it arrived.
                    let mut began = mono();
                    while let Some(sample) = stream.next(tick * 5 + Duration::from_secs(5)) {
                        began = put(sample, began);
                    }
                }
                None => {
                    let began = mono();
                    put(read_sample(), began);
                }
            }
            std::thread::sleep(tick);
        }
    }

    fn watch_loop(&self) {
        loop {
            let latest = || *locked(&self.latest);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| locked(&self.core).step(latest)));
            // Keep watching; the next tick tries again. Even saying so may fail (a full disk).
            match result {
                Ok(Ok(())) => {}
                Ok(Err(e)) => say(&format!("kawaribanko: {e}")),
                Err(_) => say("kawaribanko: a round of watching failed"),
            }
            std::thread::sleep(Duration::from_secs_f64(self.tick));
        }
    }

    /// GPU users outside the window; one look at a time, reused for a few seconds, since it runs
    /// nvidia-smi.exe on the Windows side.
    fn users(&self) -> Result<Vec<GpuUser>> {
        let mut cache = locked(&self.users_cache);
        if mono() - cache.0 > 3.0 {
            let own = locked(&self.core).own_pids()?;
            let found = gpu_users(&own);
            *cache = (mono(), found); // when the look ended: a slow look is not stale at once
        }
        Ok(cache.1.clone())
    }

    /// Only kawaribanko's own clients: they know the owner's secret, talk to 127.0.0.1 by name,
    /// and are not browsers (which add Origin or Sec-Fetch-* headers).
    fn trusted<S: std::io::Read>(&self, req: &Request<S>) -> bool {
        let hosts: Vec<&str> =
            req.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("host")).map(|(_, v)| v.as_str()).collect();
        let [host] = hosts.as_slice() else { return false }; // exactly one
        let name = match host.rsplit_once(':') {
            Some((name, port)) if port.parse::<u16>().is_ok() => name,
            Some(_) => return false,
            None => host,
        };
        if name != "127.0.0.1" && name != "localhost" {
            return false;
        }
        if req
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("origin") || k.to_ascii_lowercase().starts_with("sec-fetch-"))
        {
            return false;
        }
        let Some(given) = req.header(CLIENT_HEADER).filter(|g| !g.is_empty()) else { return false };
        valid_secret(&self.secret) && constant_time_eq(given.as_bytes(), self.secret.as_bytes())
    }

    pub fn handle<S: std::io::Read>(&self, req: &mut Request<S>, allow_submit: bool) -> (u16, Value) {
        if !self.trusted(req) {
            return (403, json!({"error": "forbidden"}));
        }
        let path = req.path.trim_matches('/').to_string();
        let parts: Vec<&str> = path.split('/').collect();
        let number = |s: &str| -> Option<i64> {
            (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok()).flatten()
        };
        let answer = |r: Result<Value>| match r {
            Ok(v) => (200, v),
            Err(Error::Bad(m)) => (400, json!({"error": m})),
            Err(e) => (500, json!({"error": e.to_string()})),
        };
        match req.method.as_str() {
            "GET" => match parts.as_slice() {
                ["status"] => answer(locked(&self.core).status().map(|s| json!(s))),
                ["users"] => answer(self.users().map(|u| json!(u))),
                ["holders"] => answer(locked(&self.core).holders().map(|h| json!(h))),
                ["servers"] => answer(locked(&self.core).servers().map(|n| json!(n))),
                ["jobs", n] if number(n).is_some() => match locked(&self.core).job(number(n).unwrap()) {
                    Ok(Some(j)) => (200, json!(j)),
                    Ok(None) => (404, json!({"error": "no such job"})),
                    Err(e) => answer(Err(e)),
                },
                _ => (404, json!({"error": "not found"})),
            },
            "POST" => {
                let body = match req.body() {
                    Ok(raw) if raw.is_empty() => Map::new(),
                    Ok(raw) => match serde_json::from_slice::<Value>(&raw) {
                        Ok(Value::Object(o)) => o,
                        Ok(_) => return (400, json!({"error": "body must be a JSON object"})),
                        Err(e) => return (400, json!({"error": e.to_string()})),
                    },
                    Err(e) => return (400, json!({"error": e})),
                };
                match parts.as_slice() {
                    ["jobs"] if !allow_submit => {
                        // The TCP door is for watching and the owner's buttons.
                        (403, json!({"error": "jobs are submitted through the CLI's socket"}))
                    }
                    ["jobs"] => answer(locked(&self.core).submit(&body).map(|id| json!({"id": id}))),
                    ["jobs", n, "cancel"] if number(n).is_some() => {
                        let reason = match opt_str(&body, "reason") {
                            Ok(r) => r,
                            Err(_) => return (400, json!({"error": "reason must be a string"})),
                        };
                        let r = locked(&self.core).cancel(
                            number(n).unwrap(),
                            reason,
                            truthy(body.get("force")),
                            truthy(body.get("if_queued")),
                        );
                        answer(r.map(|r| json!({"ok": r == "cancelled" || r == "stopping", "result": r})))
                    }
                    // A holder is a command the daemon runs, so it comes only through the socket.
                    ["holders"] if !allow_submit => (403, json!({"error": "holders are set through the CLI's socket"})),
                    ["holders"] => answer(locked(&self.core).set_holder(&body).map(|_| json!({"ok": true}))),
                    ["hold"] => answer(locked(&self.core).set_hold(true).map(|_| json!({"ok": true}))),
                    ["release"] => answer(locked(&self.core).set_hold(false).map(|_| json!({"ok": true}))),
                    ["move"] => answer(locked(&self.core).move_job(&body).map(|ok| json!({"ok": ok}))),
                    ["auto"] => answer(locked(&self.core).set_auto().map(|_| json!({"ok": true}))),
                    _ => (404, json!({"error": "not found"})),
                }
            }
            _ => (404, json!({"error": "not found"})),
        }
    }
}

/// A holder's name: what `--uses` gives and `kwb holder` lists.
fn holder_name(name: &str) -> Result<&str> {
    if name.is_empty() || name.chars().count() > 80 || name.chars().any(char::is_control) {
        return bad("a holder's name is 1 to 80 characters, none of them control characters");
    }
    Ok(name)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    // black_box keeps the optimizer from turning this into an early exit.
    a.iter().zip(b).fold(0u8, |acc, (x, y)| std::hint::black_box(acc | (x ^ y))) == 0
}

pub fn serve() -> ! {
    // The database, its WAL and the logs are the owner's alone from the start; jobs get the
    // caller's umask back, so what they make is readable as usual (by a container, say).
    // SAFETY: umask cannot fail.
    let user_umask = unsafe { libc::umask(0o077) } as u32;
    let lock_at = lock_path();
    let lock = open_lock(&lock_at);
    // SAFETY: flock on a descriptor we own.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        die(format!("kawaribanko: another daemon already runs (lock {})", lock_at.display()));
    }
    let mut cfg = Config::from_env();
    cfg.user_umask = user_umask;
    let d = Arc::new(Daemon::new(cfg));
    let unix = http::bind_unix(&socket_path())
        .unwrap_or_else(|e| die(format!("kawaribanko: cannot open {}: {e}", socket_path().display())));
    {
        let d = d.clone();
        std::thread::spawn(move || d.sample_loop());
    }
    {
        let d = d.clone();
        std::thread::spawn(move || d.watch_loop());
    }
    if std::env::var("KAWARIBANKO_TCP").as_deref() == Ok("1") {
        // For the Windows widget, which is not built yet; off by default. A TCP port can be taken
        // first by any local program, so failing to get it must not stop the CLI's door.
        match std::net::TcpListener::bind(("127.0.0.1", port())) {
            Ok(tcp) => {
                let d = d.clone();
                std::thread::spawn(move || {
                    let handler: Arc<http::Handler<std::net::TcpStream>> = Arc::new(move |req| d.handle(req, false));
                    http::serve(tcp.incoming(), handler);
                });
            }
            Err(e) => say(&format!("kawaribanko: no TCP door on {}: {e}", port())),
        }
    }
    let handler: Arc<http::Handler<std::os::unix::net::UnixStream>> = Arc::new(move |req| d.handle(req, true));
    http::serve(unix.incoming(), handler);
    drop(lock);
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn core(dir: &Path) -> Core {
        let home = dir.join("home");
        DirBuilder::new().mode(0o700).create(&home).unwrap();
        Core::new(Config {
            home,
            tick: 1.0,
            high: 30,
            stop_after: 2,
            resume_after: 2,
            stale_after: 10.0,
            user_umask: 0o022,
            left_quiet: 600.0,
        })
        .unwrap()
    }

    fn reading(number: u64, util: i64, began: Option<f64>) -> Reading {
        let now = mono();
        Reading {
            number,
            sample: Some(Sample { util, mem_used: Some(0), mem_total: Some(1), power: None }),
            began: began.unwrap_or(now),
            finished: now,
        }
    }

    // The detector counts readings, not ticks: a slow nvidia-smi must not count one twice.

    #[test]
    fn one_busy_reading_seen_twice_is_still_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = core(dir.path());
        c.feed(reading(1, 0, None), false);
        c.feed(reading(2, 0, None), false);
        assert_eq!(c.detector.state, GpuState::Free);
        let busy = reading(3, 90, None);
        c.feed(busy, false);
        c.feed(busy, false); // the next tick, before a new reading
        assert_eq!(c.detector.state, GpuState::Free);
    }

    #[test]
    fn a_reading_begun_before_our_job_ended_is_not_counted_after_it() {
        // The tail of our own job's load must not read as someone outside.
        let dir = tempfile::tempdir().unwrap();
        let mut c = core(dir.path());
        c.feed(reading(1, 0, None), false);
        c.feed(reading(2, 0, None), false);
        let began = mono();
        c.job_ended(mono());
        for n in 3..=6 {
            c.feed(reading(n, 95, Some(began - 1.0)), false);
        }
        assert_eq!(c.detector.state, GpuState::Free);
    }

    #[test]
    fn the_next_job_waits_for_one_quiet_reading_begun_after_the_last_one_ended() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = core(dir.path());
        c.feed(reading(1, 0, None), false);
        c.feed(reading(2, 0, None), false);
        let gone = mono();
        c.job_ended(gone);
        assert!(!c.looked);
        c.feed(reading(3, 0, Some(gone - 1.0)), false); // begun while the job still ran
        assert!(!c.looked);
        // Its work went on outside it (a container it only followed): held, not yet "outside".
        c.feed(reading(4, 95, Some(gone)), false);
        assert!(!c.looked);
        assert_eq!(c.detector.state, GpuState::Free);
        c.feed(reading(5, 0, Some(gone)), false);
        assert!(c.looked);
    }

    #[test]
    fn under_our_own_load_the_jobs_beside_it_need_no_look() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = core(dir.path());
        let gone = mono();
        c.job_ended(gone);
        c.feed(reading(1, 95, Some(gone)), true);
        assert!(c.looked);
    }

    #[test]
    fn an_old_reading_is_unmeasurable() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = core(dir.path());
        let mut old = reading(1, 0, Some(0.0));
        old.finished = mono() - 60.0;
        c.feed(old, false);
        assert_eq!(c.detector.state, GpuState::Unmeasurable);
    }

    #[test]
    fn yes_and_no_follow_json_truthiness() {
        for v in [json!(null), json!(false), json!(0), json!(""), json!([]), json!({})] {
            assert!(!truthy(Some(&v)), "{v}");
        }
        for v in [json!(true), json!(1), json!("x"), json!([0])] {
            assert!(truthy(Some(&v)), "{v}");
        }
    }

    #[test]
    fn a_secret_is_64_lowercase_hex() {
        assert!(valid_secret(&"a".repeat(64)));
        assert!(!valid_secret(&"A".repeat(64)));
        assert!(!valid_secret(&"a".repeat(63)));
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
    }
}
