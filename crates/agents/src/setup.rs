//! `kwb agents setup` and `kwb agents doctor`: the hook (and for Claude Code the status line) in
//! each agent's own settings, for the agents found on this machine:
//! - Claude Code: `~/.claude/settings.json` (`CLAUDE_CONFIG_DIR`), the hook and the status line
//! - Codex: `~/.codex/hooks.json` (`CODEX_HOME`), the hook. Codex runs a new hook only once it is
//!   trusted in its `/hooks`
//! - Antigravity (agy): `~/.gemini/config/hooks.json`, the hook, under the name `kawaribanko`
//!
//! Entries that run kwb (this program, or the `kwb hook` / `kwb line` of before) are replaced;
//! anything else in those files is kept as it is.

use std::path::PathBuf;

use kawaribanko_client::ask::{confirm, report};
use kawaribanko_client::t;
use serde_json::{json, Map, Value};

fn claude_dir() -> Option<PathBuf> {
    match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|p| !p.is_empty()) {
        Some(p) => Some(PathBuf::from(p)),
        None => Some(kawaribanko_client::user_home().join(".claude")).filter(|p| p.is_dir()),
    }
}

fn codex_dir() -> Option<PathBuf> {
    match std::env::var_os("CODEX_HOME").filter(|p| !p.is_empty()) {
        Some(p) => Some(PathBuf::from(p)),
        None => Some(kawaribanko_client::user_home().join(".codex")).filter(|p| p.is_dir()),
    }
}

fn agy_dir() -> Option<PathBuf> {
    let gemini = kawaribanko_client::user_home().join(".gemini");
    (gemini.join("antigravity-cli").is_dir() || gemini.join("config").is_dir()).then(|| gemini.join("config"))
}

/// One agent's settings file, and what kwb puts in it.
struct Target {
    name: &'static str,
    path: PathBuf,
    /// The settings with ours in, and what that puts in.
    with_ours: fn(Value, &str) -> (Value, Vec<String>),
    /// Whether ours is in already, as far as setup should go.
    done: fn(&Value, &str) -> bool,
    /// Said after writing.
    after: Option<String>,
}

fn targets() -> Vec<Target> {
    let mut all = Vec::new();
    if let Some(dir) = claude_dir() {
        all.push(Target {
            name: "Claude Code",
            path: dir.join("settings.json"),
            with_ours,
            done: |v, me| {
                let (hook, line) = present(v, me);
                let other_line =
                    v.pointer("/statusLine/command").and_then(Value::as_str).is_some_and(|c| !ours(c, "line"));
                hook && (line || other_line)
            },
            after: None,
        });
    }
    if let Some(dir) = codex_dir() {
        all.push(Target {
            name: "Codex",
            path: dir.join("hooks.json"),
            with_ours: codex_with_ours,
            done: |v, me| has_hook(v.pointer("/hooks/PreToolUse"), me, "Bash"),
            after: Some(t!(
                "  Codex は新しいフックを、Codex の中で /hooks を開いて信頼するまで走らせない",
                "  Codex runs a new hook only once you trust it: open /hooks inside Codex"
            )),
        });
    }
    if let Some(dir) = agy_dir() {
        all.push(Target {
            name: "Antigravity",
            path: dir.join("hooks.json"),
            with_ours: agy_with_ours,
            done: |v, me| has_hook(v.pointer("/kawaribanko/PreToolUse"), me, "run_command"),
            after: None,
        });
    }
    all
}

fn me() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(|s| s.trim_end_matches(" (deleted)").to_string()))
        .unwrap_or_else(|| "kwb-agents".into())
}

/// A command that runs this program, and does nothing (never blocks) once it is gone.
fn command(me: &str, what: &str) -> String {
    // Single quotes: nothing in the path ($, `, \\) is read by the shell.
    let q = format!("'{}'", me.replace('\'', "'\\''"));
    format!("[ -x {q} ] && {q} {what} || true")
}

/// A command of ours: this program's, or kwb's own of before the split, as written by setup or
/// as the README showed them (`"$HOME/.cargo/bin/kwb" hook`, `kwb line`). Nothing else that
/// merely mentions kwb.
fn ours(cmd: &str, what: &str) -> bool {
    let mut c = cmd.trim();
    for tail in [" || true", " 2>/dev/null", " 2> /dev/null"] {
        c = c.strip_suffix(tail).unwrap_or(c).trim_end();
    }
    // `[ -x "P" ] && "P" what`: the guard setup writes.
    if let Some(rest) = c.strip_prefix("[ -x ") {
        match rest.split_once(" ] && ") {
            Some((_, call)) => c = call,
            None => return false,
        }
    }
    let Some(program) = c.strip_suffix(what).and_then(|p| p.strip_suffix(' ')) else { return false };
    let program = program.trim_matches(|c| c == '"' || c == '\'');
    if program.contains(|ch: char| ch.is_whitespace() || ";|&<>()`".contains(ch)) {
        return false;
    }
    let name = program.rsplit('/').next().unwrap_or(program);
    matches!(name, "kwb" | "kwb-agents" | "kwb-claude")
}

