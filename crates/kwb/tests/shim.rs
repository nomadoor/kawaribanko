//! The supervisor (`kwb __shim`) as the daemon runs it.

use std::process::Command;
use std::time::{Duration, Instant};

const KWB: &str = env!("CARGO_BIN_EXE_kwb");

#[test]
fn a_term_reaches_the_command_and_its_code_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let exit = dir.path().join("exit");
    let mut shim = Command::new(KWB).args(["__shim", exit.to_str().unwrap(), "--", "sleep", "30"]).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    unsafe { libc::kill(shim.id() as i32, libc::SIGTERM) };
    let began = Instant::now();
    let status = shim.wait().unwrap();
    assert!(began.elapsed() < Duration::from_secs(3));
    assert_eq!(status.code(), Some(128 + libc::SIGTERM));
    assert_eq!(std::fs::read_to_string(exit).unwrap(), (128 + libc::SIGTERM).to_string());
}

#[test]
fn it_waits_for_orphans_and_keeps_the_commands_code() {
    let dir = tempfile::tempdir().unwrap();
    let exit = dir.path().join("exit");
    let began = Instant::now();
    let status = Command::new(KWB)
        .args(["__shim", exit.to_str().unwrap(), "--", "sh", "-c", "(sleep 0.5 &) ; exit 3"])
        .status()
        .unwrap();
    assert!(began.elapsed() >= Duration::from_millis(450)); // the orphan was waited for
    assert_eq!(status.code(), Some(3));
    assert_eq!(std::fs::read_to_string(exit).unwrap(), "3");
}

#[test]
fn a_command_that_cannot_start_gives_127() {
    let dir = tempfile::tempdir().unwrap();
    let exit = dir.path().join("exit");
    let status = Command::new(KWB)
        .args(["__shim", exit.to_str().unwrap(), "--", "/no/such/program"])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(127));
    assert_eq!(std::fs::read_to_string(exit).unwrap(), "127");
}
