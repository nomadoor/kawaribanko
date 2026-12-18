//! `kwb-comfy`: kawaribanko for ComfyUI. `kwb comfy ...` runs this program.
//!
//! It talks to the daemon only through kwb's public doors: `kwb run` queues the generation,
//! the daemon's `/holders` keeps the ComfyUI as a holder, and the progress lines in the job's
//! log give the time left. Everything about ComfyUI lives here, none of it in kwb.

mod comfy;
mod ws;

use kawaribanko_client::t;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

use clap::Parser;
use kawaribanko_client as client;
use serde_json::{json, Value};

#[derive(Parser)]
#[command(name = "kwb comfy", version, about = t!(
    "ComfyUIの生成を一本、順番を待ってから投げ、終わるまでを一つの作業にする",
    "Send one ComfyUI generation in its turn, as one job until it finishes"
))]
struct Args {
    #[arg(help = t!("ComfyUIの「Export (API)」で保存したワークフロー", "A workflow saved with ComfyUI's \"Export (API)\""))]
    workflow: String,
    #[arg(long, help = t!("ComfyUIのポート", "ComfyUI's port"))]
    port: u16,
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    #[arg(long, help = t!("何の作業か（既定は ComfyUI とワークフローの名前）", "What the job is (by default ComfyUI and the workflow's name)"))]
    label: Option<String>,
    #[arg(long, help = t!("見込みに使う作業の種類（既定は comfy:ワークフローの名前）", "The kind of job, for the estimate (by default comfy:WORKFLOW-NAME)"))]
    key: Option<String>,
    #[arg(long, help = t!("kwb run --eta と同じ", "As kwb run --eta"))]
    eta: Option<String>,
    #[arg(long)]
    after: Option<i64>,
    #[arg(long)]
    detach: bool,
    #[arg(long)]
    quiet: bool,
    #[arg(long)]
    wait_limit: Option<String>,
    #[arg(long)]
    submit_id: Option<String>,
    #[arg(long, help = t!(
        "kwb serve で起こしたComfyUIなら、その名前。そのサーバーは下ろさずに使い、居座りの登録もしない",
        "For a ComfyUI started with kwb serve, its name: it is used without being let go, and not registered as a holder"
    ))]
    uses: Option<String>,
}

fn main() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let code = match args.get(1).and_then(|a| a.to_str()) {
        Some("__run") => comfy::main(&args[2..]),
        Some("__free") => comfy::free_main(&args[2..]),
        Some("setup") => holders(true, std::env::args().any(|a| a == "--yes")),
        Some("doctor") => holders(false, false),
        _ => queue(Args::parse()),
    };
    std::process::exit(code);
}

/// This program, by its path: what the job and the holder's release command call back.
fn me() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(|s| s.trim_end_matches(" (deleted)").to_string()))
        .unwrap_or_else(|| "kwb-comfy".into())
}

fn post(path: &str, body: &Value) -> bool {
    client::call("POST", path, Some(body), Duration::from_secs(10)).is_ok_and(|(code, _)| code == 200)
}