/// Whether these PreToolUse groups run this program's hook on the tool `tool`.
fn has_hook(groups: Option<&Value>, me: &str, tool: &str) -> bool {
    let hook = command(me, "hook");
    groups
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|g| {
            g.get("matcher")
                .and_then(Value::as_str)
                .is_some_and(|m| m.is_empty() || m.split('|').any(|m| m == tool || m == "*"))
        })
        .flat_map(|g| g.get("hooks").and_then(Value::as_array).into_iter().flatten())
        .any(|h| h.get("command").and_then(Value::as_str) == Some(hook.as_str()))
}

/// Ours out of every PreToolUse group, then one group for `tool` with ours in it.
fn put_hook(pre: &mut Value, me: &str, tool: &str) {
    if !pre.is_array() {
        *pre = json!([]);
    }
    let groups = pre.as_array_mut().expect("an array");
    for g in groups.iter_mut() {
        if let Some(list) = g.get_mut("hooks").and_then(Value::as_array_mut) {
            list.retain(|h| !h.get("command").and_then(Value::as_str).is_some_and(|c| ours(c, "hook")));
        }
    }
    groups.retain(|g| g.get("hooks").and_then(Value::as_array).is_none_or(|l| !l.is_empty()));
    groups
        .push(json!({"matcher": tool, "hooks": [{"type": "command", "command": command(me, "hook"), "timeout": 10}]}));
}

/// The hooks object of a settings value, made an object if it was not.
fn hooks_of(settings: &mut Value) -> &mut Map<String, Value> {
    if !settings.is_object() {
        *settings = json!({});
    }
    let hooks = settings.as_object_mut().expect("an object").entry("hooks").or_insert_with(|| json!({}));
    if !hooks.is_object() {
        *hooks = json!({});
    }
    hooks.as_object_mut().expect("an object")
}

/// Codex's hooks.json, in the same form as Claude Code's hooks.
fn codex_with_ours(mut settings: Value, me: &str) -> (Value, Vec<String>) {
    put_hook(hooks_of(&mut settings).entry("PreToolUse").or_insert_with(|| json!([])), me, "Bash");
    (settings, vec![t!("フック（PreToolUse、Bash）", "the hook (PreToolUse, Bash)")])
}

/// Antigravity's hooks.json: named hooks; ours is `kawaribanko`.
fn agy_with_ours(mut settings: Value, me: &str) -> (Value, Vec<String>) {
    if !settings.is_object() {
        settings = json!({});
    }
    let ours_entry = json!({"PreToolUse": [{"matcher": "run_command",
        "hooks": [{"type": "command", "command": command(me, "hook"), "timeout": 10}]}]});
    settings.as_object_mut().expect("an object").insert("kawaribanko".into(), ours_entry);
    (settings, vec![t!("フック（PreToolUse、run_command）", "the hook (PreToolUse, run_command)")])
}

/// Whether the settings run this program's hook on Bash, and its status line.
fn present(settings: &Value, me: &str) -> (bool, bool) {
    let has_hook = has_hook(settings.pointer("/hooks/PreToolUse"), me, "Bash");
    let has_line =
        settings.pointer("/statusLine/command").and_then(Value::as_str) == Some(command(me, "line").as_str());
    (has_hook, has_line)
}

/// The settings with our hook and status line in place. The second value says what changed.
pub fn with_ours(mut settings: Value, me: &str) -> (Value, Vec<String>) {
    let mut said = Vec::new();
    put_hook(hooks_of(&mut settings).entry("PreToolUse").or_insert_with(|| json!([])), me, "Bash");
    let root = settings.as_object_mut().expect("an object");
    said.push(t!("フック（PreToolUse、Bash）", "the hook (PreToolUse, Bash)"));
    let line = json!({"type": "command", "command": command(me, "line"), "refreshInterval": 5});
    match root.get("statusLine").and_then(|s| s.get("command")).and_then(Value::as_str) {
        Some(c) if !ours(c, "line") => said.push(t!(
            "ステータスラインは、別のものが入っているので触らない（{c}）",
            "the status line is left alone: another one is set ({c})"
        )),
        // Ours of before: only the command changes; padding and the like stay.
        Some(_) => {
            if let Some(old) = root.get_mut("statusLine").and_then(Value::as_object_mut) {
                old.insert("command".into(), json!(command(me, "line")));
            }
            said.push(t!("ステータスライン", "the status line"));
        }
        None => {
            root.insert("statusLine".into(), line);
            said.push(t!("ステータスライン", "the status line"));
        }
    }
    (settings, said)
}

