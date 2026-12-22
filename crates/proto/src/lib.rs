//! What the kawaribanko daemon says about the queue: the JSON of `GET /status`, `GET /jobs/ID`
//! and `GET /users`. The daemon, the CLI and the widget share these types, so a field changed on
//! one side is changed on all of them.

use serde::{Deserialize, Serialize};

/// The secret every request carries, from `<home>/token`.
pub const CLIENT_HEADER: &str = "X-Kawaribanko";

/// What the GPU is doing as far as the window can tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuState {
    /// Nobody outside the window uses it; the next job may start.
    Free,
    /// Someone outside the window uses it; nothing new starts.
    Outside,
    /// It cannot be read (nvidia-smi failed or hangs); nothing new starts.
    Unmeasurable,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Gpu {
    pub state: GpuState,
    pub util: Option<i64>,
    pub mem_used: Option<i64>,
    pub mem_total: Option<i64>,
}

/// How long a job is expected to take.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Estimate {
    pub seconds: Option<f64>,
    pub low: Option<f64>,
    pub high: Option<f64>,
    pub count: i64,
    /// "history", "declared" or "unknown".
    pub source: String,
}

impl Estimate {
    pub fn unknown() -> Self {
        Estimate { seconds: None, low: None, high: None, count: 0, source: "unknown".into() }
    }
}

/// One job as the queue shows it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JobView {
    pub id: i64,
    pub label: Option<String>,
    pub cmd: Vec<String>,
    pub session: Option<String>,
    pub light: bool,
    pub after: Option<i64>,
    pub submitted_at: f64,
    pub started_at: Option<f64>,
    pub ended_at: Option<f64>,
    pub state: String,
    pub exit_code: Option<i64>,
    pub reason: Option<String>,
    pub log: Option<String>,
    pub estimate: Estimate,
    /// When the command itself ended while what it started still runs (epoch seconds).
    #[serde(default)]
    pub main_ended: Option<f64>,
    /// What it left running then: "pid command" each.
    #[serde(default)]
    pub left: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunningJob {
    #[serde(flatten)]
    pub job: JobView,
    pub elapsed: f64,
    pub remaining: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueuedJob {
    #[serde(flatten)]
    pub job: JobView,
    /// Seconds until it is expected to start; None when that cannot be said.
    pub starts_in: Option<f64>,
    pub starts_in_unknown_because: Option<String>,
    pub waited: f64,
    /// It went ahead of shorter jobs because it waited too long (auto order only).
    pub moved_up_for_waiting: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub gpu: Gpu,
    /// The owner paused the window: nothing new starts.
    pub hold: bool,
    /// "auto" or "manual" (the owner set the order by hand).
    pub mode: String,
    /// Bumped on every change of the queue; `POST /move` must name the version it looked at.
    pub version: i64,
    /// The daemon has matched its database with what really runs.
    pub ready: bool,
    pub running: Vec<RunningJob>,
    pub queue: Vec<QueuedJob>,
    pub recent: Vec<JobView>,
    /// Servers started with `kwb serve` that are up: holders, out of the queue.
    #[serde(default)]
    pub serving: Vec<JobView>,
    /// The daemon's own version and process, so a client can tell an old daemon left running.
    #[serde(default)]
    pub daemon: Option<DaemonInfo>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub version: String,
    pub pid: u32,
}

/// One job in full (`GET /jobs/ID`), without its environment or token.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JobDetail {
    pub id: i64,
    pub label: Option<String>,
    pub key: Option<String>,
    pub cmd: Vec<String>,
    pub cwd: String,
    pub session: Option<String>,
    pub light: bool,
    pub after: Option<i64>,
    pub eta_declared: Option<f64>,
    pub state: String,
    pub submitted_at: f64,
    pub started_at: Option<f64>,
    pub ended_at: Option<f64>,
    pub exit_code: Option<i64>,
    pub pid: Option<i64>,
    pub cancel: i64,
    pub log: Option<String>,
    pub reason: Option<String>,
    /// For `kwb serve`: the holder name of the server.
    #[serde(default)]
    pub serve: Option<String>,
    /// MiB the card still held more after the job than at its lowest while it ran, when that
    /// was a lot: something the job started kept its memory.
    #[serde(default)]
    pub vram_left: Option<i64>,
    /// When the command itself ended while what it started still runs (epoch seconds).
    #[serde(default)]
    pub main_ended: Option<f64>,
    /// The command's own exit code then. `exit_code` stays empty until the job ends.
    #[serde(default)]
    pub main_exit: Option<i64>,
    /// What it left running then: "pid command" each.
    #[serde(default)]
    pub left: Vec<String>,
}

/// A process connected to the GPU that is not one of the window's jobs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GpuUser {
    /// "wsl" or "windows".
    #[serde(rename = "where")]
    pub place: String,
    pub pid: i64,
    pub name: String,
}

pub const ACTIVE: [&str; 3] = ["queued", "starting", "running"];

/// The states in words, for people.
pub fn state_words(state: &str, ja: bool) -> &str {
    let (j, e) = match state {
        "queued" => ("待っている", "waiting"),
        "starting" => ("始めるところ", "starting"),
        "running" => ("走っている", "running"),
        "serving" => ("居座っている", "up as a holder"),
        "done" => ("成功した", "succeeded"),
        "failed" => ("失敗した", "failed"),
        "cancelled" => ("取り消された", "cancelled"),
        "lost" => ("結果が分からないまま終わった", "ended with no result known"),
        other => (other, other),
    };
    if ja {
        j
    } else {
        e
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_entries_carry_their_job_fields_at_the_top_level() {
        let q = QueuedJob {
            job: JobView {
                id: 3,
                label: None,
                cmd: vec!["true".into()],
                session: None,
                light: false,
                after: None,
                submitted_at: 1.0,
                started_at: None,
                ended_at: None,
                state: "queued".into(),
                exit_code: None,
                reason: None,
                log: None,
                estimate: Estimate::unknown(),
                main_ended: None,
                left: Vec::new(),
            },
            starts_in: None,
            starts_in_unknown_because: None,
            waited: 0.0,
            moved_up_for_waiting: false,
        };
        let v: serde_json::Value = serde_json::to_value(&q).unwrap();
        assert_eq!(v["id"], 3);
        assert!(v["starts_in"].is_null()); // present, not left out: readers index it
    }
}
