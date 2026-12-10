//! `kwb-winrun.exe PROGRAM ARGS...`: runs a Windows program for kawaribanko.
//!
//! The job supervisor in WSL (`kwb __shim`) sees only the WSL side of a Windows program, so it
//! could neither wait for what that program starts (Blender's own helpers) nor stop it. This
//! helper puts itself in a Job Object first, so everything it starts is in the job too:
//!
//! - it ends only when every process in the job has ended, with the program's exit code, so the
//!   turn is given back only when the GPU work is really over;
//! - the job is closed when this helper ends, however it ends (the shim stopping it, a crash), and
//!   closing it kills everything left in it.

#[cfg(windows)]
fn main() {
    std::process::exit(windows::run(std::env::args_os().skip(1).collect()));
}

#[cfg(not(windows))]
fn main() {
    eprintln!("kwb-winrun runs only on Windows");
    std::process::exit(2);
}

#[cfg(windows)]
mod windows {
    use std::ffi::OsString;
    use std::process::Command;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAccountingInformation,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    /// A job that kills what is left in it when its last handle closes (this process ending),
    /// with this process already in it: what it starts from now on is in it too.
    fn join_new_job() -> Option<HANDLE> {
        // SAFETY: plain Win32 calls on handles owned here; the job handle is kept open for the
        // life of the process on purpose.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let set = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if set == 0 || AssignProcessToJobObject(job, GetCurrentProcess()) == 0 {
                return None;
            }
            Some(job)
        }
    }

    /// How many processes are alive in the job, this helper included.
    fn alive(job: HANDLE) -> Option<u32> {
        // SAFETY: the out-buffer is the struct the class asks for.
        unsafe {
            let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
            let ok = QueryInformationJobObject(
                job,
                JobObjectBasicAccountingInformation,
                &mut info as *mut _ as *mut std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            );
            (ok != 0).then_some(info.ActiveProcesses)
        }
    }

    pub fn run(mut args: Vec<OsString>) -> i32 {
        if args.first().is_some_and(|a| a == "--") {
            args.remove(0);
        }
        let Some(program) = args.first().cloned() else {
            eprintln!("usage: kwb-winrun PROGRAM ARGS...");
            return 2;
        };
        let Some(job) = join_new_job() else {
            // Without the job, what the program starts could outlive its turn: do not run it.
            eprintln!("kawaribanko: could not make a Job Object; not starting {}", program.to_string_lossy());
            return 127;
        };
        let mut child = match Command::new(&program).args(&args[1..]).spawn() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("kawaribanko: could not start {}: {e}", program.to_string_lossy());
                return 127;
            }
        };
        let code = match child.wait() {
            Ok(st) => st.code().unwrap_or(1),
            Err(_) => 1,
        };
        // The program is gone; what it started may not be. Wait until only this helper is left.
        while alive(job).is_some_and(|n| n > 1) {
            std::thread::sleep(Duration::from_millis(200));
        }
        code
    }
}
