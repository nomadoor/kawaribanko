//! `kwb setup` and `kwb doctor`: getting kawaribanko going on a new machine, and finding what
//! is wrong on one where it does not go. Everything about other software (Claude Code,
//! ComfyUI) is left to the integrations: `kwb-NAME setup` and `kwb-NAME doctor`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use kawaribanko_client::ask::{choose, confirm, report};
use kawaribanko_client::{config_value, set_config_value, t};
use kawaribanko_proto::Status;

use crate::gpu;

fn wsl() -> bool {
    Path::new("/dev/dxg").exists() || std::env::var_os("WSL_DISTRO_NAME").is_some()
}

/// The integrations installed with kwb: `kwb-NAME` programs beside it.
pub fn integrations() -> Vec<(String, PathBuf)> {
    // Only beside kwb: other programs named kwb-* on PATH need not know `setup` and `doctor`.
    let dirs: Vec<PathBuf> =
        std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)).into_iter().collect();
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        let mut here: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_str()?.strip_prefix("kwb-")?.to_string();
                // kwb-winrun.exe is kwb's own Windows helper, not an integration.
                let usable = !name.contains('.') && gpu::which_in_dir(&dir, &format!("kwb-{name}"));
                usable.then(|| (name, e.path()))
            })
            .collect();
        here.sort();
        for (name, path) in here {
            if !found.iter().any(|(n, _)| *n == name) {
                found.push((name, path));
            }
        }
    }
    found
}

fn run_integration(path: &Path, what: &str, yes: bool) -> bool {
    let mut c = Command::new(path);
    // The integration speaks as kwb does, even if config.toml could not be written.
    c.arg(what)
        .env("KWB", crate::cli::me())
        .env("KAWARIBANKO_LANG", if kawaribanko_client::ja() { "ja" } else { "en" });
    if yes {
        c.arg("--yes");
    }
    c.status().is_ok_and(|s| s.success())
}

/// The GPU's name and driver, as nvidia-smi says.
fn gpu_name() -> Option<String> {
    if std::env::var_os("KAWARIBANKO_FAKE_GPU").is_some_and(|v| !v.is_empty()) {
        return Some("fake GPU (KAWARIBANKO_FAKE_GPU)".into());
    }
    let out = gpu::output_within(
        &gpu::smi(),
        &["--query-gpu=name,driver_version", "--format=csv,noheader"],
        Duration::from_secs(10),
    )?;
    let line = out.lines().next()?.trim().to_string();
    (!line.is_empty()).then_some(line)
}

fn daemon_status() -> Option<Status> {
    let (code, v) = kawaribanko_client::call("GET", "/status", None, Duration::from_secs(2)).ok()?;
    (code == 200).then(|| serde_json::from_value(v).ok()).flatten()
}

/// The daemon's pid: as it says, or for a daemon too old to say, the `kwb daemon` of this
/// user whose working folder is the state folder (the daemon works in it).
fn daemon_pid(s: &Status) -> Option<u32> {
    if let Some(d) = &s.daemon {
        return Some(d.pid);
    }
    let home = kawaribanko_client::home();
    crate::procs::all_pids().into_iter().find_map(|pid| {
        let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let words: Vec<&[u8]> = raw.split(|&b| b == 0).filter(|w| !w.is_empty()).collect();
        let is_daemon = words.len() == 2 && words[0].ends_with(b"kwb") && words[1] == b"daemon";
        let here = std::fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|c| c == home);
        (is_daemon && here).then_some(pid as u32)
    })
}

/// A daemon left running from before an update: of another version, too old to say, or running
/// a program file since replaced (an install over the same version).
/// The pid is 0 for a daemon too old to say whose process was not found: it has to be stopped
/// by hand.
fn old_daemon(s: &Status) -> Option<(String, u32)> {
    let pid = daemon_pid(s);
    let version = s.daemon.as_ref().map(|d| d.version.clone());
    let exe = pid.and_then(|pid| std::fs::read_link(format!("/proc/{pid}/exe")).ok());
    let replaced = exe.is_some_and(|e| e.to_string_lossy().ends_with(" (deleted)"));
    let old = version.as_deref() != Some(env!("CARGO_PKG_VERSION")) || replaced;
    let shown = version.unwrap_or_else(|| t!("不明（古い）", "unknown (old)"));
    old.then_some((shown, pid.unwrap_or(0)))
}