/// Registers the ComfyUI as a holder, then hands the generation to `kwb run`.
fn queue(a: Args) -> i32 {
    let path = match std::fs::canonicalize(&a.workflow) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{}", t!("kawaribanko: {} を読めない: {e}", "kawaribanko: cannot read {}: {e}", a.workflow));
            return 1;
        }
    };
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let me = me();
    let kwb = client::kwb();
    // The daemon starts on the first kwb command; holders are registered with it up.
    let _ = Command::new(&kwb).args(["status", "--json"]).stdout(Stdio::null()).stderr(Stdio::null()).status();
    // This ComfyUI keeps its models after the job; other jobs have it let them go first.
    // One name for one server: localhost and 127.0.0.1 reach the same ComfyUI.
    let place = if matches!(a.host.as_str(), "localhost" | "::1" | "[::1]") { "127.0.0.1" } else { &a.host };
    let holder = format!("ComfyUI {place}:{}", a.port);
    let release = json!([&me, "__free", "--host", &a.host, "--port", a.port.to_string()]);
    // A ComfyUI of kwb serve is a holder already, let go by stopping it.
    let holder = match a.uses.filter(|u| !u.is_empty()) {
        Some(name) => {
            // When that name is a server of kwb serve (even one not up yet), this address
            // is that server now: an old registration of it goes. A name not known leaves it.
            let served = client::call("GET", "/servers", None, Duration::from_secs(10))
                .is_ok_and(|(code, v)| code == 200 && v.as_array().is_some_and(|n| n.contains(&json!(name))));
            if served {
                post("/holders", &json!({"name": holder, "release": null}));
            }
            name
        }
        None if post("/holders", &json!({"name": holder, "release": release})) => holder,
        None => {
            // An old daemon, or the name taken by a server of kwb serve: the generation
            // still goes, its models stay loaded.
            eprintln!(
                "{}",
                t!(
                    "kawaribanko: このComfyUIを居座りとして登録できなかった（窓口が古いか、同じ名前の kwb serve がある）",
                    "kawaribanko: could not register this ComfyUI as a holder (an old queue, or a kwb serve of the same name)"
                )
            );
            holder
        }
    };
    let label = a.label.unwrap_or_else(|| format!("ComfyUI {stem}"));
    let key = a.key.unwrap_or_else(|| format!("comfy:{stem}"));
    let mut run = Command::new(&kwb);
    // flag=value: a value that starts with - is still a value.
    run.args(["run".to_string(), format!("--label={label}"), format!("--key={key}"), format!("--uses={holder}")]);
    for (flag, value) in [
        ("--eta", a.eta),
        ("--after", a.after.map(|n| n.to_string())),
        ("--wait-limit", a.wait_limit),
        ("--submit-id", a.submit_id),
    ] {
        if let Some(v) = value {
            run.arg(format!("{flag}={v}"));
        }
    }
    if a.detach {
        run.arg("--detach");
    }
    if a.quiet {
        run.arg("--quiet");
    }
    run.args(["--", &me, "__run"]).arg(&path).args(["--host", &a.host, "--port", &a.port.to_string()]);
    let e = run.exec();
    eprintln!("{}", t!("kawaribanko: {} を起こせない: {e}", "kawaribanko: cannot start {}: {e}", kwb.display()));
    1
}

/// The ComfyUIs registered as holders whose release command is not this program's `__free`
/// (one of an older kwb, or of a kwb-comfy since moved): with `fix`, registered again.
fn holders(fix: bool, yes: bool) -> i32 {
    use kawaribanko_client::ask::report;
    let Ok((200, all)) = client::call("GET", "/holders", None, Duration::from_secs(5)) else {
        report(
            true,
            &t!("窓口が動いていないので、登録は見ない", "the queue is not running; registrations not checked"),
        );
        return 0;
    };
    let me = me();
    let served: Vec<Value> = client::call("GET", "/servers", None, Duration::from_secs(5))
        .ok()
        .and_then(|(_, v)| v.as_array().cloned())
        .unwrap_or_default();
    let mut ok = true;
    for (name, argv) in all.as_object().into_iter().flatten() {
        // A server of kwb serve is let go by stopping it; its name is its own.
        if served.contains(&json!(name)) {
            continue;
        }
        let Some(place) = name.strip_prefix("ComfyUI ") else { continue };
        let words: Vec<&str> = argv.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if words.first() == Some(&me.as_str()) && words.get(1) == Some(&"__free") {
            report(true, name);
            continue;
        }
        let Some((host, port)) = place.rsplit_once(':') else { continue };
        // Only kwb's own release commands of before; one written by hand stays as it is.
        let kwb_made = words.first().is_some_and(|w| w.ends_with("/kwb") || *w == "kwb" || w.ends_with("kwb-comfy"))
            && matches!(words.get(1), Some(&"__comfy-free") | Some(&"__free"));
        if !kwb_made {
            continue;
        }
        let q = t!("{name} の下ろし方をこの kwb-comfy にする？", "Let {name} go with this kwb-comfy?");
        if fix
            && kawaribanko_client::ask::confirm(&q, yes)
            && post("/holders", &json!({"name": name, "release": [&me, "__free", "--host", host, "--port", port]}))
        {
            report(true, &t!("{name} の下ろし方をこの kwb-comfy にした", "{name} is let go by this kwb-comfy now"));
        } else {
            ok = false;
            report(
                false,
                &t!(
                    "{name} の下ろし方が古い（{}）。kwb comfy setup で直す",
                    "{name} has an old release command ({}); kwb comfy setup fixes it",
                    words.join(" ")
                ),
            );
        }
    }
    i32::from(!ok)
}
