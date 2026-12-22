//! Command line: `kwb`.
//!
//!   kwb run [--label L] [--key K] [--eta 40m] [--light] [--after ID] [--detach] -- CMD...
//!   kwb NAME ...                       (runs kwb-NAME, an integration such as kwb-comfy)
//!   kwb status [--json]      kwb wait ID      kwb logs ID [-f]     kwb show ID     kwb users
//!   kwb hold | release       kwb move ID (--top | --last | --before ID)    kwb auto
//!   kwb cancel ID [--force]  kwb daemon
//!   kwb holder [NAME [--remove | -- RELEASE-CMD...]]   (what to let go before other jobs)
//!   kwb serve NAME [--ready CMD] -- CMD...   (a server, started in turn, kept as a holder)

use std::io::{IsTerminal, Read, Seek, SeekFrom, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use std::ffi::OsString;

use clap::{ArgGroup, Parser, Subcommand};
use kawaribanko_client::t;
use kawaribanko_proto::{state_words, Estimate, GpuUser, JobDetail, JobView, Status, ACTIVE, CLIENT_HEADER};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::daemon;
use crate::http;

const DAEMON_LOG_MAX: u64 = 10 << 20; // bytes of daemon.log before it is rotated
/// Seconds what a failed command left gets to end by itself before the caller is told of it.
const LEFT_GRACE: f64 = 2.0;
const STILL_RUNNING: i32 = 75; // EX_TEMPFAIL: stopped watching; the job goes on

const EPILOG_JA: &str = "\
AIのエージェントが使うとき
  kwb run --label 何の作業か --key 作業の種類 [--eta 40m] -- コマンド
    --key を付けると、同じ種類の実績から見込みが出て、短い作業が先に回る
  端末でないところから呼ぶと、8分たったら作業を残したまま戻る（終了コード75）。
    続きは kwb wait 番号、ログは kwb logs 番号 -f。長いと分かっていれば --detach
  待っているあいだに止めると取り消し、走り始めたあとに止めると見るのをやめるだけ
  サーバーを起こすなら kwb serve 名前 --ready 確かめるコマンド -- 起こすコマンド
    （作業の中で setsid nohup ... & と切り離すと、その作業は順番を持ったまま終わらない）
  ずっと動くプロセス（ランナー、見張り）は、作業の中で初めて起こさない。
    コマンドが終わっても、それが残るあいだ順番を持つ（GPUもCPUも10分静かなら、置いて返す）";

const EPILOG_EN: &str = "\
For AI agents
  kwb run --label 'what it is' --key kind-of-job [--eta 40m] -- COMMAND
    With --key, past runs of the same kind give an estimate, and short jobs go first
  Called from outside a terminal, it returns after 8 minutes and leaves the job running (exit 75).
    Then: kwb wait ID, and kwb logs ID -f for the log. If you know it is long, use --detach
  Stopped while waiting, the job is cancelled; stopped once it runs, only the watching stops
  To start a server: kwb serve NAME --ready CHECK-COMMAND -- START-COMMAND
    (a server detached inside a job with setsid nohup ... & keeps that job's turn forever)
  Do not start long-lived processes (runners, watchers) for the first time inside a job.
    The job keeps its turn while they live on after its command (let go after 10 quiet minutes)";

#[derive(Parser)]
#[command(name = "kwb", about = "Run GPU jobs one at a time, in turns", version)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Wait for the turn, then run the command
    Run {
        /// What the job is (shown)
        #[arg(long)]
        label: Option<String>,
        /// The kind of job, for the estimate. Give similar jobs the same key
        #[arg(long)]
        key: Option<String>,
        /// This run's estimate (90s, 40m, 2h). Goes before past runs, corrected by how far past ones were off
        #[arg(long, value_parser = parse_duration)]
        eta: Option<f64>,
        /// A light job. Light jobs may run side by side
        #[arg(long)]
        light: bool,
        /// Start after the job with this ID succeeds
        #[arg(long)]
        after: Option<i64>,
        /// Return once queued (prints the ID)
        #[arg(long)]
        detach: bool,
        /// Do not stream the job's output. Print where the log is at the end
        #[arg(long)]
        quiet: bool,
        /// Return after watching this long, leaving the job (exit 75). Default 8m outside a terminal, 0 for no limit
        #[arg(long, value_parser = parse_duration)]
        wait_limit: Option<f64>,
        /// A mark so a resend does not queue twice. The same mark is the same job
        #[arg(long)]
        submit_id: Option<String>,
        /// The holder this job uses (a kwb holder name). Other holders are let go before it starts; this one is not
        #[arg(long)]
        uses: Option<String>,
        /// The command to run (after --)
        #[arg(trailing_var_arg = true)]
        cmd: Vec<String>,
    },
    /// Start a server in its turn, give the turn back once it is ready, and keep it as a holder.
    /// It is stopped before other jobs (not before jobs with --uses NAME)
    Serve {
        /// The holder's name (what kwb run --uses takes)
        name: String,
        /// A shell command that succeeds once the server is ready (curl -sf http://127.0.0.1:8088/health).
        /// Without it the turn is given back right after the start
        #[arg(long)]
        ready: Option<String>,
        /// What the server is (shown; the name by default)
        #[arg(long)]
        label: Option<String>,
        #[arg(long)]
        after: Option<i64>,
        /// Return once queued (prints the ID)
        #[arg(long)]
        detach: bool,
        /// Return after watching this long (exit 75). Default 8m outside a terminal, 0 for no limit
        #[arg(long, value_parser = parse_duration)]
        wait_limit: Option<f64>,
        #[arg(long)]
        submit_id: Option<String>,
        /// The command that starts it (after --)
        #[arg(trailing_var_arg = true)]
        cmd: Vec<String>,
    },
    /// What runs, what waits, and when the GPU frees up
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Wait until the job ends, or its command fails, and exit with its exit code
    Wait {
        id: i64,
        /// Return after waiting this long (exit 75). Default 8m outside a terminal, 0 for no limit
        #[arg(long, value_parser = parse_duration)]
        timeout: Option<f64>,
        /// Stream the log while waiting
        #[arg(long)]
        logs: bool,
    },
    /// The job's log
    Logs {
        id: i64,
        /// Keep streaming until it ends
        #[arg(short, long)]
        follow: bool,
        /// Only the last N lines
        #[arg(long, allow_negative_numbers = true)]
        tail: Option<i64>,
        /// With -f, return after watching this long (exit 75). Default 8m outside a terminal, 0 for no limit
        #[arg(long, value_parser = parse_duration)]
        timeout: Option<f64>,
    },
    /// One job in detail
    Show {
        id: i64,
        #[arg(long)]
        json: bool,
    },
    /// Processes using the GPU outside the queue
    Users,
    /// Holders (servers that wait with models on the GPU). Before a job starts, the holders it does not use are let go.
    /// No name lists them; a name and a command after -- registers one; --remove takes it off. kwb comfy registers its ComfyUI
    Holder {
        name: Option<String>,
        /// Take it off
        #[arg(long)]
        remove: bool,
        /// The command that lets it go (after --)
        #[arg(last = true)]
        release: Vec<String>,
    },
    /// Pause (running jobs run to the end; nothing new starts)
    Hold,
    /// End the pause
    Release,
    /// Change the order (it becomes an order set by hand)
    #[command(group(ArgGroup::new("where").required(true).args(["top", "last", "before"])))]
    Move {
        id: i64,
        #[arg(long)]
        top: bool,
        #[arg(long)]
        last: bool,
        #[arg(long)]
        before: Option<i64>,
    },
    /// Back to the automatic order
    Auto,
    /// Cancel a job
    Cancel {
        id: i64,
        /// Kill with SIGKILL a job that SIGTERM does not stop
        #[arg(long)]
        force: bool,
    },
    /// Set kawaribanko up on this machine: language, GPU, the queue, and each integration
    Setup {
        /// Answer yes to every question
        #[arg(long)]
        yes: bool,
        /// The language: en or ja
        #[arg(long)]
        lang: Option<String>,
    },
    /// Check what kawaribanko needs, and say what is wrong
    Doctor,
    /// Run the queue in the foreground
    Daemon,
    /// The line protocol for the Windows widget (the widget starts it)
    #[command(hide = true)]
    Feed,
    /// kwb NAME ... runs the integration kwb-NAME (kwb-comfy, kwb-agents), as git does
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

/// The help in Japanese: (subcommand, argument, text). The English is in the doc comments.
const HELP_JA: &[(&str, &str, &str)] = &[
    ("", "", "GPUを使う作業を、かわりばんこに走らせる"),
    ("run", "", "順番を待ってからコマンドを走らせる"),
    ("run", "label", "何の作業か（表示用）"),
    ("run", "key", "見込みに使う作業の種類。中身の近い作業に同じ値を付ける"),
    ("run", "eta", "この回の見込み（90s, 40m, 2h）。実績より優先し、過去の申告のずれで補正する"),
    ("run", "light", "軽い作業。軽い作業どうしなら並べて走る"),
    ("run", "after", "この番号の作業が成功してから始める"),
    ("run", "detach", "並べたらすぐ戻る（番号を出す）"),
    ("run", "quiet", "作業の出力を流さない。終わりにログの場所を出す"),
    ("run", "wait_limit", "これだけ見たら、作業を残して戻る（終了コード75）。端末でなければ既定8m、0で無制限"),
    ("run", "submit_id", "送り直しても二重に並ばないための印。同じ印なら同じ作業になる"),
    ("run", "uses", "この作業が使う居座り（kwb holder の名前）。始める前にほかの居座りは下ろすが、これは下ろさない"),
    ("run", "cmd", "走らせるコマンド（-- のあとに書く）"),
    ("serve", "", "サーバーを順番が来てから起こし、準備ができたら順番を返して居座りにする。ほかの作業の前には止めて下ろす（--uses NAME の作業の前は下ろさない）"),
    ("serve", "name", "居座りの名前（kwb run --uses に書く名前）"),
    ("serve", "ready", "準備ができたら成功するシェルのコマンド（curl -sf http://127.0.0.1:8088/health など）。なければ起こしてすぐ順番を返す"),
    ("serve", "label", "何のサーバーか（表示用。既定は名前）"),
    ("serve", "detach", "並べたらすぐ戻る（番号を出す）"),
    ("serve", "wait_limit", "これだけ見たら戻る（終了コード75）。端末でなければ既定8m、0で無制限"),
    ("serve", "cmd", "起こすコマンド（-- のあとに書く）"),
    ("status", "", "いまの様子"),
    ("wait", "", "作業が終わるか、コマンドが失敗するまで待ち、その終了コードで戻る"),
    ("wait", "timeout", "これだけ待ったら戻る（終了コード75）。端末でなければ既定8m、0で無制限"),
    ("wait", "logs", "待つあいだログを流す"),
    ("logs", "", "作業のログ"),
    ("logs", "follow", "終わるまで流し続ける"),
    ("logs", "tail", "最後のN行だけ"),
    ("logs", "timeout", "-f でこれだけ見たら戻る（終了コード75）。端末でなければ既定8m、0で無制限"),
    ("show", "", "作業一つの詳しい様子"),
    ("users", "", "窓口の外でGPUにつながっているプロセス"),
    ("holder", "", "居座り（GPUにモデルを載せたまま待つサーバーなど）。作業を始める前に、その作業が使わない居座りを下ろす。名前なしで一覧、名前と -- のあとのコマンドで登録、--remove で外す。kwb comfy は自分のComfyUIを登録する"),
    ("holder", "remove", "外す"),
    ("holder", "release", "下ろすコマンド（-- のあとに書く）"),
    ("hold", "", "一時停止（走っている作業は最後まで走る。次を始めない）"),
    ("release", "", "一時停止をやめる"),
    ("move", "", "順番を入れ替える（手で決めた順になる）"),
    ("auto", "", "自動の並べ方に戻す"),
    ("cancel", "", "取り消す"),
    ("cancel", "force", "SIGTERMで止まらない作業をSIGKILLで落とす"),
    ("setup", "", "このマシンで使えるようにする（言語、GPU、窓口、それぞれの連携）"),
    ("setup", "yes", "どの問いにも、はいと答える"),
    ("setup", "lang", "言語（en か ja）"),
    ("doctor", "", "要るものを確かめ、どこが悪いかを言う"),
    ("daemon", "", "窓口を前で動かす"),
];

/// The command line with its help in the language people are spoken to in.
fn command() -> clap::Command {
    use clap::CommandFactory;
    let (ja, epilog) = (kawaribanko_client::ja(), if kawaribanko_client::ja() { EPILOG_JA } else { EPILOG_EN });
    let mut cmd = Cli::command().after_help(epilog).mut_subcommand("run", |c| c.after_help(epilog));
    if ja {
        for (sub, arg, text) in HELP_JA {
            let set =
                |c: clap::Command| if arg.is_empty() { c.about(*text) } else { c.mut_arg(*arg, |a| a.help(*text)) };
            cmd = if sub.is_empty() { set(cmd) } else { cmd.mut_subcommand(*sub, set) };
        }
    }
    cmd
}

/// This kwb, by its path: what holders' release commands call back.
pub fn me() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(|s| s.trim_end_matches(" (deleted)").to_string()))
        .unwrap_or_else(|| "kwb".into())
}

