//! What the GPU is doing, and whether someone outside kawaribanko is using it.
//!
//! Freeness is never judged by VRAM: ComfyUI keeps its models loaded while idle. It is judged by
//! power draw, as a share of the power limit, while no job of ours runs. Utilization is not used:
//! it is the share of time the GPU was busy at whatever clock it ran, so drawing the desktop at
//! idle clocks reads 30-70% while drawing a few percent of the power. Renders, training and
//! generation draw far more, and those are what the queue keeps apart; games and other things the
//! owner plays with by hand are not protected. Where power cannot be read, utilization decides.
//!
//! One kind of work draws little power: a training whose memory spilled out of VRAM waits on
//! copies most of the time (measured on 2026-12-23: 70-76 W of 450 W at 98-100% utilization).
//! Its clock stays up, so for a card that is busy all the time (SPILLED_UTIL) utilization times
//! the clock's share of its maximum counts as well. Over 32 hours of recorded readings, half of
//! them with a model loaded, that added 101 seconds to 80 minutes of outside use.
//!
//! Stopping needs `stop_after` high samples in a row and going back needs `resume_after` quiet
//! ones, so a short spike or gap does not flip the state. An unreadable sample is "unmeasurable",
//! never zero.
//!
//! It judges only while no job of ours runs: under our own load nobody else can be told apart.
//! When a job ends, the next one waits for a single reading begun after the job's processes were
//! gone, and starts if that reading is quiet (the daemon checks this, not the detector). Work the
//! job left running outside itself (a training in a container it only followed, a generation it
//! sent to a server) shows there as power. The owner who wants the GPU by hand while the queue is
//! busy holds the queue (the widget's pause) instead.
//!
//! The daemon keeps one `nvidia-smi` running that prints a reading every tick, instead of
//! starting one each tick: each start opens the driver again.
//!
//! Inside WSL, `nvidia-smi` gives device totals but no process list; processes holding `/dev/dxg`
//! are connected to the GPU (a hint, not proof of use), and Windows processes come from the
//! Windows `nvidia-smi.exe`. On plain Linux, `nvidia-smi` lists the processes with a CUDA
//! context itself.

use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use kawaribanko_proto::{GpuState, GpuUser};

/// Utilization from which a low power draw may be a spilled training. A video or a browser stays below.
const SPILLED_UTIL: i64 = 90;
const WINDOWS_SMI: &str = "/mnt/c/Windows/System32/nvidia-smi.exe";
/// Windows programs that use the GPU all day for drawing their own windows; never worth listing.
const WINDOWS_NOISE: [&str; 6] =
    ["\\windows\\", "powertoys", "windowsapps", "systemapps", "msedgewebview2", "explorer.exe"];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    pub util: i64,
    pub mem_used: Option<i64>,
    pub mem_total: Option<i64>,
    /// Power draw as a percentage of the power limit.
    pub power: Option<f64>,
    /// The clock as a percentage of its maximum.
    pub clock: Option<f64>,
}

impl Sample {
    /// What the outside judgement compares with its line.
    fn load(&self) -> f64 {
        let util = self.util as f64;
        self.power
            .map_or(util, |p| p.max(self.clock.filter(|_| self.util >= SPILLED_UTIL).map_or(0.0, |c| util * c / 100.0)))
    }
}

