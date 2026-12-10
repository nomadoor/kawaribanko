//! `kwb hook`: a Claude Code PreToolUse hook for the Bash tool.
//!
//! Reads the hook's JSON on stdin. When the command would start GPU work outside the window
//! (not through `kwb run` or `kwb comfy`), it answers with a deny and says how to send it
//! through. Everything else, and every case it cannot read, passes silently: the hook must never
//! be the thing that stops an agent's work. It also passes everything while no window is open
//! (no daemon answering), so a stopped window gets in nobody's way.

use std::io::Read;

use serde_json::{json, Value};

pub fn main() -> i32 {
    let mut raw = String::new();
    if std::io::stdin().read_to_string(&mut raw).is_err() {
        return 0;
    }
    let Ok(input) = serde_json::from_str::<Value>(&raw) else { return 0 };
    if input.get("tool_name").and_then(Value::as_str) != Some("Bash") {
        return 0;
    }
    let Some(command) = input.pointer("/tool_input/command").and_then(Value::as_str) else { return 0 };
    let Some(what) = gpu_work(command) else { return 0 };
    if !window_open() {
        return 0;
    }
    let out = json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason(what),
        }
    });
    println!("{out}");
    0
}

/// A daemon that answers, not only a socket that takes the connection.
fn window_open() -> bool {
    let secret = crate::daemon::read_token(&crate::daemon::home()).unwrap_or_default();
    let header = [(kawaribanko_proto::CLIENT_HEADER, secret.as_str())];
    let path = crate::daemon::socket_path();
    crate::http::call_unix(&path, "GET", "/status", &header, None, std::time::Duration::from_secs(2))
        .is_ok_and(|r| r.status == 200)
}

fn reason(what: &str) -> String {
    format!(
        "{what} はGPUを使う作業です。GPUは順番待ちの窓口を通して使ってください: \
         `kwb run --label '何の作業か' -- <いまのコマンド>`（ComfyUIへの生成は `kwb comfy WORKFLOW.json --port N`）。\
         Windowsのプログラムに渡すパスは `wslpath -w` で直してください。\
         順番を待たずに走らせたいときは、持ち主に聞いてください"
    )
}

/// What kind of GPU work the command starts outside the window, if any.
pub fn gpu_work(command: &str) -> Option<&'static str> {
    segments(command).into_iter().find_map(|words| judge(&words))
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

fn judge(words: &[String]) -> Option<&'static str> {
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
    let name = base(program);
    // What follows `--` belongs to the program's own script (blender ... -- --help).
    let own = &args[..args.iter().position(|a| a == "--").unwrap_or(args.len())];
    let has = |flags: &[&str]| own.iter().any(|a| flags.contains(&a.as_str()));
    if name != "kwb" && has(&["-h", "--help", "--version", "-V"]) && !matches!(name.as_str(), "curl" | "wget") {
        return None;
    }
    match name.as_str() {
        // Through the window already: whatever follows is kwb's to run.
        "kwb" => None,
        "blender" if has(&["-b", "--background", "-f", "--render-frame", "-a", "--render-anim"]) => {
            Some("Blenderのレンダリング")
        }
        "torchrun" | "ns-train" | "deepspeed" => Some("学習"),
        "accelerate" if args.first().map(String::as_str) == Some("launch") => Some("学習"),
        n if is_python(n) => python(args),
        "uv" | "poetry" | "pipenv" | "conda" | "pixi" if args.first().map(String::as_str) == Some("run") => {
            // Their own options come before the program; the program keeps all of its own.
            let from = args[1..].iter().position(|a| !a.starts_with('-')).map(|p| p + 1)?;
            judge(&args[from..])
        }
        "ffmpeg" if args.iter().any(|a| a.contains("nvenc") || a.contains("cuvid") || a == "cuda") => {
            Some("GPUを使う動画の書き出し")
        }
        "curl" | "wget" | "http" | "xh" if posts_prompt(args) => Some("ComfyUIへの生成"),
        _ => None,
    }
}

fn is_python(name: &str) -> bool {
    name == "python"
        || name == "py"
        || (name.starts_with("python") && name[6..].chars().all(|c| c.is_ascii_digit() || c == '.'))
}

fn python(args: &[String]) -> Option<&'static str> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "-m" {
            let module = it.next()?;
            return match module.as_str() {
                "torch.distributed.run" | "torch.distributed.launch" => Some("学習"),
                "accelerate.commands.launch" => Some("学習"),
                m if m.rsplit('.').next().is_some_and(|last| last.starts_with("train")) => Some("学習"),
                _ => None,
            };
        }
        if a == "-c" {
            return None;
        }
        if a.starts_with('-') {
            continue;
        }
        let script = base(a);
        return (script.starts_with("train") && script.ends_with(".py")).then_some("学習");
    }
    None
}

/// A request that queues a ComfyUI prompt: a POST (data or -X POST) to …/prompt.
fn posts_prompt(args: &[String]) -> bool {
    let to_prompt = args.iter().any(|a| {
        let path = a.split(['?', '#']).next().unwrap_or(a).trim_end_matches('/');
        (path.starts_with("http") || path.contains(':') || path.starts_with("localhost") || path.starts_with("127."))
            && (path.ends_with("/prompt") || path.ends_with("/api/prompt"))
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
    to_prompt && posts
}

#[cfg(test)]
mod tests {
    use super::gpu_work;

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
