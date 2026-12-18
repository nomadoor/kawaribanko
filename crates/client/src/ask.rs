//! Questions for setup: asked on a terminal, answered by the default elsewhere or with --yes.

use std::io::{BufRead, IsTerminal, Write};

/// Whether to go ahead. `yes` (from --yes) answers yes; without a terminal the answer is no.
pub fn confirm(question: &str, yes: bool) -> bool {
    if yes {
        return true;
    }
    if !std::io::stdin().is_terminal() {
        return false;
    }
    print!("{question} [y/N] ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    matches!(line.trim(), "y" | "Y" | "yes" | "Yes" | "はい")
}

/// One of `choices`, `default` when nothing (or nothing known) is typed, or without a terminal.
pub fn choose(question: &str, choices: &[&str], default: &str, yes: bool) -> String {
    if yes || !std::io::stdin().is_terminal() {
        return default.into();
    }
    print!("{question} [{}] ({default}) ", choices.join("/"));
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    let typed = line.trim().to_ascii_lowercase();
    if choices.contains(&typed.as_str()) {
        typed
    } else {
        default.into()
    }
}

/// A line of a check: a mark, then what was found.
pub fn report(ok: bool, what: &str) {
    println!("{} {what}", if ok { "✓" } else { "✗" });
}
