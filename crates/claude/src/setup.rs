//! `kwb claude setup` and `kwb claude doctor`: the hook and the status line in Claude Code's
//! settings.json. Entries that run kwb (this program, or the `kwb hook` / `kwb line` of before)
//! are replaced; anything else in the file is kept as it is.

use std::path::PathBuf;

use kawaribanko_client::ask::{confirm, report};
use kawaribanko_client::t;
use serde_json::{json, Map, Value};

fn settings_path() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| kawaribanko_client::user_home().join(".claude"))
        .join("settings.json")
}

fn me() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(|s| s.trim_end_matches(" (deleted)").to_string()))
        .unwrap_or_else(|| "kwb-claude".into())
}

/// A command that runs this program, and does nothing (never blocks) once it is gone.
fn command(me: &str, what: &str) -> String {
    let q = format!("\"{}\"", me.replace('"', "\\\""));
    format!("[ -x {q} ] && {q} {what} || true")
}

/// A command of ours: this program's, or kwb's own of before the split.
fn ours(cmd: &str, what: &str) -> bool {
    (cmd.contains("kwb-claude") || cmd.contains("/kwb\"") || cmd.contains("kwb ") || cmd.contains("/kwb "))
        && cmd.contains(&format!(" {what}"))
}

/// The settings with our hook and status line in place. The second value says what changed.
pub fn with_ours(mut settings: Value, me: &str) -> (Value, Vec<String>) {
    let mut said = Vec::new();
    if !settings.is_object() {
        settings = json!({});
    }
    let root = settings.as_object_mut().expect("an object");
    let hook = json!({"type": "command", "command": command(me, "hook"), "timeout": 10});
    let hooks = root.entry("hooks").or_insert_with(|| json!({}));
    if !hooks.is_object() {
        *hooks = json!({});
    }
    let pre = hooks.as_object_mut().expect("an object").entry("PreToolUse").or_insert_with(|| json!([]));
    if !pre.is_array() {
        *pre = json!([]);
    }
    let groups = pre.as_array_mut().expect("an array");
    // Ours out of every group; then one in a Bash group.
    for g in groups.iter_mut() {
        if let Some(list) = g.get_mut("hooks").and_then(Value::as_array_mut) {
            list.retain(|h| !h.get("command").and_then(Value::as_str).is_some_and(|c| ours(c, "hook")));
        }
    }
    groups.retain(|g| g.get("hooks").and_then(Value::as_array).is_none_or(|l| !l.is_empty()));
    groups.push(json!({"matcher": "Bash", "hooks": [hook]}));
    said.push(t!("フック（PreToolUse、Bash）", "the hook (PreToolUse, Bash)"));
    let line = json!({"type": "command", "command": command(me, "line"), "refreshInterval": 5});
    match root.get("statusLine").and_then(|s| s.get("command")).and_then(Value::as_str) {
        Some(c) if !ours(c, "line") => said.push(t!(
            "ステータスラインは、別のものが入っているので触らない（{c}）",
            "the status line is left alone: another one is set ({c})"
        )),
        _ => {
            root.insert("statusLine".into(), line);
            said.push(t!("ステータスライン", "the status line"));
        }
    }
    (settings, said)
}

pub fn setup(yes: bool) -> i32 {
    let path = settings_path();
    let old: Value = match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => {
                report(
                    false,
                    &t!(
                        "{} が読めない（{e}）。直してからもう一度",
                        "cannot read {} ({e}); fix it and run again",
                        path.display()
                    ),
                );
                return 1;
            }
        },
        Err(_) => Value::Object(Map::new()),
    };
    let (new, said) = with_ours(old.clone(), &me());
    if new == old {
        report(true, &t!("Claude Code の設定はもう入っている", "Claude Code is set up already"));
        return 0;
    }
    let q = t!("Claude Code の {} に入れる？: {}", "Add to Claude Code's {}?: {}", path.display(), said.join(", "));
    if !confirm(&q, yes) {
        report(true, &t!("Claude Code の設定は入れなかった", "Claude Code was left as it is"));
        return 0;
    }
    if path.exists() {
        let _ = std::fs::copy(&path, path.with_extension("json.bak"));
    }
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&path, serde_json::to_string_pretty(&new).unwrap_or_default() + "\n"));
    match written {
        Ok(()) => {
            report(
                true,
                &t!(
                    "{} に入れた（前のものは settings.json.bak）",
                    "written to {} (the old one is settings.json.bak)",
                    path.display()
                ),
            );
            0
        }
        Err(e) => {
            report(false, &format!("{}: {e}", path.display()));
            1
        }
    }
}

pub fn doctor() -> i32 {
    let path = settings_path();
    let settings: Value =
        std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    let mine = me();
    let (new, _) = with_ours(settings.clone(), &mine);
    let hook_ok = new.get("hooks") == settings.get("hooks");
    let line_ok = new.get("statusLine") == settings.get("statusLine");
    report(hook_ok, &t!("フック（{}）", "the hook ({})", path.display()));
    report(
        true,
        &if line_ok {
            t!("ステータスライン", "the status line")
        } else {
            t!("ステータスラインはない（なくても動く）", "no status line (optional)")
        },
    );
    if !hook_ok {
        println!("{}", t!("  kwb claude setup で入れる", "  kwb claude setup adds it"));
    }
    let (_, broken) = crate::hook::Rules::load();
    let rules_ok = broken.is_none();
    report(
        broken.is_none(),
        &match broken {
            Some(why) => t!("フックの決まり: {why}", "hook rules: {why}"),
            None => t!("フックの決まり: {}", "hook rules: {}", crate::hook::Rules::path().display()),
        },
    );
    i32::from(!hook_ok || !rules_ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_old_kwb_entries_are_replaced_and_the_rest_kept() {
        let old = json!({
            "model": "x",
            "hooks": {
                "Stop": [{"hooks": [{"type": "command", "command": "python3 a.py"}]}],
                "PreToolUse": [
                    {"matcher": "Bash", "hooks": [{"type": "command", "command": "[ -x \"$HOME/.cargo/bin/kwb\" ] && \"$HOME/.cargo/bin/kwb\" hook || true"}]},
                    {"matcher": "Write", "hooks": [{"type": "command", "command": "fmt.sh"}]}
                ]
            },
            "statusLine": {"type": "command", "command": "[ -x \"$HOME/.cargo/bin/kwb\" ] && \"$HOME/.cargo/bin/kwb\" line || true"}
        });
        let (new, _) = with_ours(old, "/b/kwb-claude");
        assert_eq!(new["model"], "x");
        assert_eq!(new["hooks"]["Stop"][0]["hooks"][0]["command"], "python3 a.py");
        let pre = new["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 2);
        assert_eq!(pre[0]["matcher"], "Write");
        assert_eq!(pre[1]["hooks"][0]["command"], "[ -x \"/b/kwb-claude\" ] && \"/b/kwb-claude\" hook || true");
        assert_eq!(new["statusLine"]["command"], "[ -x \"/b/kwb-claude\" ] && \"/b/kwb-claude\" line || true");
        // Once in, again changes nothing.
        assert_eq!(with_ours(new.clone(), "/b/kwb-claude").0, new);
    }

    #[test]
    fn another_status_line_is_left_alone() {
        let old = json!({"statusLine": {"type": "command", "command": "my-line.sh"}});
        let (new, said) = with_ours(old, "/b/kwb-claude");
        assert_eq!(new["statusLine"]["command"], "my-line.sh");
        assert!(said.iter().any(|s| s.contains("my-line.sh")));
    }
}
