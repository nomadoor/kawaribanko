//! kawaribanko: one GPU, taken in turns by the owner and their AI agents.

mod cli;
mod daemon;
mod estimate;
mod feed;
mod gpu;
mod http;
mod order;
mod procs;
mod setup;
mod shim;
mod store;

fn main() {
    // Launched through /proc/self/exe, the process would be called "exe" in ps and top.
    // SAFETY: PR_SET_NAME reads a NUL-terminated string of at most 16 bytes.
    unsafe {
        libc::prctl(
            libc::PR_SET_NAME,
            c"kwb".as_ptr() as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    };
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let code = match args.get(1).and_then(|a| a.to_str()) {
        Some("__shim") => shim::main(&args[2..]),
        Some("__unserve") => cli::unserve(&args[2..]),
        // Names of before the integrations moved out, still found in holders' release commands,
        // queued jobs and Claude Code settings: passed on to the integration.
        Some(old @ ("__comfy" | "__comfy-free" | "hook" | "line")) => {
            let (name, what) = match old {
                "__comfy" => ("comfy", "__run"),
                "__comfy-free" => ("comfy", "__free"),
                other => ("agents", other),
            };
            // A hook or a status line must not fail the agent when the integration is not there.
            let quiet = name == "agents" && cli::integration_path(name).is_none();
            if quiet {
                0
            } else {
                let words = [name.into(), what.into()].into_iter().chain(args[2..].iter().cloned()).collect();
                cli::external(words)
            }
        }
        _ => cli::main(args),
    };
    std::process::exit(code);
}