/// Stops the daemon and starts this version. Jobs that run go on: they live under their
/// supervisors, and the new daemon takes them over.
fn restart(pid: u32) -> bool {
    if pid == 0 {
        report(
            false,
            &t!(
                "窓口の pid が分からない。kwb daemon を止めてから、もう一度",
                "the queue's pid is not known; stop kwb daemon and run again"
            ),
        );
        return false;
    }
    // SAFETY: a plain signal to the daemon's pid.
    unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until && std::path::Path::new(&format!("/proc/{pid}")).exists() {
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = crate::cli::start_daemon();
    daemon_status().is_some_and(|s| old_daemon(&s).is_none())
}

pub fn setup(yes: bool, lang: Option<String>) -> i32 {
    // Language first: everything after speaks it, in this run and the next ones.
    if let Some(l) = lang.as_deref().filter(|l| !matches!(*l, "en" | "ja")) {
        report(false, &format!("--lang {l}: en / ja"));
        return 2;
    }
    let mut ok = true;
    let lang = lang.or_else(|| config_value("lang")).unwrap_or_else(|| {
        let default = if kawaribanko_client::ja() { "ja" } else { "en" };
        choose("Language / 言語", &["en", "ja"], default, yes)
    });
    kawaribanko_client::use_lang(&lang);
    match set_config_value("lang", &lang) {
        Ok(()) => {
            report(true, &format!("lang = {lang} ({})", kawaribanko_client::config_dir().join("config.toml").display()))
        }
        Err(e) => {
            report(false, &format!("config.toml: {e}"));
            ok = false;
        }
    }
    match (gpu_name(), gpu::read_sample()) {
        (Some(name), Some(_)) => report(true, &format!("GPU: {name}")),
        _ => {
            ok = false;
            report(
                false,
                &t!(
                    "GPUが読めない。nvidia-smi が動くか確かめて（NVIDIAのGPUとドライバーが要る）",
                    "cannot read the GPU. Check that nvidia-smi works (an NVIDIA GPU and its driver are needed)"
                ),
            );
        }
    }
    if let Err(why) = crate::cli::start_daemon() {
        report(false, &why);
    }
    match daemon_status() {
        Some(s) => match old_daemon(&s) {
            Some((v, pid)) => {
                let q = t!(
                    "動いている窓口は古い版（{v}、pid {pid}）。起こし直す？（走っている作業は続く）",
                    "the queue that runs is an old version ({v}, pid {pid}). Restart it? (running jobs go on)"
                );
                if !confirm(&q, yes) {
                    report(
                        true,
                        &t!(
                            "窓口は古い版のまま（起こし直さなかった）",
                            "the queue stays the old version (not restarted)"
                        ),
                    );
                } else if restart(pid) {
                    report(true, &t!("窓口を起こし直した", "restarted the queue"));
                } else {
                    ok = false;
                    report(false, &t!("窓口を起こし直せなかった", "could not restart the queue"));
                }
            }
            None => report(true, &t!("窓口が動いている", "the queue runs")),
        },
        None => {
            ok = false;
            report(
                false,
                &t!("窓口が起きない。kwb doctor で詳しく見る", "the queue does not start; kwb doctor tells more"),
            );
        }
    }
    if wsl() {
        ok &= windows_helper(true);
    }
    for (name, path) in integrations() {
        println!("-- kwb {name}");
        ok &= run_integration(&path, "setup", yes);
    }
    if wsl() {
        println!(
            "{}",
            t!(
                "Windowsのウィジェットは、Releases の kawaribanko の setup.exe を Windows で開いて入れる",
                "For the Windows widget, run the kawaribanko setup .exe from the Releases page on Windows"
            )
        );
    }
    i32::from(!ok)
}

/// Inside WSL: whether kwb-winrun.exe is where the supervisor looks for it.
fn windows_helper(say: bool) -> bool {
    let beside = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join(crate::shim::HELPER)));
    let found =
        beside.filter(|p| p.is_file()).map(|p| p.display().to_string()).or_else(|| gpu::which(crate::shim::HELPER));
    if say {
        match &found {
            Some(p) => report(true, &format!("{}: {p}", crate::shim::HELPER)),
            None => report(
                false,
                &t!(
                    "{} がない。Windowsのプログラム（.exe）が起こしたプロセスを待てず、止められない。kwb と同じ場所に置く",
                    "no {}: what Windows programs (.exe) start can be neither waited for nor stopped. Put it beside kwb",
                    crate::shim::HELPER
                ),
            ),
        }
    }
    found.is_some()
}

