//! The supervisor every job runs under: `kwb __shim <exit-file> -- CMD...`.
//!
//! The daemon launches this instead of the job's command. It keeps the job's token in its own
//! environment for the whole job, so the job holds its turn even when the command rebuilds its
//! environment (`env -i`) or the daemon crashes before it saved a PID. It marks itself a child
//! subreaper, so descendants that are orphaned (double forks, setsid, a parent that exits first)
//! become its children instead of init's, and it exits only when every one of them is gone. The
//! command's exit code is written to <exit-file>, so a restarted daemon still learns the result.
//! When the command itself ends before what it started, its exit code also goes to `N.main` next
//! to `N.exit`: the daemon can tell the command is over and only what it left is running.
//!
//! On SIGTERM or SIGINT it passes the signal to every descendant, adopted orphans included, and
//! keeps waiting for them.
//!
//! Before the command, it runs the release commands the daemon gave in `KAWARIBANKO_RELEASE`
//! (a JSON list of `[name, argv]`): what holds the GPU loaded and idle lets go first. They run
//! one by one, each cut off after a minute, and their failure does not stop the job.
//!
//! For a server started with `kwb serve`, the daemon also gives `KAWARIBANKO_READY_FILE` and the
//! ready check `KAWARIBANKO_READY` (a shell command, maybe empty). The shim runs the check every
//! second, each cut off after ten seconds, and writes the file once it succeeds (at once without
//! a check): the daemon then takes the turn back and keeps the server as a holder. The check goes
//! on after the command itself ends while what it started lives (a script that puts the server in
//! the background). A server not ready after fifteen minutes is stopped (SIGTERM, then SIGKILL
//! half a minute later); one stopped while coming up is never said to be ready.
//!
//! A Windows program (`blender.exe ...`) is run through `kwb-winrun.exe`, which keeps it and
//! everything it starts in a Job Object: the shim sees only the WSL side of a Windows program,
//! so without the helper it could neither wait for what Blender starts nor stop it.

use kawaribanko_client::t;
use std::ffi::OsString;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::Command;

use crate::procs::{descendants, signal_if_same};

/// Where the command's own exit code goes once it ends, while what it started may still run:
/// `981.exit` → `981.main`.
pub fn main_file(exit_file: &str) -> String {
    match exit_file.strip_suffix(".exit") {
        Some(base) => format!("{base}.main"),
        None => format!("{exit_file}.main"),
    }
}

/// Best effort: on a full disk the daemon still has this process's own exit code.
fn write_exit(path: &str, code: i32) {
    let tmp = format!("{path}.tmp");
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(code.to_string().as_bytes()));
    if written.is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn forward(sig: i32) {
    let me = std::process::id() as i32;
    // Pinned with a pidfd and checked against the start time read with the parent, so a PID
    // reused in between is left alone.
    for (pid, start) in descendants(me) {
        if let Some(start) = start {
            signal_if_same(pid, sig, &start);
        }
    }
}

/// Wait up to `ms` for SIGTERM or SIGINT, which are blocked and so stay pending until asked for.
fn take_signal(set: &libc::sigset_t, ms: i64) -> Option<i32> {
    let wait = libc::timespec { tv_sec: ms / 1000, tv_nsec: (ms % 1000) * 1_000_000 };
    // SAFETY: the set is initialised; the info pointer may be null.
    let sig = unsafe { libc::sigtimedwait(set, std::ptr::null_mut(), &wait) };
    (sig > 0).then_some(sig)
}

pub const HELPER: &str = "kwb-winrun.exe";

/// Where the daemon puts the release commands for the shim.
pub const RELEASE_ENV: &str = "KAWARIBANKO_RELEASE";
const RELEASE_LIMIT_MS: i64 = 60_000;

/// Where the daemon wants to hear that a server is ready, and how to tell (see the top).
pub const READY_FILE_ENV: &str = "KAWARIBANKO_READY_FILE";
pub const READY_ENV: &str = "KAWARIBANKO_READY";
const READY_EVERY: std::time::Duration = std::time::Duration::from_secs(1);
const READY_CHECK_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);
const READY_LIMIT: std::time::Duration = std::time::Duration::from_secs(15 * 60);
const KILL_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

