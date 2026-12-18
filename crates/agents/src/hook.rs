//! `kwb agents hook`: a PreToolUse hook for the shell tool of AI coding agents.
//!
//! It reads two shapes of hook input on stdin:
//! - Claude Code and Codex: `tool_name` `Bash`, the command in `tool_input.command`;
//!   it answers with `hookSpecificOutput.permissionDecision` `deny`
//! - Antigravity (agy): `toolCall.name` `run_command`, the command in `toolCall.args.CommandLine`;
//!   it answers with `decision` `deny` (and `{}` to let it pass, as agy wants JSON back)
//!
//! When the command would start GPU work outside the queue (not through `kwb run` or `kwb comfy`),
//! it refuses and says how to send it through. Everything else, and every case it cannot read,
//! passes: the hook must never be the thing that stops an agent's work. It also passes everything
//! while no queue is running (no daemon answering), so a stopped queue gets in nobody's way.

use kawaribanko_client::t;
use std::io::Read;

use serde::Deserialize;
use serde_json::{json, Value};

/// Which agent sent the input, by its shape.
#[derive(Debug, PartialEq)]
enum Agent {
    /// Claude Code, Codex
    ClaudeLike,
    /// Antigravity
    Agy,
}

/// The agent and the shell command it is about to run, if the input is a shell call.
fn shell_call(input: &Value) -> Option<(Agent, &str)> {
    if input.get("tool_name").and_then(Value::as_str) == Some("Bash") {
        return Some((Agent::ClaudeLike, input.pointer("/tool_input/command")?.as_str()?));
    }
    if input.pointer("/toolCall/name").and_then(Value::as_str) == Some("run_command") {
        return Some((Agent::Agy, input.pointer("/toolCall/args/CommandLine")?.as_str()?));
    }
    None
}

/// The answer that refuses the call, in the agent's own shape.
fn deny(agent: &Agent, why: &str) -> Value {
    match agent {
        Agent::ClaudeLike => json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": why,
            }
        }),
        Agent::Agy => json!({"decision": "deny", "reason": why}),
    }
}

pub fn main() -> i32 {
    let mut raw = String::new();
    if std::io::stdin().read_to_string(&mut raw).is_err() {
        return 0;
    }
    let Ok(input) = serde_json::from_str::<Value>(&raw) else { return 0 };
    let Some((agent, command)) = shell_call(&input) else {
        // agy reads stdout as JSON even to let a call pass.
        if input.get("toolCall").is_some() {
            println!("{{}}");
        }
        return 0;
    };
    let refused = gpu_work(command).filter(|_| window_open());
    match (refused, &agent) {
        (Some(what), _) => println!("{}", deny(&agent, &reason(&what))),
        (None, Agent::Agy) => println!("{{}}"),
        (None, Agent::ClaudeLike) => {}
    }
    0
}

/// A daemon that answers, not only a socket that takes the connection.
fn window_open() -> bool {
    kawaribanko_client::call("GET", "/status", None, std::time::Duration::from_secs(2))
        .is_ok_and(|(code, _)| code == 200)
}

fn reason(what: &str) -> String {
    // Inside WSL, Windows programs (blender.exe) take Windows paths.
    let wsl = std::path::Path::new("/dev/dxg").exists() || std::env::var_os("WSL_DISTRO_NAME").is_some();
    let paths = match (wsl, kawaribanko_client::ja()) {
        (false, _) => "",
        (true, true) => "Windowsのプログラムに渡すパスは `wslpath -w` で直してください。",
        (true, false) => "Paths given to Windows programs need `wslpath -w`. ",
    };
    t!(
        "{what} はGPUを使う作業です。GPUは順番待ちの窓口を通して使ってください: \
         `kwb run --label '何の作業か' -- <いまのコマンド>`（ComfyUIへの生成は `kwb comfy WORKFLOW.json --port N`）。\
         {paths}順番を待たずに走らせたいときは、持ち主に聞いてください",
        "{what} uses the GPU. Send it through the GPU queue: \
         `kwb run --label 'what it is' -- <this command>` (a ComfyUI generation: `kwb comfy WORKFLOW.json --port N`). \
         {paths}To run it without waiting, ask the owner"
    )
}

