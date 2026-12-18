//! How long a job will take, from earlier runs of the same kind of job.
//!
//! The median of the recent successful runs, with their range and count. A declared `--eta` wins
//! over that median, because it speaks about this run (more frames, more steps); it is scaled by
//! how earlier declarations of this kind compared with what really happened (borrowed from
//! gpushift), so a habit of declaring half the real time is corrected. Past its estimate, a
//! running job's remaining time comes from the earlier runs that took longer than it has run so far.
//!
//! What a running job prints wins over all of that, since it speaks about this run: a
//! `kawaribanko: 進み …、残り約N秒` line (`kwb comfy` writes one), or else any progress it shows,
//! a percentage or `n/m` (tqdm, most trainers and renderers), timed as it moves.

use kawaribanko_proto::Estimate;

const RECENT: usize = 10;

fn median(values: &[f64]) -> f64 {
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

/// `history` holds (actual seconds, declared seconds or None), newest last.
pub fn estimate(history: &[(f64, Option<f64>)], declared: Option<f64>) -> Estimate {
    let recent = &history[history.len().saturating_sub(RECENT)..];
    if let Some(declared) = declared {
        // Only sane pairs, and a bounded correction: a 1e-300 declaration must not blow it up.
        let ratios: Vec<f64> = recent
            .iter()
            .filter_map(|&(actual, decl)| match decl {
                Some(d) if d >= 1.0 && actual > 0.0 => Some(actual / d),
                _ => None,
            })
            .collect();
        let factor = if ratios.is_empty() { 1.0 } else { median(&ratios).clamp(0.1, 10.0) };
        return Estimate {
            seconds: Some(declared * factor),
            low: None,
            high: None,
            count: ratios.len() as i64,
            source: "declared".into(),
        };
    }
    if !recent.is_empty() {
        let durations: Vec<f64> = recent.iter().map(|&(a, _)| a).collect();
        return Estimate {
            seconds: Some(median(&durations)),
            low: durations.iter().copied().reduce(f64::min),
            high: durations.iter().copied().reduce(f64::max),
            count: durations.len() as i64,
            source: "history".into(),
        };
    }
    Estimate::unknown()
}

pub fn remaining(expected: Option<f64>, elapsed: f64, durations: &[f64]) -> Option<f64> {
    let expected = expected?;
    if elapsed < expected {
        return Some(expected - elapsed);
    }
    let longer: Vec<f64> = durations.iter().copied().filter(|&d| d > elapsed).collect();
    if longer.is_empty() {
        None
    } else {
        Some(median(&longer) - elapsed)
    }
}

/// The time left that a job last wrote in its log, as `kawaribanko: progress 3/8 (…), about 5s
/// left` (or the Japanese `kawaribanko: 進み 3/8（…）、残り約5秒`). Any job may write it; `kwb comfy`
/// does, from ComfyUI's steps. None when its last progress line has no time left. Returns that
/// line too, so a reader can tell a new line from the same one read again.
pub fn written_left(tail: &str) -> Option<(String, f64)> {
    let line =
        tail.lines().rev().find(|l| l.starts_with("kawaribanko: progress ") || l.starts_with("kawaribanko: 進み "))?;
    // From the end: a step's name may hold the same words.
    let en = line.rsplit_once(", about ").and_then(|(_, rest)| rest.strip_suffix("s left"));
    let ja = || line.rsplit_once("、残り約").and_then(|(_, rest)| rest.strip_suffix("秒"));
    Some((line.to_string(), en.or_else(ja)?.parse::<f64>().ok()?))
}

/// How far a job is, as the last progress its log shows: the last line with a percentage
/// (`45%`) or a count (`45/100`), as a fraction. A count must not be past its total, so a date
/// such as `12/11` is not read as progress. tqdm rewrites its line with `\r`, so that splits too.
pub fn written_fraction(tail: &str) -> Option<f64> {
    tail.split(['\n', '\r']).rev().find_map(|line| percent(line).or_else(|| count(line)))
}

fn percent(line: &str) -> Option<f64> {
    let end = line.rfind('%')?;
    let digits = line[..end].trim_end();
    // Trimming keeps to character boundaries; the line may be Japanese up to the digits.
    let start = digits.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.').len();
    let v: f64 = digits[start..].parse().ok()?;
    (0.0..=100.0).contains(&v).then_some(v / 100.0)
}

fn count(line: &str) -> Option<f64> {
    line.char_indices().rev().filter(|&(_, c)| c == '/').find_map(|(i, _)| {
        let before = &line[..i];
        let after = &line[i + 1..];
        let a = &before[before.trim_end_matches(|c: char| c.is_ascii_digit()).len()..];
        let b = &after[..after.find(|c: char| !c.is_ascii_digit()).unwrap_or(after.len())];
        let (n, m): (f64, f64) = (a.parse().ok()?, b.parse().ok()?);
        (m > 1.0 && n <= m).then_some(n / m)
    })
}

/// The pace of one running job's progress: the first value seen on the current bar and the
/// last value, each with when it was first seen. A value that goes back is a new bar, so it
/// starts over; a log written again without new progress does not move the times.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pace {
    first: (f64, f64),
    last: (f64, f64),
}