pub fn doctor() -> i32 {
    let mut ok = true;
    let mut check = |good: bool, what: String| {
        ok &= good;
        report(good, &what);
    };
    println!("kwb {}", env!("CARGO_PKG_VERSION"));
    // The integrations ship with kwb; kwb passes its names of before (kwb hook, kwb __comfy-free)
    // on to them, so one left out breaks settings and holders made before.
    let have: Vec<String> = integrations().into_iter().map(|(n, _)| n).collect();
    let missing: Vec<&str> = ["agents", "comfy"].into_iter().filter(|n| !have.iter().any(|h| h == n)).collect();
    check(
        missing.is_empty(),
        if missing.is_empty() {
            t!("連携: {}", "integrations: {}", have.join(", "))
        } else {
            let names = missing.iter().map(|n| format!("kwb-{n}")).collect::<Vec<_>>().join(", ");
            t!("{names} が kwb の隣にない。kwb と同じ場所に入れる", "{names} not beside kwb; install them where kwb is")
        },
    );
    let lang = config_value("lang");
    check(
        true,
        format!("lang: {}", lang.unwrap_or_else(|| t!("（設定なし。ロケールから）", "(not set; from the locale)"))),
    );
    let smi = gpu::smi();
    match (gpu_name(), gpu::read_sample()) {
        (Some(name), Some(s)) => check(true, format!("GPU: {name} ({smi}), util {}%", s.util)),
        _ => check(false, t!("GPUが読めない（{smi}）", "cannot read the GPU ({smi})")),
    }
    let home = kawaribanko_client::home();
    {
        use std::os::unix::fs::MetadataExt;
        match std::fs::metadata(&home) {
            Ok(m) if m.uid() == kawaribanko_client::uid() && m.mode() & 0o077 == 0 => {
                check(true, t!("状態のフォルダ: {}", "state folder: {}", home.display()))
            }
            Ok(_) => check(
                false,
                t!(
                    "状態のフォルダ {} は自分だけが開けるようにする（chmod 700）",
                    "the state folder {} must be yours alone (chmod 700)",
                    home.display()
                ),
            ),
            Err(_) => check(
                true,
                t!(
                    "状態のフォルダはまだない（最初の kwb で作る）: {}",
                    "no state folder yet (the first kwb makes it): {}",
                    home.display()
                ),
            ),
        }
    }
    match daemon_status() {
        Some(s) => {
            match old_daemon(&s) {
                Some((v, pid)) => check(
                    false,
                    t!(
                        "窓口が古い版（{v}、pid {pid}）。kwb setup で起こし直せる",
                        "the queue is an old version ({v}, pid {pid}); kwb setup restarts it"
                    ),
                ),
                None => check(
                    true,
                    t!("窓口が動いている（pid {}）", "the queue runs (pid {})", daemon_pid(&s).unwrap_or(0)),
                ),
            }
            let state =
                serde_json::to_value(s.gpu.state).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
            check(state != "unmeasurable", format!("GPU: {state}"));
        }
        None => {
            let log = home.join("daemon.log");
            check(
                true,
                t!(
                    "窓口は動いていない（次の kwb で起きる）。うまく起きなければ {} を見る",
                    "the queue is not running (the next kwb starts it); if it fails, see {}",
                    log.display()
                ),
            );
        }
    }
    if wsl() {
        let found = windows_helper(true);
        ok &= found;
    }
    for (name, path) in integrations() {
        println!("-- kwb {name} ({})", path.display());
        ok &= run_integration(&path, "doctor", false);
    }
    i32::from(!ok)
}