/// What kind of GPU work the command starts outside the window, if any, by the rules in force.
pub fn gpu_work(command: &str) -> Option<String> {
    let rules = Rules::load().0;
    segments(command).into_iter().find_map(|words| judge(&words, &rules))
}

/// Split a shell line into simple commands, each a list of words with quotes taken off.
/// Rough on purpose: it only has to find the program and its arguments.
fn segments(command: &str) -> Vec<Vec<String>> {
    let mut all = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut has_word = false;
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();
    // Heredoc ends still to skip, in order, once the current line is over.
    let mut heredocs: Vec<String> = Vec::new();
    let end_word = |words: &mut Vec<String>, word: &mut String, has_word: &mut bool| {
        if *has_word {
            words.push(std::mem::take(word));
            *has_word = false;
        }
    };
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if c == '\\' && q == '"' {
                if let Some(n) = chars.next() {
                    word.push(n);
                }
            } else {
                word.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                has_word = true;
            }
            '\\' => {
                if let Some(n) = chars.next() {
                    if n != '\n' {
                        word.push(n);
                        has_word = true;
                    }
                }
            }
            '#' if !has_word => {
                // A comment, to the end of the line.
                while chars.peek().is_some_and(|&n| n != '\n') {
                    chars.next();
                }
            }
            '<' if chars.peek() == Some(&'<') => {
                chars.next();
                if chars.peek() == Some(&'<') {
                    chars.next(); // <<< a here-string: its word is data
                    continue;
                }
                if chars.peek() == Some(&'-') {
                    chars.next();
                }
                end_word(&mut words, &mut word, &mut has_word);
                while chars.peek().is_some_and(|c| *c == ' ' || *c == '\t') {
                    chars.next();
                }
                let mut end = String::new();
                while let Some(&n) = chars.peek() {
                    if n.is_whitespace() || ";&|<>()".contains(n) {
                        break;
                    }
                    chars.next();
                    if n != '\'' && n != '"' && n != '\\' {
                        end.push(n);
                    }
                }
                if !end.is_empty() {
                    heredocs.push(end);
                }
            }
            '\n' if !heredocs.is_empty() => {
                end_word(&mut words, &mut word, &mut has_word);
                if !words.is_empty() {
                    all.push(std::mem::take(&mut words));
                }
                // The bodies are data: skip each up to its end line.
                let rest: String = chars.by_ref().collect();
                let mut lines = rest.split('\n');
                for end in heredocs.drain(..) {
                    for line in lines.by_ref() {
                        if line.trim_start_matches('\t') == end {
                            break;
                        }
                    }
                }
                let after: Vec<&str> = lines.collect();
                all.extend(segments(&after.join("\n")));
                return all;
            }
            ';' | '&' | '|' | '\n' | '(' | ')' | '`' => {
                end_word(&mut words, &mut word, &mut has_word);
                if !words.is_empty() {
                    all.push(std::mem::take(&mut words));
                }
            }
            '$' if chars.peek() == Some(&'(') => {
                chars.next();
                end_word(&mut words, &mut word, &mut has_word);
                if !words.is_empty() {
                    all.push(std::mem::take(&mut words));
                }
            }
            c if c.is_whitespace() => end_word(&mut words, &mut word, &mut has_word),
            c => {
                word.push(c);
                has_word = true;
            }
        }
    }
    end_word(&mut words, &mut word, &mut has_word);
    if !words.is_empty() {
        all.push(words);
    }
    all
}

fn base(word: &str) -> String {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word).to_ascii_lowercase();
    name.strip_suffix(".exe").map(str::to_string).unwrap_or(name)
}

/// Words that run the next word as the program.
const PREFIXES: &[&str] = &["sudo", "nohup", "time", "exec", "env", "nice", "stdbuf", "setsid", "timeout", "command"];

/// Tools that run a program in a project's environment: `uv run python train.py`.
const RUNNERS: &[&str] = &["uv", "poetry", "pipenv", "conda", "pixi"];

/// The rules that come with kwb-agents.
pub const DEFAULT_RULES: &str = include_str!("../rules.toml");