pub fn setup(yes: bool) -> i32 {
    let all = targets();
    if all.is_empty() {
        report(
            true,
            &t!(
                "対応するエージェントが見つからない（Claude Code、Codex、Antigravity）",
                "no agent found (Claude Code, Codex, Antigravity)"
            ),
        );
        return 0;
    }
    let me = me();
    let mut code = 0;
    for target in all {
        code |= setup_one(&target, &me, yes);
    }
    code
}

fn setup_one(target: &Target, me: &str, yes: bool) -> i32 {
    let (name, path) = (target.name, &target.path);
    let old: Value = match std::fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => Value::Object(Map::new()),
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            // Only a file whose shape it knows: one it would have to rebuild is left to the user.
            Ok(v) if !well_formed(&v) => {
                report(
                    false,
                    &t!(
                        "{} の形が思っているものと違う（中身が object でない、または hooks が object でない）。手で入れる",
                        "{} is not in the shape expected (not an object, or hooks not an object); add it by hand",
                        path.display()
                    ),
                );
                return 1;
            }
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
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Object(Map::new()),
        Err(e) => {
            report(false, &t!("{} が読めない（{e}）", "cannot read {} ({e})", path.display()));
            return 1;
        }
    };
    let read_at_first = std::fs::read(path).ok();
    let (new, said) = (target.with_ours)(old.clone(), me);
    if new == old || (target.done)(&old, me) {
        report(true, &t!("{name} にはもう入っている", "{name} is set up already"));
        return 0;
    }
    let q = t!("{name} の {} に入れる？: {}", "Add to {name}'s {}?: {}", path.display(), said.join(", "));
    if !confirm(&q, yes) {
        report(true, &t!("{name} には入れなかった", "{name} was left as it is"));
        return 0;
    }
    // Changed by someone else while the question was open: what was made from the old one
    // would lose that change.
    if std::fs::read(path).ok() != read_at_first {
        report(false, &t!("{} が途中で変わった。もう一度", "{} changed meanwhile; run again", path.display()));
        return 1;
    }
    if path.exists() {
        let _ = std::fs::copy(path, path.with_extension("json.bak"));
    }
    // Written beside and renamed over: a half-written settings file is never left.
    let tmp = path.with_extension("json.kwb-tmp");
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&tmp, serde_json::to_string_pretty(&new).unwrap_or_default() + "\n"))
        .and_then(|()| std::fs::rename(&tmp, path));
    match written {
        Ok(()) => {
            report(
                true,
                &t!("{} に入れた（前のものは .json.bak）", "written to {} (the old one is .json.bak)", path.display()),
            );
            if let Some(after) = &target.after {
                println!("{after}");
            }
            0
        }
        Err(e) => {
            report(false, &format!("{}: {e}", path.display()));
            1
        }
    }
}

/// An object whose `hooks`, if there, is an object too.
fn well_formed(v: &Value) -> bool {
    v.as_object().is_some_and(|o| o.get("hooks").is_none_or(Value::is_object))
}

fn read(path: &std::path::Path) -> Value {
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null)
}