fn fail(msg: impl std::fmt::Display) -> ! {
    eprintln!("{msg}");
    std::process::exit(1)
}

/// Talking to the daemon failed before it answered.
#[derive(Debug)]
struct Unreachable(std::io::Error);

fn call_raw(method: &str, path: &str, body: Option<&Value>, timeout: f64) -> Result<Value, Unreachable> {
    let secret = daemon::read_token(&daemon::home()).unwrap_or_default();
    let data = body.map(|b| b.to_string().into_bytes());
    let r = http::call_unix(
        &daemon::socket_path(),
        method,
        path,
        &[("Content-Type", "application/json"), (CLIENT_HEADER, &secret)],
        data.as_deref(),
        Duration::from_secs_f64(timeout),
    )
    .map_err(Unreachable)?;
    if r.status != 200 {
        let detail = serde_json::from_slice::<Value>(&r.body)
            .ok()
            .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string));
        let (code, detail) = (r.status, detail.map(|d| format!(": {d}")).unwrap_or_default());
        fail(t!("kawaribanko: 窓口が {code} を返した{detail}", "kawaribanko: the queue answered {code}{detail}"));
    }
    serde_json::from_slice(&r.body).map_err(|e| Unreachable(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))
}

fn call<T: DeserializeOwned>(method: &str, path: &str, body: Option<&Value>) -> Result<T, Unreachable> {
    call_t(method, path, body, 5.0)
}

