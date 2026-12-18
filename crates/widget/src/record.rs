//! The widget's own record of when it started, why it ended, and any panic, in
//! `%LOCALAPPDATA%\kawaribanko\widget.log`. The widget has no console, so without this a crash
//! leaves nothing behind.
//!
//! Every end the widget sees writes `END` last. A start that finds the record not ending so says
//! the one before vanished without a word: killed (Task Manager, Windows logging off) or brought
//! down in a way no hook sees.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::lang::{ja, tr};

/// Past this size the record moves to `widget.old.log` and starts again.
const KEEP: u64 = 256 * 1024;
/// What the last line of an end the widget saw starts with, in either language (the language
/// may change between runs).
const ENDS: [&str; 2] = ["終了", "End"];

fn path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("kawaribanko").join("widget.log"))
}

/// Adds one line, stamped with the local time. Failing to write is not worth stopping for.
pub fn write(what: &str) {
    if let Some(p) = path() {
        let _ = write_to(&p, &stamp(), what);
    }
}

fn write_to(p: &Path, stamp: &str, what: &str) -> std::io::Result<()> {
    if let Some(dir) = p.parent() {
        fs::create_dir_all(dir)?;
    }
    if fs::metadata(p).is_ok_and(|m| m.len() > KEEP) {
        fs::rename(p, p.with_file_name("widget.old.log"))?;
    }
    // Lines after the first (a long panic message) are indented, so each entry starts with a stamp.
    let text = what.trim_end().replace('\n', "\n    ");
    let mut f = OpenOptions::new().create(true).append(true).open(p)?;
    writeln!(f, "{stamp} {text}")
}

/// The start of the widget: notes it, and whether the one before ended without a word.
pub fn started() {
    if let Some(p) = path() {
        if fs::read_to_string(&p).is_ok_and(|t| !ended(&t)) {
            write(tr(
                "前回は終了を書かずに消えた（強制終了、Windows のサインアウト、または落ちた）",
                "The last run vanished without writing its end (killed, Windows sign-out, or a crash)",
            ));
        }
    }
    let (version, pid) = (env!("CARGO_PKG_VERSION"), std::process::id());
    write(&if ja() { format!("起動 {version} (pid {pid})") } else { format!("Start {version} (pid {pid})") });
}

/// The end of the widget, with why.
pub fn ended_by(why: &str) {
    write(&format!("{}: {why}", tr(ENDS[0], ENDS[1])));
}

/// Whether a record closes with an end the widget saw (or is empty).
fn ended(text: &str) -> bool {
    text.lines()
        .rev()
        .find(|l| !l.trim().is_empty() && !l.starts_with(' '))
        .is_none_or(|l| ENDS.iter().any(|end| l.contains(&format!(" {end}: "))))
}

/// Writes a panic down before the usual handling (which, without a console, shows nothing).
/// A panic in the event loop takes the widget down; one in a helper thread stops only that
/// thread, so it is noted all the same.
pub fn catch_panics() {
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current().name().unwrap_or(tr("名前なし", "unnamed")).to_string();
        let what = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| tr("（中身の読めない panic）", "(a panic with an unreadable message)").into());
        let at = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
        write(&if ja() {
            format!("panic（{thread} のスレッド、{at}）: {what}")
        } else {
            format!("panic (thread {thread}, {at}): {what}")
        });
        before(info);
    }));
}

#[cfg(windows)]
fn stamp() -> String {
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: GetLocalTime only fills the struct it is given.
    let t = unsafe {
        let mut t = std::mem::zeroed();
        GetLocalTime(&mut t);
        t
    };
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

#[cfg(not(windows))]
fn stamp() -> String {
    let s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    format!("@{s}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_is_ended_only_by_an_end_line() {
        assert!(ended(""));
        assert!(ended("2026-12-10 10:00:00 起動 0.2.0 (pid 1)\n2026-12-10 11:00:00 終了: トレイの「終了」\n"));
        assert!(!ended("2026-12-10 10:00:00 起動 0.2.0 (pid 1)\n"));
        assert!(ended("2026-12-10 10:00:00 Start 0.2.0 (pid 1)\n2026-12-10 11:00:00 End: the window closed\n"));
        assert!(!ended("2026-12-10 10:00:00 Start 0.2.0 (pid 1)\n"));
        // An indented line belongs to the entry above it.
        assert!(!ended("2026-12-10 10:00:00 panic（main のスレッド、a.rs:1）: x\n    終了: y\n"));
    }

    #[test]
    fn lines_are_appended_and_the_record_moves_aside_when_long() {
        let dir = std::env::temp_dir().join(format!("kwb-record-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let p = dir.join("widget.log");
        write_to(&p, "t1", "起動").unwrap();
        write_to(&p, "t2", "一行目\n二行目").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "t1 起動\nt2 一行目\n    二行目\n");
        fs::write(&p, vec![b'x'; KEEP as usize + 1]).unwrap();
        write_to(&p, "t3", "新しい").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "t3 新しい\n");
        assert!(dir.join("widget.old.log").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