/// Run a program and return what it printed, or None if it failed or did not finish (exit and
/// close its output) within `limit`. The output is read without blocking in the same loop, so a
/// grandchild that keeps the pipe open cannot hold the caller past the limit.
pub fn output_within(program: &str, args: &[&str], limit: Duration) -> Option<String> {
    use std::io::Read;
    use std::os::unix::io::AsRawFd;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    // SAFETY: fcntl on a descriptor we own.
    unsafe {
        let fd = out.as_raw_fd();
        libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK);
    }
    let began = Instant::now();
    let mut text = Vec::new();
    let mut buf = [0u8; 4096];
    let mut closed = false;
    let mut status = None;
    while !(closed && status.is_some()) {
        if began.elapsed() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        if !closed {
            match out.read(&mut buf) {
                Ok(0) => closed = true,
                Ok(n) => {
                    text.extend_from_slice(&buf[..n]);
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => closed = true,
            }
        }
        if status.is_none() {
            status = child.try_wait().ok().flatten();
        }
        if !(closed && status.is_some()) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    status?.success().then(|| String::from_utf8_lossy(&text).into_owned())
}

/// Where a program is on PATH: the first match that is a file this user may run.
/// Whether `dir/name` is a program this user may run.
pub fn which_in_dir(dir: &Path, name: &str) -> bool {
    which_in(name, dir.as_os_str()).is_some()
}

pub fn which(name: &str) -> Option<String> {
    which_in(name, &std::env::var_os("PATH")?)
}

fn which_in(name: &str, path: &std::ffi::OsStr) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    std::env::split_paths(path).map(|dir| dir.join(name)).find_map(|p| {
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
        // SAFETY: access on a NUL-terminated path.
        (p.is_file() && unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0).then(|| p.to_string_lossy().into_owned())
    })
}

const QUERY: &str =
    "--query-gpu=utilization.gpu,memory.used,memory.total,power.draw,power.limit,clocks.sm,clocks.max.sm";

pub fn smi() -> String {
    which("nvidia-smi").unwrap_or_else(|| "/usr/lib/wsl/lib/nvidia-smi".into())
}

/// One `nvidia-smi` left running, printing a reading every `every`. Dropping it ends it.
pub struct SampleStream {
    child: std::process::Child,
    lines: std::sync::mpsc::Receiver<String>,
}

impl SampleStream {
    /// None with a fake GPU (tests read a file each tick) or when it cannot start.
    pub fn start(every: Duration) -> Option<SampleStream> {
        if std::env::var_os("KAWARIBANKO_FAKE_GPU").is_some_and(|v| !v.is_empty()) {
            return None;
        }
        let ms = (every.as_millis() as u64).max(100).to_string();
        let mut command = Command::new(smi());
        command
            .args([QUERY, "--format=csv,noheader,nounits", "-lms", &ms])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // It ends with the daemon (killed or stopped), not left printing forever.
        // SAFETY: prctl is async-signal-safe. The sampling thread that starts it lives as long as
        // the daemon.
        unsafe {
            use std::os::unix::process::CommandExt;
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong, 0, 0, 0);
                Ok(())
            });
        }
        let mut child = command.spawn().ok()?;
        let out = child.stdout.take()?;
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(out).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Some(SampleStream { child, lines })
    }

    /// The next reading (None inside when it does not parse); None when nothing came within
    /// `limit` (a driver stuck after sleep) or it ended. Then drop it and start another.
    pub fn next(&self, limit: Duration) -> Option<Option<Sample>> {
        self.lines.recv_timeout(limit).ok().map(|l| parse_sample(&l))
    }
}

impl Drop for SampleStream {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn read_sample() -> Option<Sample> {
    let text = match std::env::var_os("KAWARIBANKO_FAKE_GPU").filter(|v| !v.is_empty()) {
        Some(fake) => {
            let text = std::fs::read_to_string(fake).ok()?.trim().to_string();
            if text == "none" {
                return None;
            }
            text
        }
        None => {
            let out = output_within(&smi(), &[QUERY, "--format=csv,noheader,nounits"], Duration::from_secs(5))?;
            out.trim().lines().next()?.to_string()
        }
    };
    parse_sample(&text)
}

pub fn parse_sample(line: &str) -> Option<Sample> {
    let fields: Vec<&str> = line.split(',').map(str::trim).collect();
    let real = |i: usize| -> Option<f64> {
        let v: f64 = fields.get(i)?.parse().ok()?;
        v.is_finite().then_some(v)
    };
    let num = |i: usize| real(i).map(|v| v.trunc() as i64);
    // Utilization must read; VRAM and power may read "N/A" on some cards.
    let util = num(0)?;
    if !(0..=100).contains(&util) {
        return None;
    }
    let share = |i: usize| match (real(i), real(i + 1)) {
        (Some(now), Some(most)) if now >= 0.0 && most > 0.0 => Some(100.0 * now / most),
        _ => None,
    };
    Some(Sample { util, mem_used: num(1), mem_total: num(2), power: share(3), clock: share(5) })
}

pub struct OutsideDetector {
    high: i64,
    stop_after: u32,
    resume_after: u32,
    pub state: GpuState,
    high_run: u32,
    quiet_run: u32,
}

impl OutsideDetector {
    pub fn new(high: i64, stop_after: u32, resume_after: u32) -> Self {
        OutsideDetector { high, stop_after, resume_after, state: GpuState::Unmeasurable, high_run: 0, quiet_run: 0 }
    }