fn call_t<T: DeserializeOwned>(method: &str, path: &str, body: Option<&Value>, timeout: f64) -> Result<T, Unreachable> {
    let v = call_raw(method, path, body, timeout)?;
    serde_json::from_value(v).map_err(|e| Unreachable(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))
}

/// For one-shot commands: an unreachable daemon ends the command.
fn must<T>(r: Result<T, Unreachable>) -> T {
    r.unwrap_or_else(|Unreachable(e)| {
        fail(t!("kawaribanko: 窓口に届かない: {e}", "kawaribanko: the queue does not answer: {e}"))
    })
}

const DAEMON_SETTINGS: [&str; 10] =
    ["HOME", "PORT", "TCP", "TICK", "HIGH", "STOP_AFTER", "RESUME_AFTER", "STALE", "LEFT_QUIET", "LANG"];

/// The long-lived daemon gets only what it needs, not the first caller's environment: no API keys
/// lingering in its /proc environ for weeks, no job token (it would mistake itself for that job),
/// no test switches (a fake GPU file left in a shell would blind it for weeks).
pub fn daemon_env(vars: impl Iterator<Item = (String, String)>) -> Vec<(String, String)> {
    let mut keep = Vec::new();
    let mut path = "/usr/local/bin:/usr/bin:/bin".to_string();
    for (k, v) in vars {
        if k == "PATH" {
            path = v;
        } else if [
            "HOME",
            "USER",
            "LOGNAME",
            "LANG",
            "LC_ALL",
            "LC_MESSAGES",
            "TZ",
            "XDG_RUNTIME_DIR",
            "XDG_CONFIG_HOME",
        ]
        .contains(&k.as_str())
            || k.strip_prefix("KAWARIBANKO_").is_some_and(|s| DAEMON_SETTINGS.contains(&s))
        {
            keep.push((k, v));
        }
    }
    if !path.split(':').any(|p| p == "/usr/lib/wsl/lib") {
        path.push_str(":/usr/lib/wsl/lib"); // where WSL keeps nvidia-smi
    }
    keep.push(("PATH".into(), path));
    keep
}

fn daemon_up() -> bool {
    matches!(call_raw("GET", "/status", None, 1.0), Ok(v) if v.get("gpu").is_some() && v.get("queue").is_some())
}

/// Starts the daemon unless it is up; says why when it cannot.
pub fn start_daemon() -> Result<(), String> {
    if daemon_up() {
        return Ok(());
    }
    if sandboxed() {
        return Err(t!(
            "kawaribanko: 窓口のソケットにつなぐことを、この環境（エージェントの sandbox）が許していない。\
             kwb は sandbox の外で走らせる（Codex なら、sandbox の外で走らせる承認を求める）",
            "kawaribanko: this environment (an agent's sandbox) does not allow connecting to the queue's socket. \
             Run kwb outside the sandbox (in Codex, ask for approval to run it outside the sandbox)"
        ));
    }
    let home = daemon::home();
    daemon::prepare_home(&home);
    let log = home.join("daemon.log");
    if std::fs::metadata(&log).is_ok_and(|m| m.len() > DAEMON_LOG_MAX) {
        let _ = std::fs::rename(&log, home.join("daemon.log.1")); // one old generation is kept
    }
    let out = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&log)
        .map_err(|e| t!("kawaribanko: {} に書けない: {e}", "kawaribanko: cannot write {}: {e}", log.display()))?;
    let err = out.try_clone().map_err(|e| format!("kawaribanko: {e}"))?;
    let mut command = Command::new("/proc/self/exe");
    command.arg0("kwb");
    command.arg("daemon").stdin(Stdio::null()).stdout(out).stderr(err).current_dir(&home).env_clear().envs(daemon_env(
        std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))),
    ));
    // Resolved here: a relative home would be read again from inside the daemon's folder.
    command.env("KAWARIBANKO_HOME", &home);
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    if let Err(e) = command.spawn() {
        return Err(t!("kawaribanko: 窓口を起こせなかった: {e}", "kawaribanko: could not start the queue: {e}"));
    }
    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(100));
        if daemon_up() {
            return Ok(());
        }
    }
    Err(t!(
        "kawaribanko: 窓口が起動しなかった。{} を見て",
        "kawaribanko: the queue did not start; see {}",
        log.display()
    ))
}

/// Whether connecting to the socket is refused by a sandbox (a seccomp filter, a landlock rule),
/// not because no daemon listens.
fn sandboxed() -> bool {
    let Ok(r) = kawaribanko_client::reachable(&kawaribanko_client::socket_path()) else { return false };
    std::os::unix::net::UnixStream::connect(&r.name)
        .err()
        .and_then(|e| e.raw_os_error())
        .is_some_and(|c| c == libc::EPERM || c == libc::EACCES)
}

pub fn ensure_daemon() {
    if let Err(why) = start_daemon() {
        fail(why);
    }
}

pub fn parse_duration(text: &str) -> Result<f64, String> {
    let t = text.trim();
    if t == "0" {
        return Ok(0.0);
    }
    let err = || {
        t!(
            "時間として読めない: {text}（90s, 40m, 2h, 1h30m のように）",
            "not a length of time: {text} (like 90s, 40m, 2h, 1h30m)"
        )
    };
    let mut total = 0u64;
    let mut rest = t;
    let mut last_unit = 0; // h=1, m=2, s=3: each at most once, in this order
    while !rest.is_empty() {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 || digits == rest.len() {
            return Err(err());
        }
        let n: u64 = rest[..digits].parse().map_err(|_| err())?;
        let (unit, mult) = match rest.as_bytes()[digits] {
            b'h' => (1, 3600),
            b'm' => (2, 60),
            b's' => (3, 1),
            _ => return Err(err()),
        };
        if unit <= last_unit {
            return Err(err());
        }
        last_unit = unit;
        total = n.checked_mul(mult).and_then(|v| total.checked_add(v)).ok_or_else(err)?;
        rest = &rest[digits + 1..];
    }
    if last_unit == 0 {
        return Err(err());
    }
    Ok(total as f64)
}

pub use kawaribanko_client::human;

/// "10:11" for a moment in epoch seconds, local time.
fn hhmm(at: f64) -> String {
    let t = at as libc::time_t;
    // SAFETY: localtime_r writes into the zeroed struct we pass.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return String::new();
    }
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

fn clock(seconds_from_now: Option<f64>) -> String {
    let Some(s) = seconds_from_now.filter(|s| (0.0..=30.0 * 86400.0).contains(s)) else { return String::new() };
    let at =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
            + s as i64;
    let t = at as libc::time_t;
    // SAFETY: localtime_r writes into the zeroed struct we pass.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return String::new();
    }
    t!("（{:02}:{:02}ごろ）", " (around {:02}:{:02})", tm.tm_hour, tm.tm_min)
}

fn describe(label: &Option<String>, cmd: &[String]) -> String {
    if let Some(l) = label.as_ref().filter(|l| !l.is_empty()) {
        return l.clone();
    }
    let text = cmd.join(" ");
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= 60 {
        return text;
    }
    // The differences sit at the end.
    let head: String = chars[..32].iter().collect();
    let tail: String = chars[chars.len() - 24..].iter().collect();
    format!("{head}…{tail}")
}