/// The ready check of a server still coming up.
struct Ready {
    file: String,
    check: String,
    since: std::time::Instant,
    next: std::time::Instant,
    /// The check running now: its pid (also its group) and when it started.
    running: Option<(i32, std::time::Instant)>,
    /// When it gave up waiting and sent SIGTERM.
    gave_up: Option<std::time::Instant>,
    /// The ready file could not be written; said once.
    unwritten: bool,
    /// The check failed to start once and was said so; later failures stay quiet.
    unstarted: bool,
}

impl Ready {
    fn from_env() -> Option<Ready> {
        let file = std::env::var(READY_FILE_ENV).ok().filter(|f| !f.is_empty())?;
        let now = std::time::Instant::now();
        let check = std::env::var(READY_ENV).unwrap_or_default();
        Some(Ready {
            file,
            check,
            since: now,
            next: now,
            running: None,
            gave_up: None,
            unwritten: false,
            unstarted: false,
        })
    }

    /// True once the daemon can hear it; a file that cannot be written leaves the checks going.
    fn say_ready(&mut self) -> bool {
        match std::fs::write(&self.file, b"") {
            Ok(()) => {
                println!(
                    "{}",
                    t!(
                        "kawaribanko: 準備ができた。順番を返して居座りになる",
                        "kawaribanko: ready; the turn goes on and it stays up as a holder"
                    )
                );
                true
            }
            Err(e) => {
                if !std::mem::replace(&mut self.unwritten, true) {
                    eprintln!(
                        "{}",
                        t!(
                            "kawaribanko: 準備ができたことを窓口に伝えられない: {e}",
                            "kawaribanko: cannot tell the queue it is ready: {e}"
                        )
                    );
                }
                false
            }
        }
    }

    /// No server will come of it: what is left is stopped, by the same road as the time limit.
    fn give_up(&mut self, why: &str) {
        if self.gave_up.is_none() {
            if children_besides(self.running.map(|(p, _)| p)) {
                eprintln!("{}", t!("kawaribanko: {why}ので止める", "kawaribanko: {why}; stopping it"));
            }
            self.cut();
            forward(libc::SIGTERM);
            self.gave_up = Some(std::time::Instant::now());
        }
    }

    /// Stops the check running now, if any; it is reaped by the loop.
    fn cut(&mut self) {
        if let Some((pid, _)) = self.running.take() {
            // SAFETY: kill on the group this shim made for the check.
            unsafe { libc::killpg(pid, libc::SIGKILL) };
        }
    }