/// One kind of GPU work, told by its program and arguments. Every condition given must hold;
/// `flags` and `contains` hold when any one of them does.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// What the refusal calls it ("Blender rendering").
    pub what: String,
    /// The same in Japanese, said instead when people are spoken to in Japanese.
    pub what_ja: Option<String>,
    /// Program names, without folder or `.exe`. `python` stands for python3, python3.11, py.
    pub programs: Vec<String>,
    /// Any of these arguments, exactly (before a `--`).
    #[serde(default)]
    pub flags: Vec<String>,
    /// Any argument containing any of these.
    #[serde(default)]
    pub contains: Vec<String>,
    /// The first argument (`accelerate launch`).
    pub first: Option<String>,
    /// For python: the script's file name (`train*.py`). `*` matches anything.
    #[serde(default)]
    pub scripts: Vec<String>,
    /// For python: the module of `-m`: the whole name when the pattern has a dot
    /// (`torch.distributed.run`), else its last part (`train*`).
    #[serde(default)]
    pub modules: Vec<String>,
    /// For HTTP clients (curl, wget, http, xh): a POST to a URL whose path ends so (`/prompt`).
    #[serde(default)]
    pub posts_to: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleFile {
    /// Leave out the rules that come with kwb-agents.
    #[serde(default)]
    replace_defaults: bool,
    #[serde(default, rename = "rule")]
    rules: Vec<Rule>,
}

pub struct Rules(pub Vec<Rule>);

impl Rules {
    /// The owner's file: `KAWARIBANKO_HOOK_RULES`, or `hook.toml` in the config folder.
    pub fn path() -> std::path::PathBuf {
        if let Some(p) = std::env::var_os("KAWARIBANKO_HOOK_RULES").filter(|p| !p.is_empty()) {
            return p.into();
        }
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|p| !p.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| kawaribanko_client::user_home().join(".config"));
        config.join("kawaribanko/hook.toml")
    }

    /// The rules in force, and what went wrong with the owner's file. A broken file never
    /// blocks anyone: the rules that come with kwb-agents stay, and `kwb agents rules` says why.
    pub fn load() -> (Rules, Option<String>) {
        let defaults = parse(DEFAULT_RULES).expect("the default rules parse");
        let path = Self::path();
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Rules(defaults.rules), None),
            Err(e) => return (Rules(defaults.rules), Some(format!("{}: {e}", path.display()))),
        };
        match parse(&text) {
            Ok(own) if own.replace_defaults => (Rules(own.rules), None),
            Ok(own) => (Rules(defaults.rules.into_iter().chain(own.rules).collect()), None),
            Err(e) => (Rules(defaults.rules), Some(format!("{}: {e}", path.display()))),
        }
    }
}

fn parse(text: &str) -> Result<RuleFile, String> {
    toml::from_str(text).map_err(|e| e.to_string())
}

impl Rule {
    pub fn words(&self) -> String {
        match &self.what_ja {
            Some(ja) if kawaribanko_client::ja() => ja.clone(),
            _ => self.what.clone(),
        }
    }
}

/// `*` matches any run of characters; everything else matches itself, case ignored.
fn glob(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.to_ascii_lowercase(), text.to_ascii_lowercase());
    let parts: Vec<&str> = p.split('*').collect();
    let [first, middle @ .., last] = parts.as_slice() else { return p == t };
    if !t.starts_with(first) || t.len() < first.len() + last.len() || !t.ends_with(last) {
        return false;
    }
    let mut rest = &t[first.len()..t.len() - last.len()];
    for m in middle {
        match rest.find(m) {
            Some(i) => rest = &rest[i + m.len()..],
            None => return false,
        }
    }
    true
}