/// Who is submitting, for the owner reading the queue: a short name plus a session tag.
fn who() -> String {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let session = env("CLAUDE_CODE_SESSION_ID").or_else(|| env("KAWARIBANKO_SESSION")).unwrap_or_default();
    let name = env("KAWARIBANKO_WHO").unwrap_or_else(|| {
        if env("CLAUDECODE").is_some() {
            "Claude".into()
        } else if std::env::vars_os().any(|(k, _)| k.to_string_lossy().starts_with("CODEX_")) {
            "Codex".into()
        } else if std::io::stdin().is_terminal() {
            t!("本人", "owner")
        } else {
            "?".into()
        }
    });
    let tag: String = session.chars().take(4).collect();
    format!("{name} {tag}").trim().to_string()
}

fn gpu_words(state: &str) -> String {
    match state {
        "free" => t!("空き", "free"),
        "outside" => t!("窓口の外でGPUが使われている", "in use outside the queue"),
        "unmeasurable" => t!("測れない", "cannot be read"),
        other => other.to_string(),
    }
}

fn estimate_words(e: &Estimate) -> String {
    if e.seconds.is_none() {
        return t!("見込みなし", "no estimate");
    }
    if e.source == "history" {
        let span = if e.count > 1 { t!("{}〜{}、", "{}-{}, ", human(e.low), human(e.high)) } else { String::new() };
        return t!("見込み{}（{span}実績{}件）", "estimate {} ({span}{} past runs)", human(e.seconds), e.count);
    }
    let fixed = if e.count > 0 {
        t!("、過去の申告のずれで補正（{}件）", ", corrected by {} past declarations", e.count)
    } else {
        String::new()
    };
    t!("見込み{}（申告{fixed}）", "estimate {} (declared{fixed})", human(e.seconds))
}

fn ending_words(id: i64, state: &str, exit_code: Option<i64>, reason: &Option<String>) -> String {
    let mut parts = vec![t!("#{id} は{}", "#{id} {}", state_words(state, kawaribanko_client::ja()))];
    if matches!(state, "done" | "failed") {
        if let Some(c) = exit_code {
            parts.push(t!("終了コード {c}", "exit code {c}"));
        }
    }
    if let Some(r) = reason.as_ref().filter(|r| !r.is_empty()) {
        parts.push(r.clone());
    }
    parts.join(if kawaribanko_client::ja() { "、" } else { ", " })
}

fn view_ending(j: &JobView) -> String {
    ending_words(j.id, &j.state, j.exit_code, &j.reason)
}

fn detail_ending(j: &JobDetail) -> String {
    ending_words(j.id, &j.state, j.exit_code, &j.reason)
}

fn starts_words(starts_in: Option<f64>, because: &Option<String>) -> String {
    match (starts_in, because) {
        (None, Some(why)) => t!("始まるまで不明（{why}）", "start unknown ({why})"),
        _ => t!("始まるまで{}{}", "starts in {}{}", human(starts_in), clock(starts_in)),
    }
}

fn print_status(s: &Status) {
    let g = &s.gpu;
    let state = serde_json::to_value(g.state).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
    // "free" means nothing outside the window uses it; with a job running, it is not idle.
    let words = if state == "free" && !s.running.is_empty() {
        t!("窓口の作業が使用中", "in use by the queue")
    } else {
        gpu_words(&state)
    };
    let mut line = format!("GPU: {words}");
    if let Some(u) = g.util {
        line += &t!("  使用率 {u}%", "  util {u}%");
    }
    if let (Some(used), Some(total)) = (g.mem_used, g.mem_total.filter(|t| *t != 0)) {
        line += &format!("  VRAM {:.1}/{:.0} GB", used as f64 / 1024.0, total as f64 / 1024.0);
    }
    println!("{line}");
    if state == "outside" {
        println!("{}", t!("  （何が使っているかは kwb users）", "  (kwb users shows what uses it)"));
    }
    if s.hold {
        println!("{}", t!("本人が止めている（release で再開）", "paused by the owner (kwb release resumes)"));
    }
    if s.mode == "manual" {
        println!(
            "{}",
            t!(
                "順番は手で決めた順（auto で自動に戻す。待ちが空になれば自動に戻る）",
                "the order is set by hand (kwb auto goes back to automatic; so does an empty queue)"
            )
        );
    }
    for r in &s.running {
        let j = &r.job;
        let (id, what, who) = (j.id, describe(&j.label, &j.cmd), j.session.as_deref().unwrap_or(""));
        let (took, left, at) = (human(Some(r.elapsed)), human(r.remaining), clock(r.remaining));
        let light = if j.light { t!("  軽い", "  light") } else { String::new() };
        println!(
            "{}",
            t!(
                "  走っている #{id} {what}  {who}  {took}経過  残り{left}{at}{light}",
                "  running #{id} {what}  {who}  {took} in  {left} left{at}{light}"
            )
        );
        if let Some(at) = j.main_ended {
            let (at, n) = (hhmm(at), j.left.len());
            println!(
                "{}",
                t!(
                    "    コマンドは {at} に終わった。残った{n}個のプロセスを待っている（GPUもCPUもしばらく静かなら、置いて順番を返す。中身は kwb show {id}）",
                    "    the command ended at {at}; waiting for the {n} processes it left (when GPU and CPU stay quiet a while, they are left running and the turn goes on; kwb show {id} lists them)"
                )
            );
        }
    }
    for (n, q) in s.queue.iter().enumerate() {
        let j = &q.job;
        println!(
            "  {}. #{} {}  {}  {}  {}{}{}",
            n + 1,
            j.id,
            describe(&j.label, &j.cmd),
            j.session.as_deref().unwrap_or(""),
            estimate_words(&j.estimate),
            starts_words(q.starts_in, &q.starts_in_unknown_because),
            if j.light { t!("  軽い", "  light") } else { String::new() },
            if q.moved_up_for_waiting {
                t!("  待ちが長いので前に出た", "  moved up after a long wait")
            } else {
                String::new()
            }
        );
    }
    if s.running.is_empty() && s.queue.is_empty() {
        println!("{}", t!("  何も並んでいない", "  nothing queued"));
    }
    for j in &s.serving {
        let since = j.started_at.map(|t| now_secs() - t);
        let (id, what, who, up) = (j.id, describe(&j.label, &j.cmd), j.session.as_deref().unwrap_or(""), human(since));
        println!("{}", t!("  居座り #{id} {what}  {who}  起きて{up}", "  holder #{id} {what}  {who}  up {up}"));
    }
    if !s.recent.is_empty() {
        println!("{}", t!("最近終わった作業", "recently ended"));
        for j in &s.recent {
            println!("  {}  {}", view_ending(j), describe(&j.label, &j.cmd));
        }
    }
    let _ = std::io::stdout().flush();
}

fn now_secs() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Said when a job ended with much more VRAM held than while it ran.
fn left_words(j: &JobDetail) -> Option<String> {
    let mib = j.vram_left?;
    let (id, gb) = (j.id, mib as f64 / 1024.0);
    Some(t!(
        "#{id} のあと VRAM が {gb:.1} GB 増えたまま。登録のないサーバーが残っているなら、kwb serve で起こすと、ほかの作業の前に下ろせる",
        "after #{id}, {gb:.1} GB more VRAM stays in use. If a server it started is still up, start it with kwb serve so it can be let go before other jobs"
    ))
}

fn exit_code_of(j: &JobDetail) -> i32 {
    if j.state == "cancelled" {
        return 130;
    }
    match j.exit_code {
        None => 1, // lost: the result is unknown
        Some(c) if c < 0 => (128 - c) as i32,
        Some(c) => c as i32,
    }
}

