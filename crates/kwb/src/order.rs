//! Which waiting job goes next.
//!
//! Auto order: jobs that waited too long first (oldest first), then jobs with a known estimate
//! (shortest first), then jobs without one (in arrival order). "Too long" is `aging_s`, or three
//! times the job's own estimate if that is longer: a 1-minute job does not let a 2-hour job back
//! in front of it just because both waited ten minutes, and a long job still cannot starve. Once
//! the owner drags a job, the queue switches to manual order: their order is kept and new jobs
//! join the end.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

pub const MAX_LIGHT: usize = 2;

#[derive(Clone, Debug, PartialEq)]
pub struct Waiting {
    pub id: i64,
    pub submitted_at: f64,
    /// Expected seconds, None when unknown.
    pub eta: Option<f64>,
    pub light: bool,
    /// Starts only once this job has succeeded.
    pub after: Option<i64>,
}

/// How long a job may wait before it goes ahead of shorter ones.
pub fn patience(eta: Option<f64>, aging_s: f64) -> f64 {
    match eta {
        None => aging_s,
        Some(e) => aging_s.max(3.0 * e),
    }
}

pub fn order(waiting: &[Waiting], now: f64, mode: &str, manual: &[i64], aging_s: f64) -> Vec<i64> {
    if mode == "manual" {
        let present: HashSet<i64> = waiting.iter().map(|j| j.id).collect();
        let kept: Vec<i64> = manual.iter().copied().filter(|i| present.contains(i)).collect();
        let kept_set: HashSet<i64> = kept.iter().copied().collect();
        let mut rest: Vec<&Waiting> = waiting.iter().filter(|j| !kept_set.contains(&j.id)).collect();
        rest.sort_by(|a, b| a.submitted_at.total_cmp(&b.submitted_at).then(a.id.cmp(&b.id)));
        return kept.into_iter().chain(rest.into_iter().map(|j| j.id)).collect();
    }
    // (group, primary, submitted_at, id): group 0 waited too long, 1 known estimate, 2 unknown.
    let rank = |j: &Waiting| -> (u8, f64, f64, i64) {
        if now - j.submitted_at >= patience(j.eta, aging_s) {
            (0, j.submitted_at, j.submitted_at, j.id)
        } else if let Some(eta) = j.eta {
            (1, eta, j.submitted_at, j.id)
        } else {
            (2, j.submitted_at, j.submitted_at, j.id)
        }
    };
    let mut ranked: Vec<_> = waiting.iter().map(|j| (rank(j), j.id)).collect();
    ranked.sort_by(|(a, _), (b, _)| {
        a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.total_cmp(&b.2)).then(a.3.cmp(&b.3)).then(Ordering::Equal)
    });
    ranked.into_iter().map(|(_, id)| id).collect()
}