impl Pace {
    pub fn new(fraction: f64, at: f64) -> Pace {
        Pace { first: (fraction, at), last: (fraction, at) }
    }

    pub fn see(&mut self, fraction: f64, at: f64) {
        if fraction < self.last.0 {
            *self = Pace::new(fraction, at);
        } else if fraction > self.last.0 {
            self.last = (fraction, at);
        }
    }

    /// Seconds left at `now`. None until the value has moved, and once it reaches the end: the
    /// job may go on past one bar.
    pub fn left(&self, now: f64) -> Option<f64> {
        let (moved, took) = (self.last.0 - self.first.0, self.last.1 - self.first.1);
        (moved > 0.0 && took > 0.0 && self.last.0 < 1.0)
            .then(|| ((1.0 - self.last.0) * took / moved - (now - self.last.1)).max(0.0))
    }
}

/// How long a finished run went on after its last step, as its log says
/// (`kawaribanko: after the last step 6.1s`, or `kawaribanko: 最後のステップのあと 6.1秒`).
pub fn written_after_steps(log: &str) -> Option<f64> {
    const EN: &str = "kawaribanko: after the last step ";
    const JA: &str = "kawaribanko: 最後のステップのあと ";
    let line = log.lines().rev().find(|l| l.starts_with(EN) || l.starts_with(JA))?;
    let value = match line.strip_prefix(EN) {
        Some(v) => v.strip_suffix('s')?,
        None => line.strip_prefix(JA)?.strip_suffix("秒")?,
    };
    value.parse::<f64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_finished_log_tells_the_time_after_the_steps() {
        assert_eq!(written_after_steps("x\nkawaribanko: 最後のステップのあと 6.1秒\n"), Some(6.1));
        assert_eq!(written_after_steps("x\nkawaribanko: after the last step 2.5s\n"), Some(2.5));
        assert_eq!(written_after_steps("kawaribanko: 生成が終わった\n"), None);
    }

    #[test]
    fn the_last_progress_line_tells_the_time_left() {
        let log = "kawaribanko: 進み 2/8（KSampler）、残り約9秒\nkawaribanko: 進み 3/8（KSampler）、残り約5秒\nother\n";
        assert_eq!(written_left(log).map(|(_, l)| l), Some(5.0));
        assert_eq!(written_left("kawaribanko: 進み 1/4（Upscale）\n"), None);
        let en = "kawaribanko: progress 3/8 (KSampler), about 5s left\n";
        assert_eq!(written_left(en).map(|(_, s)| s), Some(5.0));
        assert_eq!(written_left("kawaribanko: progress 1/4 (Upscale)\n"), None);
        assert_eq!(written_left("nothing\n"), None);
    }

    #[test]
    fn progress_is_read_from_a_percentage_or_a_count() {
        let tqdm = "load\r  0%|          | 0/100\r 45%|####5     | 45/100 [00:10<00:12, 4.5it/s]";
        assert_eq!(written_fraction(tqdm), Some(0.45));
        assert_eq!(written_fraction("step 300/1000 loss 0.12\n"), Some(0.3));
        assert_eq!(written_fraction("Rendered 12.5 %\n"), Some(0.125));
        assert_eq!(written_fraction("saved to out/run2/a.png\n"), None);
        assert_eq!(written_fraction("2026/12/11 started\n"), None);
        assert_eq!(written_fraction("nothing here\n"), None);
    }

    #[test]
    fn progress_right_after_a_wide_character_is_read() {
        assert_eq!(written_fraction("進捗45%\n"), Some(0.45));
        assert_eq!(written_fraction("進み1/4\n"), Some(0.25));
    }

    #[test]
    fn the_newest_progress_line_counts() {
        assert_eq!(written_fraction("10/20\nepoch 3/4 done\nno progress\n"), Some(0.75));
    }

    #[test]
    fn time_left_follows_the_pace() {
        let mut p = Pace::new(0.2, 100.0);
        assert_eq!(p.left(100.0), None); // not moved yet
        p.see(0.4, 110.0);
        assert_eq!(p.left(110.0), Some(30.0));
        assert_eq!(p.left(130.0), Some(10.0));
        p.see(1.0, 120.0);
        assert_eq!(p.left(120.0), None); // past the end of a bar
    }

    #[test]
    fn a_log_written_again_without_new_progress_keeps_the_time() {
        let mut p = Pace::new(0.25, 0.0);
        p.see(0.5, 2.0);
        p.see(0.5, 10.0); // another line, the same progress
        assert_eq!(p.left(10.0), Some(0.0));
    }

    #[test]
    fn progress_that_goes_back_starts_a_new_bar() {
        let mut p = Pace::new(0.1, 0.0);
        p.see(0.8, 7.0);
        p.see(0.25, 8.0);
        assert_eq!(p.left(8.0), None);
        p.see(0.75, 10.0);
        assert_eq!(p.left(10.0), Some(1.0));
    }

    #[test]
    fn unknown_without_history_or_declaration() {
        let e = estimate(&[], None);
        assert_eq!(e.source, "unknown");
        assert_eq!(e.seconds, None);
    }

    #[test]
    fn history_median_with_range_and_count() {
        let e = estimate(&[(100.0, None), (300.0, None), (200.0, None)], None);
        assert_eq!(
            (e.seconds, e.low, e.high, e.count, e.source.as_str()),
            (Some(200.0), Some(100.0), Some(300.0), 3, "history")
        );
    }

    #[test]
    fn a_declaration_alone_is_used_as_is() {
        let e = estimate(&[], Some(60.0));
        assert_eq!((e.seconds, e.source.as_str()), (Some(60.0), "declared"));
    }

    #[test]
    fn a_declaration_is_corrected_by_past_actual_over_declared() {
        // earlier runs took twice what was declared
        let e = estimate(&[(200.0, Some(100.0)), (400.0, Some(200.0))], Some(50.0));
        assert_eq!((e.seconds, e.count, e.source.as_str()), (Some(100.0), 2, "declared"));
    }

    #[test]
    fn a_declaration_wins_over_history_without_declarations() {
        let e = estimate(&[(300.0, None), (300.0, None)], Some(60.0));
        assert_eq!((e.seconds, e.source.as_str()), (Some(60.0), "declared"));
    }

    #[test]
    fn a_tiny_declaration_does_not_blow_up_the_correction() {
        let e = estimate(&[(100.0, Some(1e-300)), (100.0, Some(50.0))], Some(60.0));
        assert_eq!(e.seconds, Some(120.0)); // only the sane pair counts
        let e = estimate(&[(1000.0, Some(1.0))], Some(60.0));
        assert_eq!(e.seconds, Some(600.0)); // the correction is capped at 10x
    }

    #[test]
    fn only_the_last_ten_runs_count() {
        let mut h = vec![(1000.0, None); 20];
        h.extend(vec![(10.0, None); 10]);
        assert_eq!(estimate(&h, None).seconds, Some(10.0));
    }

    #[test]
    fn remaining_before_the_estimate() {
        assert_eq!(remaining(Some(300.0), 100.0, &[300.0]), Some(200.0));
    }

    #[test]
    fn remaining_past_the_estimate_uses_longer_past_runs() {
        assert_eq!(remaining(Some(300.0), 400.0, &[300.0, 500.0, 700.0]), Some(200.0));
    }

    #[test]
    fn remaining_past_every_past_run_is_unknown() {
        assert_eq!(remaining(Some(300.0), 800.0, &[300.0, 500.0]), None);
    }

    #[test]
    fn remaining_of_an_unknown_estimate_is_unknown() {
        assert_eq!(remaining(None, 10.0, &[]), None);
    }
}