/// Ctrl-C, SIGTERM or SIGHUP while watching.
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn catch_stops() {
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler only stores to an atomic. No SA_RESTART: a blocked write or read
        // returns, so the loop sees the stop.
        unsafe {
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = on_stop as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut act.sa_mask);
            libc::sigaction(sig, &act, std::ptr::null_mut());
        }
    }
}

fn stopped() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// When watching ends: stopped, or past the time limit.
#[derive(Clone, Copy)]
struct Watch {
    deadline: Option<Instant>,
}

impl Watch {
    fn over(&self) -> bool {
        stopped() || self.deadline.is_some_and(|d| Instant::now() >= d)
    }

    /// Sleep, waking early when watching is over.
    fn nap(&self, seconds: f64) {
        let until = Instant::now() + Duration::from_secs_f64(seconds);
        while !self.over() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// The daemon may be restarting; try for a while before giving up, but not past the watch.
fn call_patiently<T: DeserializeOwned>(method: &str, path: &str, watch: Watch) -> Result<T, Unreachable> {
    let mut attempt = 0;
    loop {
        match call(method, path, None) {
            Ok(v) => return Ok(v),
            Err(e) if attempt == 19 || watch.over() => return Err(e),
            Err(_) => {
                attempt += 1;
                watch.nap(0.5);
            }
        }
    }
}

enum Copy {
    To(u64),
    /// The reader left (`| head`).
    BrokenPipe,
}

/// Write to standard output without ever blocking past the watch: wait until the output takes
/// at least PIPE_BUF bytes, then write no more than that. Returns how much was written, or None
/// when the reader left.
fn write_out(mut data: &[u8], watch: Watch) -> Option<usize> {
    let mut written = 0;
    while !data.is_empty() {
        let mut pfd = libc::pollfd { fd: 1, events: libc::POLLOUT, revents: 0 };
        // SAFETY: poll on one pollfd we own.
        let ready = unsafe { libc::poll(&mut pfd, 1, 100) };
        if ready > 0 && pfd.revents & (libc::POLLERR | libc::POLLHUP) != 0 && pfd.revents & libc::POLLOUT == 0 {
            return None;
        }
        if ready <= 0 {
            if watch.over() {
                return Some(written);
            }
            continue;
        }
        let n = data.len().min(libc::PIPE_BUF);
        // SAFETY: write from a slice we own.
        let k = unsafe { libc::write(1, data.as_ptr().cast(), n) };
        if k < 0 {
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) | Some(libc::EAGAIN) => {
                    if watch.over() {
                        return Some(written);
                    }
                    continue;
                }
                Some(libc::EPIPE) => return None,
                _ => return Some(written), // the output is unusable; stop copying for now
            }
        }
        written += k as usize;
        data = &data[k as usize..];
    }
    Some(written)
}

/// Copy what the log gained since `pos`, in pieces (a log can be gigabytes), until it is copied
/// or watching is over.
fn copy_log(path: &str, pos: u64, watch: Watch) -> Copy {
    let _ = std::io::stdout().flush(); // what was printed before goes first
    let Ok(mut f) = std::fs::File::open(path) else { return Copy::To(pos) }; // not there yet, or gone
    if f.seek(SeekFrom::Start(pos)).is_err() {
        return Copy::To(pos);
    }
    let mut buf = vec![0u8; 1 << 16];
    let mut pos = pos;
    loop {
        let n = match f.read(&mut buf) {
            Ok(0) | Err(_) => return Copy::To(pos),
            Ok(n) => n,
        };
        match write_out(&buf[..n], watch) {
            None => return Copy::BrokenPipe,
            Some(k) => {
                pos += k as u64;
                if k < n {
                    return Copy::To(pos); // watching is over; the rest waits
                }
            }
        }
        if watch.over() {
            return Copy::To(pos);
        }
    }
}

/// Where the last `lines` lines begin, reading backwards from the end.
pub fn tail_start(path: &Path, lines: u64) -> std::io::Result<u64> {
    let mut f = std::fs::File::open(path)?;
    let end = f.seek(SeekFrom::End(0))?;
    if lines == 0 {
        return Ok(end);
    }
    let mut skip_final_newline = false;
    let mut found: u64 = 0;
    if end > 0 {
        f.seek(SeekFrom::Start(end - 1))?;
        let mut last = [0u8; 1];
        f.read_exact(&mut last)?;
        if last[0] == b'\n' {
            skip_final_newline = true; // the final newline ends the last line; it does not start one
        }
    }
    let mut pos = end;
    let mut block = vec![0u8; 1 << 16];
    while pos > 0 {
        let step = (1u64 << 16).min(pos);
        pos -= step;
        f.seek(SeekFrom::Start(pos))?;
        let chunk = &mut block[..step as usize];
        f.read_exact(chunk)?;
        for i in (0..chunk.len()).rev() {
            if chunk[i] == b'\n' {
                if skip_final_newline {
                    skip_final_newline = false;
                    continue;
                }
                found += 1;
                if found == lines {
                    return Ok(pos + i as u64 + 1);
                }
            }
        }
    }
    Ok(0)
}

fn still_running(id: i64) -> i32 {
    eprintln!(
        "\n{}",
        t!(
            "kawaribanko: #{id} は続いている。続きは kwb wait {id}、ログは kwb logs {id} -f、止めるなら kwb cancel {id}",
            "kawaribanko: #{id} goes on. Wait with kwb wait {id}, follow with kwb logs {id} -f, stop with kwb cancel {id}"
        )
    );
    STILL_RUNNING
}

