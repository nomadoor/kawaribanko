//! The supervisor every job runs under: `kwb __shim <exit-file> -- CMD...`.
//!
//! The daemon launches this instead of the job's command. It keeps the job's token in its own
//! environment for the whole job, so the job holds its turn even when the command rebuilds its
//! environment (`env -i`) or the daemon crashes before it saved a PID. It marks itself a child
//! subreaper, so descendants that are orphaned (double forks, setsid, a parent that exits first)
//! become its children instead of init's, and it exits only when every one of them is gone. The
//! command's exit code is written to <exit-file>, so a restarted daemon still learns the result.
//!
//! On SIGTERM or SIGINT it passes the signal to every descendant, adopted orphans included, and
//! keeps waiting for them.
//!
//! A Windows program (`blender.exe ...`) is run through `kwb-winrun.exe`, which keeps it and
//! everything it starts in a Job Object: the shim sees only the WSL side of a Windows program,
//! so without the helper it could neither wait for what Blender starts nor stop it.

use std::ffi::OsString;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::Command;

use crate::procs::{descendants, signal_if_same};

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
            eprintln!("kawaribanko: {HELPER} がないので、Windowsのプログラムが起こしたプロセスは待てず、止められない");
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
    let cmd = through_helper(cmd, find_helper().as_deref(), windows_name);
    let mut command = Command::new(&cmd[0]);
    command.args(&cmd[1..]);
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
    let mut code: Option<i32> = None;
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
            }
            continue; // there may be more to collect at once
        }
        if let Some(sig) = take_signal(&set, 50) {
            forward(sig); // the whole tree, not only direct children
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