fn judge(words: &[String], rules: &Rules) -> Option<String> {
    let mut i = 0;
    while i < words.len() {
        let w = &words[i];
        let b = base(w);
        if w.contains('=') && !w.starts_with('-') {
            i += 1; // VAR=value before the program
            continue;
        }
        if PREFIXES.contains(&b.as_str()) {
            if b == "command" && words.get(i + 1).is_some_and(|a| a == "-v" || a == "-V") {
                return None; // only asks where the program is
            }
            i += 1;
            // Their own options and arguments (timeout 10, nice -n 5) until the program.
            while i < words.len()
                && (words[i].starts_with('-') || words[i].contains('=') || words[i].parse::<f64>().is_ok())
            {
                i += 1;
            }
            continue;
        }
        break;
    }
    let program = words.get(i)?;
    let args = &words[i + 1..];
    let mut name = base(program);
    // What follows `--` belongs to the program's own script (blender ... -- --help).
    let own = &args[..args.iter().position(|a| a == "--").unwrap_or(args.len())];
    let has = |flags: &[&str]| own.iter().any(|a| flags.contains(&a.as_str()));
    let http = matches!(name.as_str(), "curl" | "wget" | "http" | "xh");
    if name != "kwb" && has(&["-h", "--help", "--version", "-V"]) && !http {
        return None;
    }
    // Through the window already: whatever follows is kwb's to run.
    if name == "kwb" || name.starts_with("kwb-") {
        return None;
    }
    if RUNNERS.contains(&name.as_str()) && args.first().map(String::as_str) == Some("run") {
        // Their own options come before the program; the program keeps all of its own.
        let from = args[1..].iter().position(|a| !a.starts_with('-')).map(|p| p + 1)?;
        return judge(&args[from..], rules);
    }
    if is_python(&name) {
        name = "python".into();
    }
    let target = (name == "python").then(|| python_target(args));
    rules.0.iter().find(|r| matches(r, &name, args, own, target.as_ref())).map(Rule::words)
}

fn matches(r: &Rule, name: &str, args: &[String], own: &[String], target: Option<&PyTarget>) -> bool {
    if !r.programs.iter().any(|p| p.eq_ignore_ascii_case(name)) {
        return false;
    }
    if r.first.as_ref().is_some_and(|f| args.first() != Some(f)) {
        return false;
    }
    if !(r.flags.is_empty() && r.contains.is_empty())
        && !own.iter().any(|a| r.flags.contains(a))
        && !args.iter().any(|a| r.contains.iter().any(|c| a.contains(c.as_str())))
    {
        return false;
    }
    if !(r.scripts.is_empty() && r.modules.is_empty()) {
        let hit = match target {
            Some(PyTarget::Module(m)) => {
                let last = m.rsplit('.').next().unwrap_or(m);
                r.modules.iter().any(|g| if g.contains('.') { glob(g, m) } else { glob(g, last) })
            }
            Some(PyTarget::Script(s)) => r.scripts.iter().any(|g| glob(g, s)),
            _ => false,
        };
        if !hit {
            return false;
        }
    }
    r.posts_to.is_empty() || posts_to(args, &r.posts_to)
}

fn is_python(name: &str) -> bool {
    name == "python"
        || name == "py"
        || (name.starts_with("python") && name[6..].chars().all(|c| c.is_ascii_digit() || c == '.'))
}

/// What a python command runs: a module, a script, or neither (`-c`, the prompt).
enum PyTarget {
    Module(String),
    Script(String),
    Other,
}

fn python_target(args: &[String]) -> PyTarget {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "-m" {
            return it.next().map(|m| PyTarget::Module(m.clone())).unwrap_or(PyTarget::Other);
        }
        if a == "-c" {
            return PyTarget::Other;
        }
        if a.starts_with('-') {
            continue;
        }
        return PyTarget::Script(base(a));
    }
    PyTarget::Other
}