/// Stream the job's log until it ends. Stopping (Ctrl-C, SIGTERM, SIGHUP) while it waits takes
/// it out of the queue if `cancel_while_queued`; once it runs, it only stops watching. Reaching
/// `limit` only stops watching, waiting or not. `pos` is where in the log to go on from.
fn follow(id: i64, limit: Option<f64>, mut quiet: bool, cancel_while_queued: bool, mut pos: u64) -> i32 {
    catch_stops();
    // Instant, not the wall clock, which jumps after sleep.
    let watch = Watch { deadline: limit.map(|l| Instant::now() + Duration::from_secs_f64(l)) };
    let mut last_note: Option<Instant> = None;
    let mut last_said = String::new();
    let unreachable = || {
        eprintln!(
            "{}",
            t!(
                "kawaribanko: 窓口に届かない。#{id} は続いているはず。続きは kwb wait {id}",
                "kawaribanko: the queue does not answer. #{id} should go on; wait with kwb wait {id}"
            )
        );
        STILL_RUNNING
    };
    loop {
        if stopped() {
            break;
        }
        let Ok(j) = call_patiently::<JobDetail>("GET", &format!("/jobs/{id}"), watch) else {
            if stopped() {
                break;
            }
            if watch.over() {
                return still_running(id);
            }
            return unreachable();
        };
        if j.state == "queued" {
            let Ok(s) = call_patiently::<Status>("GET", "/status", watch) else {
                if stopped() {
                    break;
                }
                if watch.over() {
                    return still_running(id);
                }
                return unreachable();
            };
            if let Some(place) = s.queue.iter().position(|q| q.job.id == id) {
                let mine = &s.queue[place];
                let (n, starts) = (place + 1, starts_words(mine.starts_in, &mine.starts_in_unknown_because));
                let said = t!("#{id} は待ち {n} 番目、{starts}", "#{id} is number {n} in the queue, {starts}");
                if said != last_said || last_note.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
                    eprintln!("kawaribanko: {said}");
                    last_said = said;
                    last_note = Some(Instant::now());
                }
            }
        }
        if !quiet {
            if let Some(log) = &j.log {
                match copy_log(log, pos, watch) {
                    Copy::To(p) => pos = p,
                    Copy::BrokenPipe => {
                        // `| head` has what it wanted; keep only the waiting.
                        quiet = true;
                        if let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null") {
                            use std::os::unix::io::AsRawFd;
                            // SAFETY: both descriptors are open.
                            unsafe { libc::dup2(null.as_raw_fd(), 1) };
                        }
                    }
                }
            }
        }
        if stopped() {
            break;
        }
        if j.state == "serving" {
            let name = j.serve.as_deref().unwrap_or("");
            eprintln!(
                "{}",
                t!(
                    "kawaribanko: #{id} の {name} が起きた。ほかの作業の前に下ろされる（kwb run --uses '{name}' の作業の前は下ろされない）",
                    "kawaribanko: #{id} {name} is up. It is let go before other jobs (not before kwb run --uses '{name}')"
                )
            );
            return 0;
        }
        if !ACTIVE.contains(&j.state.as_str()) {
            let where_log = j.log.as_ref().map(|l| t!("。ログは {l}", "; log: {l}")).unwrap_or_default();
            eprintln!("kawaribanko: {}{where_log}", detail_ending(&j));
            if let Some(words) = left_words(&j) {
                eprintln!("kawaribanko: {words}");
            }
            return exit_code_of(&j);
        }
        // The command gave up on what it started (a follower that saw its training slow down): the
        // caller hears it now, not when the rest ends. With 0 nothing is wrong, and the job's end
        // is waited for. What ends by itself moments later (a log filter) still gets to.
        let settled = j.main_ended.is_some_and(|at| now_secs() - at >= LEFT_GRACE);
        if let Some(code) = j.main_exit.filter(|&c| c != 0 && settled) {
            eprintln!(
                "{}",
                t!(
                    "\nkawaribanko: #{id} のコマンドは終了コード {code} で終わったが、起こしたものがまだ動いていて、順番も持ったまま。中身は kwb show {id}、止めるなら kwb cancel {id}",
                    "\nkawaribanko: the command of #{id} ended with exit code {code}, but what it started still runs and keeps the turn. See kwb show {id}; stop it with kwb cancel {id}"
                )
            );
            return code as i32;
        }
        if watch.over() {
            return still_running(id); // only stops watching, waiting or not
        }
        watch.nap(0.5);
    }
    // Stopped.
    if cancel_while_queued {
        // The daemon decides under its lock whether it is still waiting.
        let reason = t!(
            "並べたコマンドが待っているあいだに止められた",
            "the command that queued it was stopped while it waited"
        );
        let body = json!({"reason": reason, "if_queued": true});
        if let Ok(r) = call::<Value>("POST", &format!("/jobs/{id}/cancel"), Some(&body)) {
            if r.get("result").and_then(Value::as_str) == Some("cancelled") {
                eprintln!(
                    "\n{}",
                    t!("kawaribanko: 待っていた #{id} を取り消した", "kawaribanko: cancelled #{id}, which was waiting")
                );
                return 130;
            }
        }
    }
    still_running(id)
}

/// Agents' shells cut a command after a few minutes; return before that, leaving the job
/// running. A person at a terminal waits as long as it takes.
fn default_limit() -> Option<f64> {
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        None
    } else {
        Some(8.0 * 60.0)
    }
}

fn limit_of(given: Option<f64>) -> Option<f64> {
    match given {
        Some(0.0) => None,
        Some(l) => Some(l),
        None => default_limit(),
    }
}