    /// Between waits: start the next check, or cut one that hangs. False once there is no
    /// server left to wait for (`main_done`: the command itself has ended).
    fn tend(&mut self, set: &libc::sigset_t, main_done: bool) -> bool {
        let now = std::time::Instant::now();
        if let Some(at) = self.gave_up {
            if now - at > KILL_AFTER && now >= self.next {
                forward(libc::SIGKILL); // again each second: what forks meanwhile goes too
                self.next = now + READY_EVERY;
            }
            return true;
        }
        if main_done && !children_besides(self.running.map(|(p, _)| p)) {
            eprintln!(
                "{}",
                t!(
                    "kawaribanko: 準備ができる前にサーバーが終わった",
                    "kawaribanko: the server ended before it was ready"
                )
            );
            self.cut();
            return false;
        }
        match self.running {
            Some((_, started)) if now - started > READY_CHECK_LIMIT => {
                self.cut();
                self.next = now + READY_EVERY;
            }
            Some(_) => {}
            None if now - self.since > READY_LIMIT => {
                let why = t!("15分たっても準備ができない（{}）", "not ready after 15 minutes ({})", self.check);
                self.give_up(&why);
            }
            None if now >= self.next => {
                let mut command = Command::new("sh");
                command
                    .args(["-c", &self.check])
                    .env_remove(RELEASE_ENV)
                    .env_remove(READY_FILE_ENV)
                    .env_remove(READY_ENV)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                let mask = *set;
                // SAFETY: sigprocmask and setpgid are async-signal-safe.
                unsafe {
                    command.pre_exec(move || {
                        if libc::sigprocmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut()) != 0
                            || libc::setpgid(0, 0) != 0
                        {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
                match command.spawn() {
                    Ok(child) => {
                        self.running = Some((child.id() as i32, now));
                        std::mem::forget(child); // reaped by the loop with waitpid(-1)
                    }
                    Err(e) => {
                        if !std::mem::replace(&mut self.unstarted, true) {
                            eprintln!(
                                "{}",
                                t!(
                                    "kawaribanko: 準備の確かめを起こせない: {e}",
                                    "kawaribanko: cannot start the readiness check: {e}"
                                )
                            );
                        }
                        self.next = now + READY_EVERY;
                    }
                }
            }
            None => {}
        }
        true
    }

    /// A process the loop reaped: true when it was the check and it said ready.
    fn reaped(&mut self, pid: i32, status: i32) -> bool {
        if self.running.is_some_and(|(p, _)| p == pid) {
            self.running = None;
            self.next = std::time::Instant::now() + READY_EVERY;
            return self.gave_up.is_none() && std::process::ExitStatus::from_raw(status).success();
        }
        false
    }
}

/// Whether this shim has a child other than `except`: orphans it adopted count, being its
/// children now.
fn children_besides(except: Option<i32>) -> bool {
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else { return true };
    tasks.flatten().any(|t| match std::fs::read_to_string(t.path().join("children")) {
        Err(_) => true, // unreadable: assume there is one
        Ok(c) => c.split_whitespace().filter_map(|p| p.parse::<i32>().ok()).any(|p| Some(p) != except),
    })
}

/// Runs each release command to its end or its limit. A stop signal ends the waiting and is
/// returned, so the job is not started.
fn release_holders(set: &libc::sigset_t) -> Option<i32> {
    let list: Vec<(String, Vec<String>)> =
        std::env::var(RELEASE_ENV).ok().and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default();
    for (name, argv) in list.into_iter().filter(|(_, a)| !a.is_empty()) {
        println!("{}", t!("kawaribanko: {name} を下ろす", "kawaribanko: letting go {name}"));
        let mut command = Command::new(&argv[0]);
        command.args(&argv[1..]).env_remove(RELEASE_ENV).env_remove(READY_FILE_ENV).env_remove(READY_ENV);
        let mask = *set;
        // SAFETY: sigprocmask is async-signal-safe; the stop signals are blocked only for the shim.
        unsafe {
            command.pre_exec(move || {
                if libc::sigprocmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut()) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // Its own group, so whatever it leaves behind can be ended with it.
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = match command.spawn() {
            Ok(c) => c,
            Err(e) => {
                eprintln!(
                    "{}",
                    t!(
                        "kawaribanko: {name} を下ろすコマンドを起こせない: {e}",
                        "kawaribanko: cannot start the command that lets go {name}: {e}"
                    )
                );
                continue;
            }
        };
        let mut waited = 0;
        loop {
            match child.try_wait() {
                Ok(Some(st)) if !st.success() => {
                    eprintln!(
                        "{}",
                        t!(
                            "kawaribanko: {name} を下ろすコマンドが失敗した（{st}）",
                            "kawaribanko: the command that lets go {name} failed ({st})"
                        )
                    );
                    break;
                }
                Ok(Some(_)) | Err(_) => break,
                Ok(None) => {}
            }
            if let Some(sig) = take_signal(set, 100) {
                let _ = child.kill();
                let _ = child.wait();
                end_group(child.id());
                return Some(sig);
            }
            waited += 100;
            if waited >= RELEASE_LIMIT_MS {
                eprintln!(
                    "{}",
                    t!(
                        "kawaribanko: {name} を下ろすのに1分かかっても終わらないので、待たずに始める",
                        "kawaribanko: letting go {name} has not ended after a minute; starting without waiting"
                    )
                );
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
        end_group(child.id());
    }
    None
}

/// Ends what a release command left behind in its group and reaps it: the shim is their
/// subreaper, and would otherwise wait for them before it ends.
fn end_group(leader: u32) {
    let group = leader as libc::pid_t;
    // SAFETY: plain syscalls on a process group this shim made.
    unsafe {
        if libc::killpg(group, libc::SIGKILL) == 0 {
            while libc::waitpid(-group, std::ptr::null_mut(), 0) > 0 {}
        }
    }
}

/// The Windows helper: next to this kwb, else on the PATH.
fn find_helper() -> Option<OsString> {
    let beside = std::env::current_exe().ok().and_then(|exe| {
        // A kwb replaced on disk while running reads as "kwb (deleted)"; its folder still holds.
        exe.parent().map(|d| d.join(HELPER))
    });
    if let Some(path) = beside.filter(|p| p.is_file()) {
        return Some(path.into_os_string());
    }
    crate::gpu::which(HELPER).map(OsString::from)
}

/// The Windows name of the program WSL would run for `name`: looked up here (the job's folder
/// and PATH), then turned into a Windows path. The helper is a Windows program and would read
/// /mnt/c/... as nothing, or look a bare name up in Windows' own PATH and maybe find another.
fn windows_name(name: &std::ffi::OsStr) -> Option<OsString> {
    let text = name.to_str()?;
    let found = if text.contains('/') { Some(text.to_string()) } else { crate::gpu::which(text) }?;
    let abs = std::path::absolute(&found).ok()?;
    let out = Command::new("wslpath").arg("-w").arg(&abs).stderr(std::process::Stdio::null()).output().ok()?;
    let win = String::from_utf8(out.stdout).ok()?.trim_end_matches(['\r', '\n']).to_string();
    (out.status.success() && !win.is_empty()).then(|| OsString::from(win))
}

/// A Windows program goes through the helper; anything else, and the helper itself, as is.
/// Without the helper the program still runs, with a word in the log about what is lost.
fn through_helper(
    cmd: &[OsString],
    helper: Option<&std::ffi::OsStr>,
    windows_name: impl Fn(&std::ffi::OsStr) -> Option<OsString>,
) -> Vec<OsString> {
    let name = cmd[0].to_string_lossy().to_ascii_lowercase();
    let base = name.rsplit(['/', '\\']).next().unwrap_or(&name);
    if !base.ends_with(".exe") || base == HELPER {
        return cmd.to_vec();
    }
    match helper {
        Some(h) => {
            let program = windows_name(&cmd[0]).unwrap_or_else(|| cmd[0].clone());
            [h.to_os_string(), program].into_iter().chain(cmd[1..].iter().cloned()).collect()
        }
        None => {
            eprintln!(
                "{}",
                t!(
                    "kawaribanko: {HELPER} がないので、Windowsのプログラムが起こしたプロセスは待てず、止められない",
                    "kawaribanko: no {HELPER}, so what the Windows program starts can be neither waited for nor stopped"
                )
            );
            cmd.to_vec()
        }
    }
}

pub fn main(args: &[std::ffi::OsString]) -> i32 {
    let (exit_file, cmd) = match args {
        [exit_file, sep, cmd @ ..] if sep == "--" && !cmd.is_empty() => (exit_file.to_string_lossy().into_owned(), cmd),
        _ => {
            eprintln!("usage: kwb __shim <exit-file> -- CMD...");
            return 2;
        }
    };
    // SAFETY: prctl and signal-mask calls with plain values.
    unsafe {
        if libc::prctl(
            libc::PR_SET_CHILD_SUBREAPER,
            1 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        ) != 0
        {
            eprintln!("kawaribanko: could not become a subreaper; orphans may escape");
        }
    }
    // The stop signals are taken in turn by sigtimedwait instead of by a handler. The command
    // must not inherit the blocking: it is undone in the child before exec.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe {
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        if libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
            eprintln!("kawaribanko: could not take the stop signals; not starting the command");
            write_exit(&exit_file, 127);
            return 127;
        }
    }
    if let Some(sig) = take_signal(&set, 0) {
        // Cancelled before the command started: do not start it.
        write_exit(&exit_file, 128 + sig);
        return 128 + sig;
    }
    if let Some(sig) = release_holders(&set) {
        write_exit(&exit_file, 128 + sig);
        return 128 + sig;
    }
    let mut ready = Ready::from_env();
    let cmd = through_helper(cmd, find_helper().as_deref(), windows_name);
    let mut command = Command::new(&cmd[0]);
    command.args(&cmd[1..]).env_remove(RELEASE_ENV).env_remove(READY_FILE_ENV).env_remove(READY_ENV);
    // SAFETY: sigprocmask is async-signal-safe; the set lives on this stack until spawn returns.
    unsafe {
        command.pre_exec(move || {
            if libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let main_proc = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            eprintln!("kawaribanko: could not start: {e}");
            write_exit(&exit_file, 127);
            return 127;
        }
    };
    let main_pid = main_proc.id() as i32;
    std::mem::forget(main_proc); // reaped below with waitpid(-1), like every adopted orphan
    if ready.as_mut().is_some_and(|r| r.check.trim().is_empty() && r.say_ready()) {
        ready = None;
    }
    let mut code: Option<i32> = None;
    // A check that passed, judged once everything ended meanwhile is collected: a server that
    // died is not counted alive as a zombie not yet reaped.
    let mut passed = false;
    loop {
        let mut status = 0;
        // SAFETY: waitpid with a valid out-pointer.
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break; // ECHILD: no child left, adopted orphans included
        }
        if pid > 0 {
            if pid == main_pid {
                let st = std::process::ExitStatus::from_raw(status);
                code = st.code().or_else(|| st.signal().map(|s| 128 + s));
                // What it started may go on: the daemon learns the command itself is over, and when.
                write_exit(&main_file(&exit_file), code.unwrap_or(1));
                if code != Some(0) {
                    // The command failed before its server was ready: whatever it left is no server.
                    if let Some(r) = ready.as_mut() {
                        r.give_up(&t!(
                            "準備ができる前に起こすコマンドが失敗した",
                            "the start command failed before it was ready"
                        ));
                    }
                }
            } else if ready.as_mut().is_some_and(|r| r.reaped(pid, status)) {
                passed = true;
            }
            continue; // there may be more to collect at once
        }
        if std::mem::take(&mut passed) {
            // Judged only now that whatever ended meanwhile is reaped: a check that passed when no
            // server is left has ended the loop (ECHILD) and is never counted.
            if ready.as_mut().is_some_and(|r| r.gave_up.is_none() && r.say_ready()) {
                ready = None;
            }
        }
        if ready.as_mut().is_some_and(|r| !r.tend(&set, code.is_some())) {
            ready = None;
        }
        if let Some(sig) = take_signal(&set, 50) {
            // The whole tree, not only direct children. Stopped while coming up: never ready.
            forward(sig);
            if let Some(r) = ready.as_mut() {
                r.cut();
                if r.gave_up.is_none() {
                    ready = None;
                } // else kept: what ignores the stop still gets SIGKILL
            }
        }
    }
    let code = code.unwrap_or(1);
    write_exit(&exit_file, code);
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[test]
    fn a_windows_program_goes_through_the_helper() {
        let h = Some(std::ffi::OsStr::new("/x/kwb-winrun.exe"));
        let win = |n: &std::ffi::OsStr| {
            (n == "/mnt/c/Program Files/Blender/BLENDER.EXE")
                .then(|| OsString::from(r"C:\Program Files\Blender\BLENDER.EXE"))
        };
        // the program as Windows knows it, or as given when it cannot be found here
        assert_eq!(
            through_helper(&words(&["/mnt/c/Program Files/Blender/BLENDER.EXE", "-b", "a.blend"]), h, win),
            words(&["/x/kwb-winrun.exe", r"C:\Program Files\Blender\BLENDER.EXE", "-b", "a.blend"])
        );
        assert_eq!(
            through_helper(&words(&["blender.exe", "-b"]), h, win),
            words(&["/x/kwb-winrun.exe", "blender.exe", "-b"])
        );
        // not a Windows program, the helper itself, or no helper: as is
        assert_eq!(through_helper(&words(&["python", "train.py"]), h, win), words(&["python", "train.py"]));
        assert_eq!(through_helper(&words(&["kwb-winrun.exe", "a.exe"]), h, win), words(&["kwb-winrun.exe", "a.exe"]));
        assert_eq!(through_helper(&words(&["blender.exe"]), None, win), words(&["blender.exe"]));
    }
}
