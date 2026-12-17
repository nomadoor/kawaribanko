//! `kwb-claude`: kawaribanko for Claude Code. `kwb claude ...` runs this program.
//!
//!   kwb claude hook    the PreToolUse hook: refuses GPU work started outside the queue
//!   kwb claude line    the status line: the queue in one line
//!   kwb claude rules   the rules the hook goes by, and what is wrong with your file
//!   kwb claude setup   puts the hook and the status line in Claude Code's settings.json
//!   kwb claude doctor  checks they are there
//!
//! It reaches the daemon only through its public door (`GET /status`).

mod hook;
mod line;
mod setup;

use kawaribanko_client::t;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let code = match args.get(1).map(String::as_str) {
        Some("hook") => hook::main(),
        Some("line") => line::main(),
        Some("rules") => rules(),
        Some("setup") => setup::setup(args.iter().any(|a| a == "--yes")),
        Some("doctor") => setup::doctor(),
        Some("-V" | "--version") => {
            println!("kwb-claude {}", env!("CARGO_PKG_VERSION"));
            0
        }
        _ => {
            eprintln!("usage: kwb claude hook | line | rules | setup [--yes] | doctor");
            2
        }
    };
    std::process::exit(code);
}

fn rules() -> i32 {
    let (rules, broken) = hook::Rules::load();
    println!("# {}", hook::Rules::path().display());
    if let Some(why) = &broken {
        println!(
            "{}",
            t!(
                "# 読めなかったので、付属の決まりだけを使っている: {why}",
                "# unreadable, so only the rules that come with it apply: {why}"
            )
        );
    }
    for r in &rules.0 {
        println!("{}\t{}", r.words(), r.programs.join(" "));
    }
    i32::from(broken.is_some())
}