/// A POST (data or -X POST) to a URL whose path ends with one of `ends`.
fn posts_to(args: &[String], ends: &[String]) -> bool {
    let to = args.iter().any(|a| {
        let path = a.split(['?', '#']).next().unwrap_or(a).trim_end_matches('/');
        (path.starts_with("http") || path.contains(':') || path.starts_with("localhost") || path.starts_with("127."))
            && ends.iter().any(|e| path.ends_with(e.trim_end_matches('/')))
    });
    // curl -G sends the data in the URL: a GET.
    if args.iter().any(|a| a == "-G" || a == "--get") {
        return false;
    }
    let posts = args.iter().enumerate().any(|(n, a)| {
        a.starts_with("-d")
            || a.starts_with("--data")
            || a.starts_with("--post-")
            || a == "--json"
            || a == "-F"
            || a == "--form"
            || a == "POST"
            || ((a == "-X" || a == "--request") && args.get(n + 1).is_some_and(|m| m.eq_ignore_ascii_case("post")))
            || a.eq_ignore_ascii_case("-xpost")
            || a.eq_ignore_ascii_case("--method=post")
    });
    to && posts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_shapes_of_input_are_read() {
        let claude = json!({"tool_name": "Bash", "tool_input": {"command": "ls"}});
        assert_eq!(shell_call(&claude), Some((Agent::ClaudeLike, "ls")));
        let agy = json!({"toolCall": {"id": "t", "name": "run_command", "args": {"CommandLine": "ls"}}});
        assert_eq!(shell_call(&agy), Some((Agent::Agy, "ls")));
        assert_eq!(shell_call(&json!({"tool_name": "Write"})), None);
        assert_eq!(deny(&Agent::Agy, "no")["decision"], "deny");
        assert_eq!(deny(&Agent::ClaudeLike, "no")["hookSpecificOutput"]["permissionDecision"], "deny");
    }

    /// With the rules that come with it only, whatever the developer's own file says.
    fn gpu_work(command: &str) -> Option<String> {
        let rules = Rules(parse(DEFAULT_RULES).unwrap().rules);
        segments(command).into_iter().find_map(|words| judge(&words, &rules))
    }

    #[test]
    fn gpu_work_outside_the_window_is_caught() {
        for line in [
            "blender -b scene.blend -f 1",
            "/mnt/c/Program\\ Files/Blender/blender.exe --background a.blend -a",
            "cd x && 'C:\\Blender\\blender.exe' -b a.blend -f 3",
            "python train.py --epochs 3",
            "CUDA_VISIBLE_DEVICES=0 python3 scripts/train_lora.py",
            "uv run python train.py",
            "nohup torchrun --nproc_per_node=1 main.py &",
            "accelerate launch train_dreambooth.py",
            "python -m torch.distributed.run x.py",
            "ns-train nerfacto --data d",
            "ffmpeg -i a.mov -c:v h264_nvenc out.mp4",
            "curl -s -X POST http://127.0.0.1:8188/prompt -d @wf.json",
            "curl localhost:8188/api/prompt --data-binary @p.json",
            "echo start; python3.11 train.py",
            "timeout 600 python train.py",
            "uv run blender -b scene.blend -f 1",
            "wget --post-file=wf.json http://127.0.0.1:8188/prompt",
            "cat > /tmp/x <<'EOF'\nhello; python train.py\nEOF\npython train.py",
            "blender -b scene.blend -f 1 -- --help",
        ] {
            assert!(gpu_work(line).is_some(), "{line}");
        }
    }

    #[test]
    fn work_through_the_window_and_light_commands_pass() {
        for line in [
            "kwb run --label render -- blender -b scene.blend -f 1",
            "~/.cargo/bin/kwb run -- python train.py",
            "kwb comfy wf.json --port 8188",
            "kwb-comfy wf.json --port 8188",
            "blender --version",
            "python script.py",
            "python -c 'import torch; print(torch.cuda.is_available())'",
            "grep -n train.py README.md",
            "git commit -m 'blender -b fix'",
            "curl http://127.0.0.1:8188/queue",
            "curl http://127.0.0.1:8188/history/abc",
            "ffmpeg -i a.mov -c:v libx264 out.mp4",
            "cat train.py",
            "echo \"python train.py\"",
            "nvidia-smi",
            "echo ok # later; python train.py",
            "command -v torchrun",
            "torchrun --help",
            "ffmpeg -h encoder=h264_nvenc",
            "curl -G -d x=1 http://127.0.0.1:8188/prompt",
            "cat > run.sh <<'EOF'\nblender -b a.blend -f 1\nEOF",
            "python - <<EOF\nimport os; os.system('python train.py')\nEOF",
        ] {
            assert_eq!(gpu_work(line), None, "{line}");
        }
    }
}
