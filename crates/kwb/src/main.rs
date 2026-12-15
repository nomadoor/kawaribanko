//! kawaribanko: one GPU, taken in turns by the owner and their AI agents.

mod cli;
mod comfy;
mod daemon;
mod estimate;
mod feed;
mod gpu;
mod hook;
mod http;
mod line;
mod order;
mod procs;
mod shim;
mod store;
mod ws;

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
        Some("__comfy") => comfy::main(&args[2..]),
        Some("__comfy-free") => comfy::free_main(&args[2..]),
        Some("__unserve") => cli::unserve(&args[2..]),
        Some("hook") => hook::main(),
        Some("line") => line::main(),
        _ => cli::main(args),
    };
    std::process::exit(code);
}