    /// Below the line: nothing outside is working.
    pub fn quiet(&self, sample: &Sample) -> bool {
        sample.load() < self.high as f64
    }

    pub fn feed(&mut self, sample: Option<Sample>, ai_running: bool) -> GpuState {
        let Some(sample) = sample else {
            self.state = GpuState::Unmeasurable;
            self.high_run = 0;
            self.quiet_run = 0;
            return self.state;
        };
        if ai_running {
            // Load from our own job tells us nothing about anyone else.
            self.high_run = 0;
            self.quiet_run = 0;
            if self.state == GpuState::Unmeasurable {
                self.state = GpuState::Free;
            }
            return self.state;
        }
        if sample.load() >= self.high as f64 {
            self.high_run += 1;
            self.quiet_run = 0;
            if self.high_run >= self.stop_after {
                self.state = GpuState::Outside;
            }
        } else {
            self.quiet_run += 1;
            self.high_run = 0;
            if self.state != GpuState::Free && self.quiet_run >= self.resume_after {
                self.state = GpuState::Free;
            }
        }
        self.state
    }
}

/// Processes connected to the GPU that are not ours, as far as they can be seen.
pub fn gpu_users(own: &HashSet<i32>) -> Vec<GpuUser> {
    let me = std::process::id() as i32;
    let mut users = Vec::new();
    if !Path::new("/dev/dxg").exists() {
        // Plain Linux: the processes with a CUDA context, as nvidia-smi lists them. Not every
        // process with /dev/nvidia* open: the desktop's own drawing has them open all day.
        let out = output_within(&smi(), COMPUTE_APPS, Duration::from_secs(10)).unwrap_or_default();
        for (pid, name) in compute_apps(&out, &[]) {
            if pid != i64::from(me) && !i32::try_from(pid).is_ok_and(|p| own.contains(&p)) {
                users.push(GpuUser { place: "linux".into(), pid, name });
            }
        }
        return users;
    }
    for pid in crate::procs::all_pids() {
        if own.contains(&pid) || pid == me {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else { continue };
        // A descriptor that closed while we looked is skipped; the rest are still checked.
        let opens_gpu = fds.flatten().any(|fd| std::fs::read_link(fd.path()).is_ok_and(|t| t == Path::new("/dev/dxg")));
        if opens_gpu {
            let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else { continue };
            let cmd: String = String::from_utf8_lossy(&raw).replace('\0', " ").trim().chars().take(120).collect();
            users.push(GpuUser { place: "wsl".into(), pid: pid.into(), name: cmd });
        }
    }
    if Path::new(WINDOWS_SMI).exists() {
        let out = output_within(WINDOWS_SMI, COMPUTE_APPS, Duration::from_secs(10)).unwrap_or_default();
        for (pid, name) in compute_apps(&out, &WINDOWS_NOISE) {
            users.push(GpuUser { place: "windows".into(), pid, name });
        }
    }
    users
}

const COMPUTE_APPS: &[&str] = &["--query-compute-apps=pid,process_name", "--format=csv,noheader"];

/// `pid, name` lines of nvidia-smi's compute apps: the pid and the program's short name, without
/// the ones whose name holds any of `noise`.
fn compute_apps(out: &str, noise: &[&str]) -> Vec<(i64, String)> {
    let mut apps = Vec::new();
    for line in out.lines() {
        let (pid, name) = line.split_once(',').unwrap_or((line, ""));
        let name = name.trim();
        let lower = name.to_lowercase();
        let Ok(pid) = pid.trim().parse::<i64>() else { continue };
        if !name.is_empty() && !noise.iter().any(|n| lower.contains(n)) {
            apps.push((pid, name.rsplit(['\\', '/']).next().unwrap_or(name).to_string()));
        }
    }
    apps
}

#[cfg(test)]
mod tests {
    use super::*;
    use GpuState::*;

    #[test]
    fn compute_apps_are_read_with_their_short_names() {
        let out = "1234, /usr/bin/python3\n88, C:\\Windows\\explorer.exe\n[N/A], x\n99, C:\\Tools\\blender.exe\n";
        assert_eq!(compute_apps(out, &[]).len(), 3);
        assert_eq!(
            compute_apps(out, &WINDOWS_NOISE),
            vec![(1234, "python3".to_string()), (99, "blender.exe".to_string())]
        );
    }

    struct Feeder(OutsideDetector);

    /// A sample at `power` percent of the power limit, with utilization at `util`.
    fn at(util: i64, power: f64) -> Option<Sample> {
        Some(Sample { util, mem_used: Some(0), mem_total: Some(24564), power: Some(power), clock: None })
    }

    impl Feeder {
        fn new() -> Self {
            Feeder(OutsideDetector::new(20, 2, 3))
        }
        fn feed(&mut self, samples: &[Option<Sample>], ai: bool) -> GpuState {
            let mut state = self.0.state;
            for s in samples {
                state = self.0.feed(*s, ai);
            }
            state
        }
        fn quiet(&mut self, n: usize) -> GpuState {
            self.feed(&vec![at(0, 6.0); n], false)
        }
        fn busy(&mut self, n: usize) -> GpuState {
            self.feed(&vec![at(90, 58.0); n], false)
        }
    }

    #[test]
    fn starts_unmeasured_until_quiet_samples() {
        let mut d = Feeder::new();
        assert_eq!(d.quiet(2), Unmeasurable);
        assert_eq!(d.quiet(1), Free);
    }

    #[test]
    fn sustained_power_means_someone_outside_uses_the_gpu() {
        let mut d = Feeder::new();
        d.quiet(3);
        assert_eq!(d.busy(1), Free);
        assert_eq!(d.busy(1), Outside);
    }

    #[test]
    fn drawing_the_desktop_at_low_clocks_is_not_work() {
        // A browser or a light game reads high utilization while the GPU idles at low clocks.
        let mut d = Feeder::new();
        d.quiet(3);
        assert_eq!(d.feed(&vec![at(69, 12.0); 50], false), Free);
    }

    #[test]
    fn small_compute_is_seen_even_when_utilization_reads_low() {
        let mut d = Feeder::new();
        d.quiet(3);
        assert_eq!(d.feed(&[at(9, 21.0), at(9, 21.0)], false), Outside);
    }

    #[test]
    fn without_a_power_reading_utilization_decides() {
        let mut d = Feeder::new();
        let bare = |util| Some(Sample { util, mem_used: None, mem_total: None, power: None, clock: None });
        d.feed(&[bare(0), bare(0), bare(0)], false);
        assert_eq!(d.feed(&[bare(90), bare(90)], false), Outside);
    }

    #[test]
    fn it_takes_several_quiet_samples_to_go_back_to_free() {
        let mut d = Feeder::new();
        d.quiet(3);
        d.busy(2);
        assert_eq!(d.quiet(2), Outside);
        assert_eq!(d.quiet(1), Free);
    }

    #[test]
    fn a_short_quiet_gap_does_not_reset_outside() {
        let mut d = Feeder::new();
        d.quiet(3);
        d.busy(2);
        d.quiet(2);
        assert_eq!(d.busy(1), Outside);
    }

    #[test]
    fn an_unreadable_sample_is_unmeasurable_not_zero() {
        let mut d = Feeder::new();
        d.quiet(3);
        assert_eq!(d.feed(&[None], false), Unmeasurable);
    }

    #[test]
    fn load_while_our_own_job_runs_is_not_counted() {
        let mut d = Feeder::new();
        d.quiet(3);
        assert_eq!(d.feed(&[at(95, 58.0), at(95, 58.0), at(95, 58.0)], true), Free);
        // the tail of our job right after it ends needs two high samples again
        assert_eq!(d.feed(&[at(95, 58.0)], false), Free);
    }

    #[test]
    fn one_high_reading_after_our_job_is_not_yet_someone_outside() {
        // The daemon holds the next job on it; the state itself waits for more.
        let mut d = Feeder::new();
        d.quiet(3);
        assert_eq!(d.feed(&[at(95, 58.0)], true), Free);
        assert_eq!(d.feed(&[at(95, 58.0)], false), Free);
        assert!(!d.0.quiet(&at(95, 58.0).unwrap()));
        assert!(d.0.quiet(&at(0, 6.0).unwrap()));
    }

    #[test]
    fn the_owner_starting_after_our_queue_runs_dry_is_caught() {
        let mut d = Feeder::new();
        d.quiet(3);
        d.feed(&[at(95, 58.0)], true);
        assert_eq!(d.busy(2), Outside);
    }

    #[test]
    fn power_is_read_as_a_share_of_the_limit() {
        assert_eq!(parse_sample("32, 2980, 24564, 28.74, 450.00").and_then(|s| s.power).map(|p| p.round()), Some(6.0));
        assert_eq!(parse_sample("32, 2980, 24564, [N/A], 450.00").map(|s| s.power), Some(None));
        assert_eq!(parse_sample("32, 2980, 24564, 28.74, 0").map(|s| s.power), Some(None));
    }

    #[test]
    fn a_spilled_training_is_busy_though_it_draws_little_power() {
        let d = Feeder::new();
        let quiet = |line| d.0.quiet(&parse_sample(line).unwrap());
        assert!(!quiet("100, 22980, 24564, 70.50, 450.00, 1650, 3135"));
        // the desktop drawn at idle clocks, and a loaded server that waits
        assert!(quiet("60, 2980, 24564, 28.74, 450.00, 495, 3135"));
        assert!(quiet("11, 20162, 24564, 50.94, 450.00, 1650, 3135"));
        // a video played beside it holds the clock up
        assert!(quiet("85, 20162, 24564, 50.94, 450.00, 1650, 3135"));
        // a card that reports no clock is judged by power alone
        assert!(quiet("100, 22980, 24564, 70.50, 450.00, [N/A], [N/A]"));
    }

    #[test]
    fn vram_not_available_still_gives_utilization() {
        assert_eq!(
            parse_sample("0, [N/A], [N/A]"),
            Some(Sample { util: 0, mem_used: None, mem_total: None, power: None, clock: None })
        );
    }

    #[test]
    fn unreadable_utilization_is_no_sample() {
        assert_eq!(parse_sample("[N/A], 500, 24564"), None);
        assert_eq!(parse_sample("nan, 500, 24564"), None);
        assert_eq!(parse_sample("101, 500, 24564"), None);
    }

    #[test]
    fn which_skips_files_that_cannot_run() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("tool"), "x").unwrap();
        std::fs::write(b.join("tool"), "#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(b.join("tool"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let found = which_in("tool", format!("{}:{}", a.display(), b.display()).as_ref());
        assert_eq!(found, Some(b.join("tool").to_string_lossy().into_owned()));
    }

    #[test]
    fn a_program_that_hangs_is_cut_off() {
        let began = Instant::now();
        assert_eq!(output_within("sleep", &["5"], Duration::from_millis(200)), None);
        assert!(began.elapsed() < Duration::from_secs(2));
        assert_eq!(output_within("echo", &["hi"], Duration::from_secs(5)).as_deref(), Some("hi\n"));
        // A grandchild that keeps the output open does not hold the caller past the limit.
        let began = Instant::now();
        assert_eq!(output_within("sh", &["-c", "sleep 5 & echo hi"], Duration::from_millis(300)), None);
        assert!(began.elapsed() < Duration::from_secs(2));
    }
}
