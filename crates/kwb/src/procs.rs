//! Looking at processes through /proc, and signalling them safely.

use std::collections::HashMap;
use std::sync::OnceLock;

pub const JOB_ENV: &str = "KAWARIBANKO_JOB";

pub fn all_pids() -> Vec<i32> {
    let Ok(dir) = std::fs::read_dir("/proc") else { return Vec::new() };
    dir.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect()
}

/// The fields of /proc/PID/stat after the command name: [state, ppid, ...]. The name may hold
/// spaces, parentheses and bytes that are not UTF-8, so it is cut at the last ')'.
fn stat_fields(pid: i32) -> Option<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let close = raw.iter().rposition(|&b| b == b')')?;
    let rest = raw.get(close + 2..)?;
    Some(String::from_utf8_lossy(rest).split_ascii_whitespace().map(str::to_string).collect())
}

/// The parent and the start time (None for a zombie) from one read of /proc/PID/stat, so both
/// describe the same process even if the PID is reused right after.
fn parent_and_start(pid: i32) -> Option<(i32, Option<String>)> {
    let fields = stat_fields(pid)?;
    let ppid = fields.get(1)?.parse().ok()?;
    let start = (fields.first()? != "Z").then(|| fields.get(19).map(|t| format!("{}:{t}", boot_id()))).flatten();
    Some((ppid, start))
}

fn boot_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "?".into())
    })
}

/// The process's start time in clock ticks since boot: with the PID it names one process for
/// good, because a reused PID starts later. None for a zombie or a process that is gone.
pub fn process_start(pid: i32) -> Option<String> {
    let fields = stat_fields(pid)?;
    if fields.first()? == "Z" {
        return None;
    }
    // Ticks restart at 0 after a reboot; the boot id does not repeat.
    Some(format!("{}:{}", boot_id(), fields.get(19)?))
}

/// Every descendant of `root`, deepest first, with its start time (None for a zombie). The
/// start time comes from the same read that showed the parent, so (pid, start) names a process
/// that really was in the tree.
pub fn descendants(root: i32) -> Vec<(i32, Option<String>)> {
    let mut kids: HashMap<i32, Vec<(i32, Option<String>)>> = HashMap::new();
    for pid in all_pids() {
        if let Some((ppid, start)) = parent_and_start(pid) {
            kids.entry(ppid).or_default().push((pid, start));
        }
    }
    // Reads of /proc are not one snapshot, so the parent links may form a loop; each PID is
    // visited once.
    let mut seen = std::collections::HashSet::from([root]);
    let mut order = Vec::new();
    let mut stack = vec![root];
    while let Some(p) = stack.pop() {
        for (child, start) in kids.remove(&p).unwrap_or_default() {
            if seen.insert(child) {
                order.push((child, start));
                stack.push(child);
            }
        }
    }
    order.reverse();
    order
}

/// Signal a process only if it is still the one that started at `start`.
pub fn signal_if_same(pid: i32, sig: i32, start: &str) {
    signal_process(pid, sig, |p| process_start(p).as_deref() == Some(start));
}

fn environ_has(pid: i32, needle: &[u8]) -> bool {
    std::fs::read(format!("/proc/{pid}/environ")).is_ok_and(|raw| raw.split(|&b| b == 0).any(|var| var == needle))
}

fn token_needle(token: &str) -> Vec<u8> {
    format!("{JOB_ENV}={token}").into_bytes()
}

pub fn carries_token(pid: i32, token: &str) -> bool {
    environ_has(pid, &token_needle(token))
}

/// Live (non-zombie) processes that carry the job's token in their environment.
/// CPU seconds a process has used so far (user and system), with what its children it already
/// reaped used, from /proc/PID/stat: a child that ends does not take its time away.
pub fn cpu_seconds(pid: i32) -> f64 {
    // SAFETY: sysconf has no preconditions.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    stat_fields(pid)
        .map(|f| {
            let tick = |i: usize| f.get(i).and_then(|t| t.parse::<f64>().ok()).unwrap_or(0.0);
            (tick(11) + tick(12) + tick(13) + tick(14)) / hz
        })
        .unwrap_or(0.0)
}

/// "pid command line", short, for showing what a job left running.
pub fn describe_process(pid: i32) -> String {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let line: String =
        raw.split(|&b| b == 0).filter(|w| !w.is_empty()).map(String::from_utf8_lossy).collect::<Vec<_>>().join(" ");
    let line: String = line.chars().take(120).collect();
    format!("{pid} {line}")
}

pub fn job_processes(token: &str) -> Vec<i32> {
    let needle = token_needle(token);
    let me = std::process::id() as i32;
    all_pids()
        .into_iter()
        // A daemon started from inside a job would carry its token.
        .filter(|&pid| pid != me && environ_has(pid, &needle))
        .filter(|&pid| stat_fields(pid).is_some_and(|f| f.first().is_some_and(|s| s != "Z")))
        .collect()
}

/// Signal a process only if, once pinned with a pidfd, it is still the one meant.
pub fn signal_process(pid: i32, sig: i32, check: impl Fn(i32) -> bool) {
    // SAFETY: plain syscalls on integers; the descriptor is closed below.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
    if fd < 0 {
        return;
    }
    if check(pid) {
        unsafe {
            libc::syscall(libc::SYS_pidfd_send_signal, fd, sig, std::ptr::null::<libc::siginfo_t>(), 0);
        }
    }
    unsafe { libc::close(fd) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn a_child_is_found_under_its_parent_and_has_a_start_time() {
        let mut child = Command::new("sleep").arg("5").spawn().unwrap();
        let me = std::process::id() as i32;
        let pid = child.id() as i32;
        assert!(descendants(me).iter().any(|(p, s)| *p == pid && s.is_some()));
        assert!(process_start(pid).is_some_and(|s| s.contains(':')));
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(process_start(pid), None);
    }

    #[test]
    fn a_token_in_the_environment_finds_the_process() {
        let mut child = Command::new("sleep").arg("5").env(JOB_ENV, "abc123").spawn().unwrap();
        let pid = child.id() as i32;
        std::thread::sleep(std::time::Duration::from_millis(50)); // let exec finish
        assert!(carries_token(pid, "abc123"));
        assert!(!carries_token(pid, "abc12"));
        assert_eq!(job_processes("abc123"), vec![pid]);
        signal_process(pid, libc::SIGKILL, |p| carries_token(p, "abc123"));
        child.wait().unwrap();
        assert!(job_processes("abc123").is_empty());
    }

    #[test]
    fn a_failed_check_sends_nothing() {
        let mut child = Command::new("sleep").arg("5").spawn().unwrap();
        let pid = child.id() as i32;
        signal_process(pid, libc::SIGKILL, |_| false);
        assert!(child.try_wait().unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
    }
}