fn cmd_holder(name: Option<String>, remove: bool, release: Vec<String>) -> i32 {
    let all: Value = must(call("GET", "/holders", None));
    let Some(name) = name else {
        let all = all.as_object().cloned().unwrap_or_default();
        if all.is_empty() {
            println!("{}", t!("居座りはない", "no holders"));
        }
        for (name, argv) in all {
            let words: Vec<&str> = argv.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            println!("{name}\t{}", words.join(" "));
        }
        return 0;
    };
    if remove || !release.is_empty() {
        let release = if remove { Value::Null } else { json!(release) };
        must::<Value>(call("POST", "/holders", Some(&json!({"name": name, "release": release}))));
        return 0;
    }
    match all.get(&name).and_then(Value::as_array) {
        Some(argv) => {
            println!("{}", argv.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "));
            0
        }
        None => {
            eprintln!("{}", t!("kawaribanko: {name} という居座りはない", "kawaribanko: no holder named {name}"));
            1
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn cmd_run(
    label: Option<String>,
    key: Option<String>,
    eta: Option<f64>,
    light: bool,
    after: Option<i64>,
    detach: bool,
    quiet: bool,
    wait_limit: Option<f64>,
    submit_id: Option<String>,
    uses: Option<String>,
    serve: Option<(String, Option<String>)>,
    mut cmd: Vec<String>,
) -> i32 {
    if cmd.first().map(String::as_str) == Some("--") {
        cmd.remove(0);
    }
    if cmd.is_empty() {
        fail(t!("kawaribanko: -- のあとにコマンドがない", "kawaribanko: no command after --"));
    }
    ensure_daemon();
    let cwd = std::env::current_dir().unwrap_or_else(|e| {
        fail(t!("kawaribanko: いまの場所が分からない: {e}", "kawaribanko: cannot tell the current folder: {e}"))
    });
    let Some(cwd) = cwd.to_str() else {
        fail(t!(
            "kawaribanko: いまの場所の名前が UTF-8 でないので渡せない",
            "kawaribanko: the current folder's name is not UTF-8"
        ))
    };
    let mut env = serde_json::Map::new();
    for (k, v) in std::env::vars_os() {
        match (k.to_str(), v.to_str()) {
            (Some(k), Some(v)) => {
                env.insert(k.into(), Value::String(v.into()));
            }
            _ => eprintln!(
                "{}",
                t!(
                    "kawaribanko: UTF-8 でない環境変数 {} は作業に渡さない",
                    "kawaribanko: {} is not UTF-8; the job does not get it",
                    k.to_string_lossy()
                )
            ),
        }
    }
    let (serve, ready) = serve.unzip();
    let body = json!({
        "cmd": cmd, "cwd": cwd, "env": env, "label": label, "key": key, "eta": eta,
        "light": light, "after": after, "session": who(), "uses": uses, "serve": serve, "ready": ready.flatten(),
        // One mark for every resend, also when an empty one was given.
        "submit_id": submit_id.filter(|s| !s.is_empty()).unwrap_or_else(|| crate::store::random_hex(16)),
    });
    let mut attempt = 0;
    let id = loop {
        // Sent again with the same submit_id, so it cannot be queued twice.
        match call_t::<Value>("POST", "/jobs", Some(&body), 10.0) {
            Ok(v) => {
                break v
                    .get("id")
                    .and_then(Value::as_i64)
                    .unwrap_or_else(|| fail(t!("kawaribanko: 番号が返らなかった", "kawaribanko: no job ID came back")))
            }
            Err(Unreachable(e)) if attempt == 4 => {
                fail(t!("kawaribanko: 窓口に届かない: {e}", "kawaribanko: the queue does not answer: {e}"))
            }
            Err(_) => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(500));
                ensure_daemon();
            }
        }
    };
    eprintln!("{}", t!("kawaribanko: #{id} を並べた", "kawaribanko: queued #{id}"));
    if detach {
        println!("{id}");
        return 0;
    }
    follow(id, limit_of(wait_limit), quiet, true, 0)
}

/// The log so far; with -f, then the rest as `kwb wait --logs` would show it (the same time
/// limit whether or not the job has started).
fn cmd_logs(id: i64, follow_on: bool, tail: Option<i64>, timeout: Option<f64>) -> i32 {
    if tail.is_some_and(|t| t < 0) {
        fail(t!("kawaribanko: --tail は0以上", "kawaribanko: --tail must be 0 or more"));
    }
    let j: JobDetail = must(call("GET", &format!("/jobs/{id}"), None));
    let active = ACTIVE.contains(&j.state.as_str());
    let mut pos = 0;
    let readable = j.log.as_ref().filter(|l| Path::new(l).is_file());
    match readable {
        Some(log) => {
            pos = match tail {
                Some(n) => tail_start(Path::new(log), n as u64).unwrap_or(0),
                None => 0,
            };
            match copy_log(log, pos, Watch { deadline: None }) {
                Copy::To(p) => pos = p,
                Copy::BrokenPipe if follow_on && active => {
                    // As in `follow`: stop copying, but still wait for the end and its code.
                    return follow(id, limit_of(timeout), true, false, pos);
                }
                Copy::BrokenPipe => return 0,
            }
        }
        None => {
            // Not written yet, or already tidied away.
            if !follow_on || !active {
                eprintln!(
                    "{}",
                    t!(
                        "kawaribanko: #{id} のログはない（{}）",
                        "kawaribanko: #{id} has no log ({})",
                        state_words(&j.state, kawaribanko_client::ja())
                    )
                );
            }
        }
    }
    if follow_on && active {
        return follow(id, limit_of(timeout), false, false, pos);
    }
    0
}

fn cmd_show(id: i64, as_json: bool) -> i32 {
    let j: JobDetail = must(call("GET", &format!("/jobs/{id}"), None));
    if as_json {
        println!("{}", serde_json::to_string_pretty(&j).unwrap_or_default());
        return 0;
    }
    println!("#{} {}  {}", j.id, describe(&j.label, &j.cmd), j.session.as_deref().unwrap_or(""));
    println!("{}", t!("  状態: {}", "  state: {}", detail_ending(&j)));
    if let Some(started) = j.started_at {
        let end = j.ended_at.unwrap_or_else(now_secs);
        let took = human(Some(end - started));
        let still = match (j.ended_at, j.state.as_str()) {
            (None, "serving") => t!("（居座っている）", " (up as a holder)"),
            (None, _) => t!("（走っている）", " (running)"),
            _ => String::new(),
        };
        println!("{}", t!("  かかった時間: {took}{still}", "  took: {took}{still}"));
    }
    println!("{}", t!("  コマンド: {}", "  command: {}", j.cmd.join(" ")));
    println!("{}", t!("  場所: {}", "  folder: {}", j.cwd));
    if let Some(log) = &j.log {
        println!("{}", t!("  ログ: {log}", "  log: {log}"));
    }
    if let Some(words) = left_words(&j) {
        println!("  {words}");
    }
    if let Some(at) = j.main_ended {
        println!(
            "{}",
            t!(
                "  コマンドは {} に終わった。残っているプロセス:",
                "  the command ended at {}; processes left:",
                hhmm(at)
            )
        );
        for p in &j.left {
            println!("    {p}");
        }
    }
    0
}

fn cmd_cancel(id: i64, force: bool) -> i32 {
    let reason = if force {
        t!("kwb cancel で取り消した（{}）、強制", "cancelled with kwb cancel ({}), forced", who())
    } else {
        t!("kwb cancel で取り消した（{}）", "cancelled with kwb cancel ({})", who())
    };
    let r: Value = must(call("POST", &format!("/jobs/{id}/cancel"), Some(&json!({"reason": reason, "force": force}))));
    let result = r.get("result").and_then(Value::as_str).unwrap_or("");
    let words = match result {
        "cancelled" => t!("待っていた #{id} を取り消した", "cancelled #{id}, which was waiting"),
        "stopping" => {
            let sig = if force { "SIGKILL" } else { "SIGTERM" };
            t!(
                "#{id} を止めている（{sig}）。止まらなければ --force",
                "stopping #{id} ({sig}); if it does not stop, --force"
            )
        }
        "ended" => t!("#{id} はもう終わっている", "#{id} has already ended"),
        "missing" => t!("#{id} という作業はない", "no job #{id}"),
        other => format!("#{id}: {other}"),
    };
    eprintln!("kawaribanko: {words}");
    if matches!(result, "cancelled" | "stopping") {
        print_status(&must(call("GET", "/status", None)));
        0
    } else {
        1
    }
}

/// `kwb __unserve ID HOME`: the release command of a server from `kwb serve`, for the daemon at
/// HOME. Stops it and waits until it is gone (SIGKILL after half a minute), within the minute the
/// supervisor gives a release.
pub fn unserve(args: &[std::ffi::OsString]) -> i32 {
    let (Some(id), Some(home)) =
        (args.first().and_then(|a| a.to_str()).and_then(|a| a.parse::<i64>().ok()), args.get(1))
    else {
        eprintln!("usage: kwb __unserve ID HOME");
        return 2;
    };
    std::env::set_var("KAWARIBANKO_HOME", home); // one thread yet
    let began = Instant::now();
    let mut force = false;
    // The daemon may be restarting: it is asked again until the time is up.
    let mut asked = false;
    loop {
        let deadline = began + Duration::from_secs(if force { 55 } else { 30 });
        while Instant::now() < deadline {
            if !asked {
                let reason = t!("ほかの作業のために下ろした", "let go for another job");
                let body = json!({"reason": reason, "force": force});
                asked = call::<Value>("POST", &format!("/jobs/{id}/cancel"), Some(&body)).is_ok();
            }
            match call::<JobDetail>("GET", &format!("/jobs/{id}"), None) {
                Ok(j) if ACTIVE.contains(&j.state.as_str()) || j.state == "serving" => {}
                Ok(_) => return 0,
                Err(_) => {}
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        if !asked {
            eprintln!(
                "{}",
                t!(
                    "kawaribanko: 窓口に届かず、#{id} を下ろせなかった",
                    "kawaribanko: the queue does not answer; #{id} was not let go"
                )
            );
            return 1;
        }
        asked = false;
        if force {
            eprintln!("{}", t!("kawaribanko: #{id} が止まらない", "kawaribanko: #{id} does not stop"));
            return 1;
        }
        force = true;
    }
}

/// `kwb NAME ARGS...` with no such command: the program `kwb-NAME`, from beside this kwb or
/// from PATH, takes over this process. It gets `KWB` (this kwb), so it calls back the same one.
/// Where `kwb-NAME` is: beside kwb, else on PATH.
pub fn integration_path(name: &str) -> Option<std::path::PathBuf> {
    let program = format!("kwb-{name}");
    let beside = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join(&program)));
    beside.filter(|p| p.is_file()).or_else(|| crate::gpu::which(&program).map(std::path::PathBuf::from))
}

pub fn external(words: Vec<OsString>) -> i32 {
    use std::os::unix::process::CommandExt;
    let Some((name, rest)) = words.split_first() else { return 2 };
    let program = format!("kwb-{}", name.to_string_lossy());
    let path = integration_path(&name.to_string_lossy()).unwrap_or_else(|| std::path::PathBuf::from(&program));
    let e = std::process::Command::new(&path).args(rest).env("KWB", me()).exec();
    if e.kind() == std::io::ErrorKind::NotFound {
        eprintln!(
            "{}",
            t!(
                "kawaribanko: {} というコマンドはない（{program} も見つからない）。kwb --help で一覧が出る",
                "kawaribanko: no command {} (and no {program} found). kwb --help lists them",
                name.to_string_lossy()
            )
        );
    } else {
        eprintln!("{}", t!("kawaribanko: {program} を起こせない: {e}", "kawaribanko: cannot start {program}: {e}"));
    }
    2
}

pub fn main(args: Vec<std::ffi::OsString>) -> i32 {
    // Arguments that are not UTF-8 are refused by clap with a message, not a panic.
    use clap::FromArgMatches;
    let cli = Cli::from_arg_matches(&command().get_matches_from(args)).unwrap_or_else(|e| e.exit());
    match cli.command {
        Cmd::Daemon => daemon::serve(),
        Cmd::External(words) => external(words),
        Cmd::Setup { yes, lang } => crate::setup::setup(yes, lang),
        Cmd::Doctor => crate::setup::doctor(),
        Cmd::Run { label, key, eta, light, after, detach, quiet, wait_limit, submit_id, uses, cmd } => {
            cmd_run(label, key, eta, light, after, detach, quiet, wait_limit, submit_id, uses, None, cmd)
        }
        Cmd::Serve { name, ready, label, after, detach, wait_limit, submit_id, cmd } => {
            let label = label.or_else(|| Some(name.clone()));
            let key = Some(format!("serve:{name}"));
            // An empty check is no check: sh -c "" would pass at once anyway.
            let ready = ready.filter(|r| !r.trim().is_empty());
            let serve = Some((name, ready));
            cmd_run(label, key, None, false, after, detach, false, wait_limit, submit_id, None, serve, cmd)
        }
        other => {
            if !matches!(other, Cmd::Wait { .. } | Cmd::Logs { .. } | Cmd::Feed) {
                // One-shot output: a reader that leaves (`kwb status | head`) ends kwb quietly, as
                // with other Unix tools, instead of a panic on the next print.
                // SAFETY: restoring the default action.
                unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
            }
            ensure_daemon();
            match other {
                Cmd::Status { json: as_json } => {
                    let s: Value = must(call("GET", "/status", None));
                    if as_json {
                        println!("{}", serde_json::to_string_pretty(&s).unwrap_or_default());
                    } else {
                        print_status(&must(
                            serde_json::from_value(s)
                                .map_err(|e| Unreachable(std::io::Error::new(std::io::ErrorKind::InvalidData, e))),
                        ));
                    }
                    0
                }
                Cmd::Wait { id, timeout, logs } => follow(id, limit_of(timeout), !logs, false, 0),
                Cmd::Logs { id, follow: f, tail, timeout } => cmd_logs(id, f, tail, timeout),
                Cmd::Show { id, json: as_json } => cmd_show(id, as_json),
                Cmd::Holder { name, remove, release } => cmd_holder(name, remove, release),
                Cmd::Users => {
                    let users: Vec<GpuUser> = must(call_t("GET", "/users", None, 30.0));
                    for u in users {
                        println!("  {:7} {:>7}  {}", u.place, u.pid, u.name);
                    }
                    0
                }
                Cmd::Hold | Cmd::Release | Cmd::Auto => {
                    let path = match other {
                        Cmd::Hold => "/hold",
                        Cmd::Release => "/release",
                        _ => "/auto",
                    };
                    must(call::<Value>("POST", path, None));
                    print_status(&must(call("GET", "/status", None)));
                    0
                }
                Cmd::Move { id, top, last, before } => {
                    let s: Status = must(call("GET", "/status", None));
                    let body = json!({"id": id, "top": top, "last": last, "before": before, "version": s.version});
                    let r: Value = must(call("POST", "/move", Some(&body)));
                    if r.get("ok") != Some(&Value::Bool(true)) {
                        fail(t!(
                            "kawaribanko: 動かせなかった（待っていない作業か、そのあいだに順番が変わった）",
                            "kawaribanko: could not move it (not a waiting job, or the order changed meanwhile)"
                        ));
                    }
                    print_status(&must(call("GET", "/status", None)));
                    0
                }
                Cmd::Cancel { id, force } => cmd_cancel(id, force),
                Cmd::Feed => crate::feed::run(),
                Cmd::Daemon
                | Cmd::Run { .. }
                | Cmd::Serve { .. }
                | Cmd::External(_)
                | Cmd::Setup { .. }
                | Cmd::Doctor => {
                    unreachable!()
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_daemon_does_not_inherit_keys_or_a_job_token() {
        let vars = [
            ("API_KEY", "x"),
            ("KAWARIBANKO_JOB", "t"),
            ("KAWARIBANKO_PORT", "1"),
            ("KAWARIBANKO_FAKE_GPU", "/x"),
            ("KAWARIBANKO_LOCK", "/y"),
            ("HOME", "/h"),
            ("PATH", "/bin"),
        ];
        let env = daemon_env(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        for gone in ["API_KEY", "KAWARIBANKO_FAKE_GPU", "KAWARIBANKO_LOCK", "KAWARIBANKO_JOB"] {
            assert_eq!(get(gone), None, "{gone}");
        }
        assert_eq!(get("KAWARIBANKO_PORT"), Some("1"));
        assert_eq!(get("HOME"), Some("/h"));
        assert_eq!(get("PATH"), Some("/bin:/usr/lib/wsl/lib"));
    }

    #[test]
    fn tail_start_finds_the_last_lines() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("log");
        std::fs::write(&f, b"a\nb\nc\n").unwrap();
        let data = std::fs::read(&f).unwrap();
        assert_eq!(&data[tail_start(&f, 2).unwrap() as usize..], b"b\nc\n");
        assert_eq!(&data[tail_start(&f, 9).unwrap() as usize..], data.as_slice());
        assert_eq!(&data[tail_start(&f, 0).unwrap() as usize..], b"");
        std::fs::write(&f, b"a\nb\nprogress 40%").unwrap(); // a line still being written
        assert_eq!(tail_start(&f, 0).unwrap(), 16);
        assert_eq!(&std::fs::read(&f).unwrap()[tail_start(&f, 1).unwrap() as usize..], b"progress 40%");
    }

    #[test]
    fn durations_read_like_people_write_them() {
        assert_eq!(parse_duration("0"), Ok(0.0));
        assert_eq!(parse_duration("1h30m"), Ok(5400.0));
        assert_eq!(parse_duration("90s"), Ok(90.0));
        assert_eq!(parse_duration(" 40m "), Ok(2400.0));
        for bad in ["", "5", "m", "30m1h", "1h1h", "1.5h", "-1m", "99999999999999999999h"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn times_and_names_for_people() {
        assert_eq!(human(None), t!("不明", "unknown"));
        assert_eq!(human(Some(59.9)), t!("59秒", "59s"));
        assert_eq!(human(Some(125.0)), t!("2分", "2m"));
        assert_eq!(human(Some(3720.0)), t!("1時間2分", "1h 2m"));
        let long: Vec<String> = vec!["x".repeat(70)];
        let d = describe(&None, &long);
        assert_eq!(d.chars().count(), 57);
        assert_eq!(describe(&Some("ラベル".into()), &long), "ラベル");
    }
}