pub fn doctor() -> i32 {
    let me = me();
    let mut bad = false;
    let all = targets();
    if all.is_empty() {
        report(true, &t!("対応するエージェントが見つからない", "no agent found"));
    }
    for target in &all {
        let settings = read(&target.path);
        if target.name != "Claude Code" {
            let ok = (target.done)(&settings, &me);
            report(ok, &t!("{} のフック（{}）", "{}'s hook ({})", target.name, target.path.display()));
            if ok {
                if let Some(after) = &target.after {
                    println!("{after}");
                }
            }
            bad |= !ok;
            continue;
        }
        let (hook_ok, line_ok) = present(&settings, &me);
        report(hook_ok, &t!("Claude Code のフック（{}）", "Claude Code's hook ({})", target.path.display()));
        let line = settings.pointer("/statusLine/command").and_then(Value::as_str);
        let line_words = match line {
            _ if line_ok => t!("Claude Code のステータスライン", "Claude Code's status line"),
            Some(c) if ours(c, "line") => t!("ステータスラインが古い形", "the status line is in an old form"),
            Some(_) => t!("ステータスラインは別のもの（それでよい）", "another status line is set (fine)"),
            None => t!("ステータスラインはない（なくても動く）", "no status line (optional)"),
        };
        let line_old = !line_ok && line.is_some_and(|c| ours(c, "line"));
        report(!line_old, &line_words);
        bad |= !hook_ok || line_old;
    }
    if bad {
        println!("{}", t!("  kwb agents setup で入れる", "  kwb agents setup puts them in"));
    }
    let (_, broken) = crate::hook::Rules::load();
    let rules_ok = broken.is_none();
    report(
        rules_ok,
        &match broken {
            Some(why) => t!("フックの決まり: {why}", "hook rules: {why}"),
            None => t!("フックの決まり: {}", "hook rules: {}", crate::hook::Rules::path().display()),
        },
    );
    i32::from(bad || !rules_ok)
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
        let (new, _) = with_ours(old, "/b/kwb-agents");
        assert_eq!(new["model"], "x");
        assert_eq!(new["hooks"]["Stop"][0]["hooks"][0]["command"], "python3 a.py");
        let pre = new["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 2);
        assert_eq!(pre[0]["matcher"], "Write");
        assert_eq!(pre[1]["hooks"][0]["command"], "[ -x '/b/kwb-agents' ] && '/b/kwb-agents' hook || true");
        assert_eq!(new["statusLine"]["command"], "[ -x '/b/kwb-agents' ] && '/b/kwb-agents' line || true");
        // Once in, again changes nothing.
        assert_eq!(with_ours(new.clone(), "/b/kwb-agents").0, new);
        assert_eq!(present(&new, "/b/kwb-agents"), (true, true));
    }

    #[test]
    fn only_our_own_commands_count_as_ours() {
        assert!(ours("[ -x \"$HOME/.cargo/bin/kwb\" ] && \"$HOME/.cargo/bin/kwb\" hook || true", "hook"));
        assert!(ours("kwb line", "line"));
        assert!(ours("[ -x '/b/kwb-agents' ] && '/b/kwb-agents' line || true", "line"));
        assert!(!ours("my-status.sh; kwb status | head -1; echo line", "line"));
        assert!(!ours("git hook-runner kwb", "hook"));
        assert!(!ours("my.sh; /usr/bin/kwb line", "line"));
        assert!(ours("kwb hook 2>/dev/null || true", "hook"));
        assert!(ours("\"$HOME/.cargo/bin/kwb\" line", "line"));
    }

    #[test]
    fn codex_and_agy_get_the_hook_in_their_own_form() {
        let codex = json!({"hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [{"command": "guard.sh"}]}]}});
        let (new, _) = codex_with_ours(codex, "/b/kwb-agents");
        assert_eq!(new["hooks"]["PreToolUse"][0]["hooks"][0]["command"], "guard.sh");
        assert!(has_hook(new.pointer("/hooks/PreToolUse"), "/b/kwb-agents", "Bash"));
        assert_eq!(codex_with_ours(new.clone(), "/b/kwb-agents").0, new);
        let agy = json!({"lint": {"PostToolUse": []}});
        let (new, _) = agy_with_ours(agy, "/b/kwb-agents");
        assert!(new.get("lint").is_some());
        assert_eq!(new["kawaribanko"]["PreToolUse"][0]["matcher"], "run_command");
        assert!(has_hook(new.pointer("/kawaribanko/PreToolUse"), "/b/kwb-agents", "run_command"));
    }

    #[test]
    fn a_path_with_shell_characters_is_quoted_as_it_is() {
        assert_eq!(
            command("/a/$x/it's/kwb-agents", "hook"),
            "[ -x '/a/$x/it'\\''s/kwb-agents' ] && '/a/$x/it'\\''s/kwb-agents' hook || true"
        );
        assert!(ours(&command("/b/kwb-agents", "hook"), "hook"));
    }

    #[test]
    fn our_old_status_line_keeps_its_other_keys() {
        let old = json!({"statusLine": {"type": "command", "command": "kwb line", "padding": 0}});
        let (new, _) = with_ours(old, "/b/kwb-agents");
        assert_eq!(new["statusLine"]["padding"], 0);
        assert_eq!(new["statusLine"]["command"], "[ -x '/b/kwb-agents' ] && '/b/kwb-agents' line || true");
    }

    #[test]
    fn another_status_line_is_left_alone() {
        let old = json!({"statusLine": {"type": "command", "command": "my-line.sh"}});
        let (new, said) = with_ours(old, "/b/kwb-agents");
        assert_eq!(new["statusLine"]["command"], "my-line.sh");
        assert!(said.iter().any(|s| s.contains("my-line.sh")));
    }
}
