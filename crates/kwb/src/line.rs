//! `kwb line`: the window in one short line, for a status line (Claude Code's `statusLine`).
//! It only asks: when the daemon is not up it prints nothing and never starts one, and it gives
//! up quickly, because a slow status line holds the next one back.

use kawaribanko_proto::Status;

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
    let wait = if s.queue.is_empty() { String::new() } else { format!(" · 待ち{}", s.queue.len()) };
    if s.hold {
        return format!("GPU 一時停止中{wait}");
    }
    // The job that ends soonest says how long until the GPU frees up.
    let soonest = s
        .running
        .iter()
        .min_by(|a, b| a.remaining.unwrap_or(f64::INFINITY).total_cmp(&b.remaining.unwrap_or(f64::INFINITY)));
    if let Some(r) = soonest {
        let more = if s.running.len() > 1 { format!(" ほか{}", s.running.len() - 1) } else { String::new() };
        let left = r.remaining.map(|l| format!(" · 残り{}", crate::cli::human(Some(l)))).unwrap_or_default();
        return format!("GPU {}{more}{left}{wait}", label_of(r.job.label.as_deref(), &r.job.cmd));
    }
    let state = serde_json::to_value(s.gpu.state).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
    match state.as_str() {
        "outside" => format!("GPU 窓口の外で使用中{wait}"),
        _ if !wait.is_empty() => format!("GPU 待ち{}", s.queue.len()),
        _ => "GPU 空き".to_string(),
    }
}

pub fn main() -> i32 {
    // Claude Code sends the session as JSON on stdin; this line does not need it.
    let secret = crate::daemon::read_token(&crate::daemon::home()).unwrap_or_default();
    let header = [(kawaribanko_proto::CLIENT_HEADER, secret.as_str())];
    let path = crate::daemon::socket_path();
    let Ok(r) = crate::http::call_unix(&path, "GET", "/status", &header, None, std::time::Duration::from_millis(800))
    else {
        return 0;
    };
    if r.status != 200 {
        return 0;
    }
    if let Ok(s) = serde_json::from_slice::<Status>(&r.body) {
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
        assert_eq!(line_of(&s), "GPU ComfyUI krea2 · 残り3分 · 待ち2");
        let s = status(json!({"running": [{"label": "a", "remaining": 500.0}, {"label": "b", "remaining": 30.0}]}));
        assert_eq!(line_of(&s), "GPU b ほか1 · 残り30秒");
        let s = status(json!({"running": [{"label": "まだ見込みのない、とても長い名前のレンダリング作業"}]}));
        assert_eq!(line_of(&s), "GPU まだ見込みのない、とても長い名前のレンダリング作…");
    }

    #[test]
    fn says_why_nothing_runs() {
        assert_eq!(line_of(&status(json!({}))), "GPU 空き");
        assert_eq!(line_of(&status(json!({"hold": true, "queue": [{}]}))), "GPU 一時停止中 · 待ち1");
        let outside =
            json!({"gpu": {"state": "outside", "util": 90, "mem_used": null, "mem_total": null}, "queue": [{}]});
        assert_eq!(line_of(&status(outside)), "GPU 窓口の外で使用中 · 待ち1");
        assert_eq!(line_of(&status(json!({"queue": [{}]}))), "GPU 待ち1");
    }
}