/// The job to start now, or None. `running` holds (id, light) of running jobs.
///
/// The first job whose dependency is met is the head. It starts on an idle GPU; a light head may
/// also join light jobs while fewer than MAX_LIGHT run. A head that does not fit blocks
/// everything behind it, so a heavy job is never starved by light ones.
pub fn next_to_start(
    ordered: &[i64],
    jobs: &HashMap<i64, Waiting>,
    running: &[(i64, bool)],
    done_ok: &HashSet<i64>,
) -> Option<i64> {
    let fits = |job: &Waiting| -> bool {
        running.is_empty() || (job.light && running.iter().all(|&(_, light)| light) && running.len() < MAX_LIGHT)
    };
    for job_id in ordered {
        let job = &jobs[job_id];
        if let Some(after) = job.after.filter(|a| !done_ok.contains(a)) {
            if job.light {
                continue;
            }
            // A heavy job waiting for its dependency is not overtaken; only the chain of jobs it
            // waits for may go ahead of it.
            let mut dep = jobs.get(&after);
            let mut seen: HashSet<i64> = HashSet::from([*job_id]);
            while let Some(d) = dep {
                match d.after {
                    Some(a) if !done_ok.contains(&a) && !seen.contains(&d.id) => {
                        seen.insert(d.id);
                        dep = jobs.get(&a);
                    }
                    _ => break,
                }
            }
            match dep {
                Some(d) if !seen.contains(&d.id) => return if fits(d) { Some(d.id) } else { None },
                _ => {
                    // The chain ends outside the waiting list (it is running, or cannot run).
                    if !running.is_empty() {
                        return None;
                    }
                    continue;
                }
            }
        }
        return if fits(job) { Some(*job_id) } else { None };
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(id: i64, at: f64) -> Waiting {
        Waiting { id, submitted_at: at, eta: None, light: false, after: None }
    }
    fn eta(mut j: Waiting, e: f64) -> Waiting {
        j.eta = Some(e);
        j
    }
    fn light(mut j: Waiting) -> Waiting {
        j.light = true;
        j
    }
    fn after(mut j: Waiting, a: i64) -> Waiting {
        j.after = Some(a);
        j
    }
    fn auto(jobs: &[Waiting], now: f64) -> Vec<i64> {
        order(jobs, now, "auto", &[], 600.0)
    }
    fn map(jobs: Vec<Waiting>) -> HashMap<i64, Waiting> {
        jobs.into_iter().map(|j| (j.id, j)).collect()
    }
    fn none() -> HashSet<i64> {
        HashSet::new()
    }

    #[test]
    fn short_known_job_goes_before_a_long_one() {
        assert_eq!(auto(&[eta(w(1, 0.0), 7200.0), eta(w(2, 1.0), 60.0)], 10.0), [2, 1]);
    }

    #[test]
    fn unknown_jobs_wait_behind_known_ones_in_arrival_order() {
        assert_eq!(auto(&[w(1, 0.0), eta(w(2, 1.0), 7200.0), w(3, 2.0)], 10.0), [2, 1, 3]);
    }

    #[test]
    fn a_job_that_waited_past_aging_goes_first_oldest_first() {
        assert_eq!(auto(&[eta(w(1, 0.0), 60.0), w(2, 5.0), eta(w(3, 650.0), 30.0)], 700.0), [1, 2, 3]);
    }

    #[test]
    fn a_long_job_does_not_jump_back_ahead_of_a_short_one_after_ten_minutes() {
        assert_eq!(auto(&[eta(w(1, 0.0), 7200.0), eta(w(2, 650.0), 60.0)], 700.0), [2, 1]);
    }

    #[test]
    fn a_long_job_still_goes_first_after_waiting_three_times_its_estimate() {
        assert_eq!(auto(&[eta(w(1, 0.0), 7200.0), eta(w(2, 21000.0), 60.0)], 21700.0), [1, 2]);
    }

    #[test]
    fn manual_order_is_kept_and_new_jobs_go_last() {
        let jobs = [eta(w(1, 0.0), 60.0), eta(w(2, 1.0), 7200.0), eta(w(3, 2.0), 1.0)];
        assert_eq!(order(&jobs, 10.0, "manual", &[2, 1], 600.0), [2, 1, 3]);
    }

    #[test]
    fn jobs_that_left_the_queue_are_dropped_from_manual_order() {
        assert_eq!(order(&[w(2, 1.0)], 10.0, "manual", &[1, 2], 600.0), [2]);
    }

    #[test]
    fn nothing_starts_beside_a_heavy_job() {
        let jobs = map(vec![light(w(1, 0.0))]);
        assert_eq!(next_to_start(&[1], &jobs, &[(9, false)], &none()), None);
    }

    #[test]
    fn first_job_starts_on_an_idle_gpu() {
        let jobs = map(vec![w(1, 0.0), w(2, 1.0)]);
        assert_eq!(next_to_start(&[1, 2], &jobs, &[], &none()), Some(1));
    }

    #[test]
    fn a_light_job_joins_one_running_light_job() {
        let jobs = map(vec![light(w(1, 0.0))]);
        assert_eq!(next_to_start(&[1], &jobs, &[(9, true)], &none()), Some(1));
    }

    #[test]
    fn no_more_than_two_light_jobs_together() {
        let jobs = map(vec![light(w(1, 0.0))]);
        assert_eq!(next_to_start(&[1], &jobs, &[(8, true), (9, true)], &none()), None);
    }

    #[test]
    fn a_waiting_heavy_head_blocks_light_backfill() {
        let jobs = map(vec![w(1, 0.0), light(w(2, 1.0))]);
        assert_eq!(next_to_start(&[1, 2], &jobs, &[(9, true)], &none()), None);
    }

    #[test]
    fn a_heavy_job_waiting_for_its_dependency_still_blocks_light_backfill() {
        let jobs = map(vec![after(w(1, 0.0), 9), light(w(2, 1.0))]);
        assert_eq!(next_to_start(&[1, 2], &jobs, &[(9, true)], &none()), None);
    }

    #[test]
    fn the_dependency_of_a_waiting_heavy_head_goes_first() {
        let jobs = map(vec![after(w(1, 0.0), 3), light(w(2, 1.0)), light(w(3, 2.0))]);
        assert_eq!(next_to_start(&[1, 2, 3], &jobs, &[], &none()), Some(3));
        assert_eq!(next_to_start(&[1, 2, 3], &jobs, &[(9, true)], &none()), Some(3));
    }

    #[test]
    fn a_job_waits_for_the_job_it_comes_after() {
        let jobs = map(vec![after(w(1, 0.0), 5), w(2, 1.0)]);
        assert_eq!(next_to_start(&[1, 2], &jobs, &[], &none()), Some(2));
        assert_eq!(next_to_start(&[1, 2], &jobs, &[], &HashSet::from([5])), Some(1));
    }

    #[test]
    fn a_dependency_cycle_does_not_hang() {
        let jobs = map(vec![after(w(1, 0.0), 2), after(w(2, 1.0), 1)]);
        assert_eq!(next_to_start(&[1, 2], &jobs, &[], &none()), None);
    }
}
