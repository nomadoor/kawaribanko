//! Notifications, only when something is stuck and someone has to act: GPU work outside the
//! window keeping the queue waiting, a pause left on while jobs wait, a job running far past
//! its estimate. Each is told once while it lasts; nothing is told about jobs that just start
//! or end. They are Windows notifications; the window never comes out on its own.

use std::collections::HashSet;

use serde_json::Value;

/// How long the queue waits on GPU work outside the window before it is told.
const OUTSIDE_WAIT: f64 = 180.0;
/// How long the queue waits on a pause before it is told.
const HOLD_WAIT: f64 = 600.0;
/// A job is far past its estimate at twice the estimate and five minutes over.
const OVER_FACTOR: f64 = 2.0;
const OVER_MARGIN: f64 = 300.0;

#[derive(Default)]
pub struct News {
    outside: bool,
    hold: bool,
    over: HashSet<i64>,
}

fn minutes(seconds: f64) -> i64 {
    ((seconds / 60.0).floor() as i64).max(1)
}

impl News {
    /// What to tell, as (title, body), on a status from the daemon.
    pub fn see(&mut self, st: &Value) -> Vec<(String, String)> {
        let mut told = Vec::new();
        let queue = st.get("queue").and_then(|q| q.as_array()).cloned().unwrap_or_default();
        let longest = queue.iter().filter_map(|j| j.get("waited").and_then(|w| w.as_f64())).fold(0.0_f64, f64::max);
        let hold = st.get("hold").and_then(|h| h.as_bool()).unwrap_or(false);
        let outside = st.pointer("/gpu/state").and_then(|g| g.as_str()) == Some("outside");
        let n = queue.len();

        let stuck_outside = !hold && outside && n > 0 && longest >= OUTSIDE_WAIT;
        if stuck_outside && !self.outside {
            told.push((
                "GPUが窓口の外で使われています".into(),
                format!("{n}件が待っています（最長{}分）。外の作業が終われば順に始まります", minutes(longest)),
            ));
        }
        self.outside = stuck_outside;

        let stuck_hold = hold && n > 0 && longest >= HOLD_WAIT;
        if stuck_hold && !self.hold {
            told.push((
                "一時停止したままです".into(),
                format!("{n}件が待っています（最長{}分）。トレイのメニューの「再開」で始まります", minutes(longest)),
            ));
        }
        self.hold = stuck_hold;

        let running = st.get("running").and_then(|r| r.as_array()).cloned().unwrap_or_default();
        let mut still = HashSet::new();
        for job in &running {
            let (Some(id), Some(elapsed)) =
                (job.get("id").and_then(|i| i.as_i64()), job.get("elapsed").and_then(|e| e.as_f64()))
            else {
                continue;
            };
            let Some(eta) = job.pointer("/estimate/seconds").and_then(|e| e.as_f64()).filter(|e| *e > 0.0) else {
                continue;
            };
            if elapsed >= (eta * OVER_FACTOR).max(eta + OVER_MARGIN) {
                still.insert(id);
                if !self.over.contains(&id) {
                    let label = job.get("label").and_then(|l| l.as_str()).unwrap_or("");
                    told.push((
                        format!("#{id} が見込みを大きく超えています"),
                        format!("{label}　見込み{}分のところ{}分経過", minutes(eta), minutes(elapsed))
                            .trim()
                            .to_string(),
                    ));
                }
            }
        }
        self.over = still;
        told
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn status(gpu: &str, hold: bool, waited: &[f64], running: Value) -> Value {
        let queue: Vec<Value> = waited.iter().map(|w| json!({ "waited": w })).collect();
        json!({ "gpu": { "state": gpu }, "hold": hold, "queue": queue, "running": running })
    }

    #[test]
    fn outside_work_is_told_once_after_three_minutes_of_waiting() {
        let mut news = News::default();
        assert!(news.see(&status("outside", false, &[100.0], json!([]))).is_empty());
        let told = news.see(&status("outside", false, &[200.0, 30.0], json!([])));
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].0, "GPUが窓口の外で使われています");
        assert!(told[0].1.starts_with("2件が待っています（最長3分）"));
        // Told once while it lasts, again after it ended and came back.
        assert!(news.see(&status("outside", false, &[260.0], json!([]))).is_empty());
        assert!(news.see(&status("free", false, &[270.0], json!([]))).is_empty());
        assert_eq!(news.see(&status("outside", false, &[400.0], json!([]))).len(), 1);
    }

    #[test]
    fn a_short_flicker_or_an_empty_queue_tells_nothing() {
        let mut news = News::default();
        assert!(news.see(&status("outside", false, &[], json!([]))).is_empty());
        assert!(news.see(&status("outside", false, &[10.0], json!([]))).is_empty());
    }

    #[test]
    fn a_pause_left_on_is_told_after_ten_minutes() {
        let mut news = News::default();
        assert!(news.see(&status("free", true, &[500.0], json!([]))).is_empty());
        let told = news.see(&status("outside", true, &[700.0], json!([])));
        assert_eq!(told.len(), 1, "a pause is told, not the outside work it hides");
        assert_eq!(told[0].0, "一時停止したままです");
    }

    #[test]
    fn a_job_far_past_its_estimate_is_told_once() {
        let mut news = News::default();
        let job = |elapsed: f64| json!([{ "id": 7, "label": "動画の生成", "elapsed": elapsed, "estimate": { "seconds": 120.0 } }]);
        // Twice the estimate is not yet five minutes over.
        assert!(news.see(&status("free", false, &[], job(300.0))).is_empty());
        let told = news.see(&status("free", false, &[], job(430.0)));
        assert_eq!(
            told,
            vec![("#7 が見込みを大きく超えています".into(), "動画の生成　見込み2分のところ7分経過".into())]
        );
        assert!(news.see(&status("free", false, &[], job(500.0))).is_empty());
        // No estimate, nothing to be past.
        let unknown = json!([{ "id": 8, "elapsed": 9999.0, "estimate": { "seconds": null } }]);
        assert!(news.see(&status("free", false, &[], unknown)).is_empty());
    }
}
