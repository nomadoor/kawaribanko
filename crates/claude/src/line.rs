//! `kwb claude line`: the window in one short line, for a status line (Claude Code's `statusLine`).
//! It only asks: when the daemon is not up it prints nothing and never starts one, and it gives
//! up quickly, because a slow status line holds the next one back.

use kawaribanko_client::proto::Status;
use kawaribanko_client::t;

fn label_of(label: Option<&str>, cmd: &[String]) -> String {
    let name = label.map(str::to_string).unwrap_or_else(|| cmd.join(" "));
    let short: String = name.chars().take(24).collect();
    if short.chars().count() < name.chars().count() {
        format!("{short}…")
    } else {
        short
    }
}

pub fn line_of(s: &Status) -> String {
    let n = s.queue.len();
    let wait = if n == 0 { String::new() } else { t!(" · 待ち{n}", " · {n} waiting") };
    if s.hold {
        return t!("GPU 一時停止中{wait}", "GPU paused{wait}");
    }
    // The job that ends soonest says how long until the GPU frees up.
    let soonest = s
        .running
        .iter()
        .min_by(|a, b| a.remaining.unwrap_or(f64::INFINITY).total_cmp(&b.remaining.unwrap_or(f64::INFINITY)));
    if let Some(r) = soonest {
        let others = s.running.len().saturating_sub(1);
        let more = if others > 0 { t!(" ほか{others}", " +{others}") } else { String::new() };
        let left = r.remaining.map(|l| kawaribanko_client::human(Some(l)));
        let left = left.map(|l| t!(" · 残り{l}", " · {l} left")).unwrap_or_default();
        return format!("GPU {}{more}{left}{wait}", label_of(r.job.label.as_deref(), &r.job.cmd));
    }
    let state = serde_json::to_value(s.gpu.state).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
    match state.as_str() {
        "outside" => t!("GPU 窓口の外で使用中{wait}", "GPU in use outside the queue{wait}"),
        _ if n > 0 => t!("GPU 待ち{n}", "GPU {n} waiting"),
        _ => t!("GPU 空き", "GPU free"),
    }
}

pub fn main() -> i32 {
    // Claude Code sends the session as JSON on stdin; this line does not need it.
    let Ok((200, body)) = kawaribanko_client::call("GET", "/status", None, std::time::Duration::from_millis(800))
    else {
        return 0;
    };
    if let Ok(s) = serde_json::from_value::<Status>(body) {
        println!("{}", line_of(&s));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn status(v: serde_json::Value) -> Status {
        let job = |id: i64, label: &str| {
            json!({"id": id, "label": label, "cmd": ["x"], "session": null, "light": false, "after": null,
                "submitted_at": 0.0, "started_at": null, "ended_at": null, "state": "running", "exit_code": null,
                "reason": null, "log": null, "estimate": {"seconds": null, "low": null, "high": null, "count": 0, "source": "unknown"}})
        };
        let mut base = json!({"gpu": {"state": "free", "util": null, "mem_used": null, "mem_total": null},
            "hold": false, "mode": "auto", "version": 1, "ready": true, "running": [], "queue": [], "recent": []});
        for (k, val) in v.as_object().unwrap() {
            base[k] = val.clone();
        }
        let fill = |list: &mut serde_json::Value, extra: serde_json::Value| {
            for (i, item) in list.as_array_mut().unwrap().iter_mut().enumerate() {
                let mut j = job(i as i64 + 1, item["label"].as_str().unwrap_or("job"));
                for (k, val) in extra.as_object().unwrap() {
                    j[k] = val.clone();
                }
                for (k, val) in item.as_object().unwrap() {
                    j[k] = val.clone();
                }
                *item = j;
            }
        };
        fill(&mut base["running"], json!({"elapsed": 1.0, "remaining": null}));
        fill(
            &mut base["queue"],
            json!({"starts_in": null, "starts_in_unknown_because": null, "waited": 0.0, "moved_up_for_waiting": false}),
        );
        serde_json::from_value(base).unwrap()
    }

    #[test]
    fn says_what_runs_and_when_it_frees() {
        let s = status(json!({"running": [{"label": "ComfyUI krea2", "remaining": 200.0}], "queue": [{}, {}]}));
        assert_eq!(line_of(&s), t!("GPU ComfyUI krea2 · 残り3分 · 待ち2", "GPU ComfyUI krea2 · 3m left · 2 waiting"));
        let s = status(json!({"running": [{"label": "a", "remaining": 500.0}, {"label": "b", "remaining": 30.0}]}));
        assert_eq!(line_of(&s), t!("GPU b ほか1 · 残り30秒", "GPU b +1 · 30s left"));
        let s = status(json!({"running": [{"label": "まだ見込みのない、とても長い名前のレンダリング作業"}]}));
        assert_eq!(line_of(&s), "GPU まだ見込みのない、とても長い名前のレンダリング作…");
    }

    #[test]
    fn says_why_nothing_runs() {
        assert_eq!(line_of(&status(json!({}))), t!("GPU 空き", "GPU free"));
        assert_eq!(
            line_of(&status(json!({"hold": true, "queue": [{}]}))),
            t!("GPU 一時停止中 · 待ち1", "GPU paused · 1 waiting")
        );
        let outside =
            json!({"gpu": {"state": "outside", "util": 90, "mem_used": null, "mem_total": null}, "queue": [{}]});
        assert_eq!(
            line_of(&status(outside)),
            t!("GPU 窓口の外で使用中 · 待ち1", "GPU in use outside the queue · 1 waiting")
        );
        assert_eq!(line_of(&status(json!({"queue": [{}]}))), t!("GPU 待ち1", "GPU 1 waiting"));
    }
}
