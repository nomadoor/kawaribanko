# kawaribanko

English | [日本語](README.ja.md)

A queue for one GPU, shared in turns by its owner and their AI agents. *Kawaribanko* is Japanese for "taking turns".

When several agents (and you) start renders, trainings and generations on the same card, they run on top of each other and everything slows to a crawl. kawaribanko runs the heavy jobs one at a time, in a sensible order, and shows who has the GPU now and when it frees up.

- Runs on WSL (with a Windows tray widget) and on plain Linux. Needs one NVIDIA GPU.
- Written in Rust. One program, `kwb`, is the daemon, the CLI and the supervisor of every job.
- ComfyUI and Claude Code are supported by separate programs, `kwb-comfy` and `kwb-agents`. The core knows nothing about either.
- Speaks English and Japanese.

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/nomadoor/kawaribanko/main/install.sh | sh
```

This puts `kwb`, `kwb-comfy`, `kwb-agents` and `kwb-winrun.exe` from the latest release into `~/.local/bin` (`KWB_INSTALL_DIR` changes that), then runs `kwb setup`. From source:

```bash
cargo install --git https://github.com/nomadoor/kawaribanko kwb kwb-comfy kwb-agents
kwb setup
```

`kwb setup` asks before each step (`--yes` answers yes to all):

- picks the language and writes it to `~/.config/kawaribanko/config.toml` (`--lang en` / `--lang ja`)
- checks that the GPU can be read, and starts the queue. A queue of an older version left running is restarted; running jobs go on
- inside WSL, checks for `kwb-winrun.exe`
- runs `setup` of each integration it finds: `kwb agents setup` adds the hook to Claude Code, Codex and Antigravity (and the status line to Claude Code); `kwb comfy setup` fixes old registrations

When something does not work, `kwb doctor` says what is missing, one line per check.

The Windows widget: run `kawaribanko-widget-setup.exe` from [Releases](https://github.com/nomadoor/kawaribanko/releases) on Windows.

## Use

```bash
kwb run --label "turntable 1-24" --key "turntable-1080p-24f" -- blender.exe -b scene.blend -f 1..24
kwb status
```

`kwb run` waits for the turn, runs the command, streams its log, and exits with the job's exit code. It starts the daemon if it is not running.

| Command | What it does |
|---|---|
| `kwb run [--label] [--key] [--eta 40m] [--light] [--after ID] [--uses NAME] [--detach] [--quiet] [--wait-limit 8m] -- CMD...` | Wait for the turn, then run |
| `kwb comfy WORKFLOW.json --port N [--host H] [--label] [--key] [--eta] [--detach] ...` | Send one ComfyUI generation in its turn, as one job until it finishes |
| `kwb status [--json]` | What runs, the queue, when each job should start, what ended lately |
| `kwb wait ID [--timeout 8m] [--logs]` | Wait until the job ends; exit with its exit code |
| `kwb logs ID [-f] [--tail N] [--timeout 8m]` | The job's log. `-f`, like `kwb wait --logs`, returns after 8 minutes outside a terminal |
| `kwb show ID [--json]` | One job: state, exit code, reason, log, VRAM it left held |
| `kwb hold` / `kwb release` | Pause / resume. Running jobs run to the end; nothing new starts |
| `kwb move ID --top` / `--last` / `--before ID` | Change the order. It stays as set by hand until the queue empties or `kwb auto` |
| `kwb auto` | Back to the automatic order |
| `kwb cancel ID [--force]` | Cancel. A running job gets SIGTERM; `--force` sends SIGKILL |
| `kwb users` | Processes using the GPU outside the queue (as far as can be told) |
| `kwb holder [NAME [--remove \| -- CMD...]]` | List, register or remove holders (see Holders) |
| `kwb serve NAME [--ready CMD] [--label] [--detach] -- CMD...` | Start a server in its turn, give the turn back once it is ready, and keep it as a holder |
| `kwb setup [--yes] [--lang en]` / `kwb doctor` | Set up after installing / check what is missing |
| `kwb NAME ...` | As git does, runs `kwb-NAME` from beside `kwb` or from PATH (`kwb comfy`, `kwb agents`) |

The language is taken from `KAWARIBANKO_LANG`, then `lang` in `config.toml`, then the locale (`LC_ALL`, `LC_MESSAGES`, `LANG`). Anything that does not start with `ja` is English.

## For AI agents

- Give a `--key`. Past runs of the same kind give an estimate, and short jobs go first. `--eta` gives this run's estimate; it goes before past runs and is corrected by how far past declarations were off
- Once a job runs, the time left comes from the progress it prints (`45%`, `45/100`: tqdm, most trainers and renderers print one), at the pace it goes. A job never seen before still gets a time left. A job that prints no progress is estimated from past runs
- A job can also print `kawaribanko: progress 3/8 (step), about 5s left` (or the Japanese `kawaribanko: 進み 3/8（step）、残り約5秒`); the queue then uses that time left
- Called from outside a terminal (Claude Code's Bash tool, say), `kwb run`, `kwb wait` and `kwb logs -f` return after 8 minutes and leave the job running (`0` for no limit), with exit code 75. Go on with `kwb wait ID`, follow with `kwb logs ID -f`. Use `--detach` for jobs known to be long
- Stopped while waiting (Ctrl-C, SIGTERM, SIGHUP), the job is cancelled. Stopped once it runs, only the watching stops; the job goes on
- To avoid queueing the same job twice, pass a fixed mark as `--submit-id`. The same mark is the same job
- A cancelled job exits 130; one ended by a signal, 128+N
- If a job leaves at least 1 GB more VRAM held than at its lowest while it ran, `kwb run` and `kwb show` say so. It is the sign of a server left behind unregistered; start such servers with `kwb serve`

### The hook: Claude Code, Codex, Antigravity

`kwb agents hook` (in `kwb-agents`) is a PreToolUse hook for the shell tool of AI coding agents. When an agent is about to start GPU work outside the queue, it refuses and tells the agent how to send it through `kwb run`; the agents tried (Claude Code, Codex, Antigravity's Gemini) then do so on their own. `kwb agents setup` adds it for each agent it finds:

| Agent | File | Notes |
|---|---|---|
| Claude Code | `~/.claude/settings.json` (`CLAUDE_CONFIG_DIR`) | also the status line below |
| Codex | `~/.codex/hooks.json` (`CODEX_HOME`) | Codex runs a new hook only once you trust it in its `/hooks` |
| Antigravity (agy) | `~/.gemini/config/hooks.json` | under the name `kawaribanko`, on `run_command` |

By hand, for Claude Code and Codex:

```json
{
  "hooks": {
    "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "timeout": 10,
      "command": "[ -x \"$HOME/.local/bin/kwb-agents\" ] && \"$HOME/.local/bin/kwb-agents\" hook || true"}]}]
  }
}
```

- It refuses Blender renders (`-b`, `-f`, `-a`), training (`train*.py`, `torchrun`, `accelerate launch`, `ns-train`), ffmpeg with NVENC, and POSTs to ComfyUI's `/prompt`. The list is [`crates/agents/rules.toml`](crates/agents/rules.toml). Add your own in `~/.config/kawaribanko/hook.toml` in the same form (`replace_defaults = true` replaces the list). `kwb agents rules` prints the rules in force, and why your file cannot be read if it cannot
- Commands starting with `kwb`, light ones like `blender --version`, and anything it cannot read pass
- While no daemon runs, it refuses nothing: a stopped queue gets in nobody's way
- It goes by names only, so there are endless ways around it. It is a reminder for agents that forgot, not a lock
- Codex runs commands in a sandbox that cannot reach the queue's socket. `kwb run` says so, and Codex then asks you to approve running it outside the sandbox. That is as it should be: a queued job runs outside any sandbox

### Claude Code: the status line

`kwb agents line` prints the queue in one line, under Claude Code's input box (`kwb agents setup` adds it, unless another status line is set):

```text
GPU ComfyUI krea2 · 3m left · 2 waiting
GPU in use outside the queue · 1 waiting
GPU paused
GPU free
```

With several jobs running it shows the one that ends first. When the daemon is not running it prints nothing and does not start one; it gives up after 0.8 seconds.

## ComfyUI

`kwb comfy` runs `kwb-comfy`. ComfyUI is a server that is always up, so wrapping `curl` in `kwb run` would end the job at once while the generation goes on outside the queue. `kwb comfy` makes one job from sending the workflow until its own `prompt_id` has finished.

- The workflow is one saved with ComfyUI's "Export (API)". The UI format is refused
- Before sending, it logs the port and a mark (`kawaribanko` in `extra_data`). When the answer to the send is lost, it looks for the prompt by its mark in the queue and the history, and never sends it again (that would run the same generation twice)
- While it generates, it reads the steps from ComfyUI's WebSocket (`/ws`) and logs `kawaribanko: progress 3/8 (KSampler), about 5s left`. The time left is timed from the second step on (the first one also loads the model). The daemon uses it, plus the time the last run of the same kind spent after its last step (decoding and saving, logged at the end)
- When it finishes, it logs the files written
- Cancelled, it takes only this prompt out of ComfyUI's queue, or interrupts it if it runs, and waits until it is gone (up to 30 seconds). ComfyUI older than 0.3.57 cannot interrupt one prompt alone, so there the prompt is left to finish
- The default label is `ComfyUI WORKFLOW-NAME`, the default `--key` is `comfy:WORKFLOW-NAME`
- The models stay loaded after it ends, so the next generation on the same ComfyUI starts without loading. The ComfyUI is registered as the holder `ComfyUI HOST:PORT` and let go (with `/free`) before any other job starts

## Holders

A holder is something that waits with models loaded on the GPU (ComfyUI, a model server). Right before a job starts, every holder the job does not use is let go. Renders and trainings start on free VRAM; while jobs use the same holder, it stays loaded.

- Register one with `kwb holder NAME -- RELEASE-COMMAND`, e.g. `kwb holder ollama -- ollama stop llama3`
- Jobs with `kwb run --uses NAME` do not let that holder go
- The release command's output goes to the job's log. If it fails, or does not end within a minute, the job starts anyway
- For a server you start yourself, use `kwb serve NAME --ready CHECK -- START-COMMAND`. It starts in its turn and keeps the turn until the shell command `--ready` succeeds (every second, 10 seconds each, up to 15 minutes; without `--ready` the turn is given back at once). If it ends before it is ready, it has failed, whatever its exit code. Once ready, it gives the turn back and becomes the holder NAME. Letting it go means stopping it (SIGTERM, then SIGKILL after 30 seconds), so no release command is needed. E.g. `kwb serve tts --ready 'curl -sf http://127.0.0.1:8088/health' -- uv run python -m tts_server --port 8088`
  - While up it holds no turn, and `kwb status` lists it as a holder. If it ends by itself, it is no longer a holder
  - One server per name. A name registered with `kwb holder` cannot be used, and a server that is up cannot be changed or removed with `kwb holder`. Once stopped, starting it again is the user's part (`kwb serve` again)
  - To send to a ComfyUI started with `kwb serve`, give `kwb comfy` the `--uses NAME`; without it, that ComfyUI is stopped before the generation
  - A job with `--after SERVER-ID` starts once the server is up
  - A server detached inside `kwb run` with `setsid nohup ... &` keeps that job's turn forever (the supervisor waits for every descendant). Use `kwb serve`
- Holders cannot be registered through the TCP door (it would be a command the daemon runs)

## How the queue decides

- One job runs at a time. Only `--light` jobs may run side by side, two at most
- The automatic order: jobs that waited too long, oldest first; then jobs with an estimate, shortest first; then jobs with none, in order of arrival. Too long is 10 minutes or three times the job's estimate, whichever is longer. A two-hour job never comes back in front of a one-minute one, and no long job waits forever
- Jobs behind a heavy job waiting on `--after` do not overtake it; only the jobs it waits for go first
- When the queue has given no turn but the GPU draws 20% or more of its power limit for 5 readings in a row (5 seconds), that is work outside the queue, and nothing new starts until 10 quiet readings. If the GPU cannot be read, nothing starts
  - Power, not utilization: a browser or a light game raises utilization to 30-70% at low clocks while drawing a few percent of the limit. Renders, trainings and generations go far above 20%. GPUs that report no power are judged by utilization against the same line
  - Work a person is doing by hand (a game) is not protected; queued work may start on top of it
- Outside use is judged only while no job of the queue runs: under our own load, someone else's use cannot be told apart. To use the GPU by hand while the queue is busy, pause it (running jobs run to their end, and nothing new starts)
- After a job ends, one reading taken after its processes are gone is looked at; if it is quiet, the next job starts (2-3 seconds). At 20% or more, the job is taken to have left work going (a training in a container it was only following), and the next job does not start; if it goes on, it is outside use

## How jobs are watched

- A job runs under a supervisor (`kwb __shim`). The supervisor holds the job's mark (`KAWARIBANKO_JOB`), adopts orphaned descendants (subreaper), and writes the exit code only once every descendant has ended
- When the command has ended and only what it started is left, `kwb status` says so and `kwb show` lists the processes. If the GPU stays quiet for 10 minutes (`KAWARIBANKO_LEFT_QUIET` seconds) and those processes use under 5% of one core on average, they are left running and the turn goes on (a runner or a connection that only waits; not a preprocessing step that works the CPU). What is left is noted in the reason. The job's result is the command's exit code, its time the time until the command ended. If what was left uses the GPU later, that is outside use
- Processes with the mark are found even if they moved to another session or process group. A child that dropped the mark with `env -i` still holds the turn while the supervisor lives
- If the daemon dies and starts again, it takes over the running jobs, and reads the exit codes of the ended ones from the supervisors' files
- A cancel is sent again on every round while the job lives. Before sending, the target is pinned with a pidfd and checked by its mark or start time
- Inside WSL, Windows programs (anything ending in `.exe`, like `blender.exe`) are run through `kwb-winrun.exe`, which puts itself and the program in a Job Object, so whatever the program starts is in it too. The helper waits until everything in it has ended and exits with the program's exit code. Cancelled, the Job Object closes and everything in it stops
  - Without the helper, the supervisor sees only the WSL side and can neither wait for nor stop what Blender starts. It says so in the log and runs the program anyway
  - Paths in arguments go to the Windows program unchanged; convert WSL paths with `wslpath -w`

## The Windows widget

A small window for the Windows desktop. It shows each running job as a band (its progress and time left; under a minute, in seconds), then the queue, GPU, VRAM, CPU and RAM. The header has pause, settings and fold. Drag the handle at the right of a row to reorder. Folded, only the header is left, painted with the band of the job that ends first.

It lives in the tray, not on the taskbar. The tray icon's mark tells: running (minutes until the GPU frees, in orange), waiting only, paused, in use outside the queue, free, not connected. It either slides out of the tray like Windows' quick settings, or stays on the desktop where you put it (Settings, "Placement"). It notifies only when a person is needed: the GPU used outside the queue for 3 minutes with jobs waiting, paused for 10 minutes with jobs waiting, a job running past twice its estimate and by 5 minutes.

It talks to the daemon through one `wsl.exe -e sh -lc "exec kwb feed"` and its JSON lines, so `kwb` must be installed in WSL. Its language follows `KAWARIBANKO_LANG`, else the Windows display language. It writes starts, ends and panics to `%LOCALAPPDATA%\kawaribanko\widget.log`. If its WebView2 renderer dies, it reloads the page.

To build it yourself, use cargo on Windows (Rust 1.95 or later, WebView2):

```bat
set CARGO_TARGET_DIR=%USERPROFILE%\.kawaribanko-build
cargo build --release --manifest-path \\wsl.localhost\Ubuntu\home\<you>\kawaribanko\crates\widget\Cargo.toml
```

## Where things are, and safety

- State is in `~/.local/state/kawaribanko/` (SQLite, logs, the secret, the CLI's socket), a folder only you can open (0700). `KAWARIBANKO_HOME` changes it
- The CLI talks to the daemon over the Unix socket `sock` in that folder, so no other user or service sees secrets or job environments
- The TCP door `127.0.0.1:7419` is closed by default (`KAWARIBANKO_TCP=1` opens it, `KAWARIBANKO_PORT` changes the port). Both doors want the value of `token` in the `X-Kawaribanko` header and refuse requests from browsers (`Origin`, `Sec-Fetch-*`). The TCP door cannot queue jobs
- A job's environment (it may hold API keys) is erased from the database when the job starts or is cancelled
- The daemon started for you gets only what it needs from your environment (`HOME`, `PATH`, the language, `KAWARIBANKO_*` settings)
- One daemon per user: it holds `~/.local/state/kawaribanko.lock`
- Jobs run with the caller's umask
- `daemon.log` is rotated past 10 MB; logs of jobs that ended 14 days ago are removed

Settings for testing and tuning:

| Variable | Meaning |
|---|---|
| `KAWARIBANKO_LANG` | `en` or `ja` |
| `KAWARIBANKO_TICK` | Seconds between rounds (default 1) |
| `KAWARIBANKO_HIGH` / `_STOP_AFTER` / `_RESUME_AFTER` | Outside use: % of the power limit, readings in a row to stop, quiet readings to resume (20 / 5 / 10) |
| `KAWARIBANKO_LEFT_QUIET` | Quiet seconds before what a job left is left running (600) |
| `KAWARIBANKO_STALE` | Seconds without a GPU reading before it counts as unreadable (10) |
| `KAWARIBANKO_FAKE_GPU` | A file read instead of nvidia-smi (tests) |
| `KAWARIBANKO_TCP` | `1` opens the TCP door |
| `KAWARIBANKO_WHO` / `KAWARIBANKO_SESSION` | Who is shown as queueing |
| `KAWARIBANKO_HOOK_RULES` | The hook's rules file, instead of `~/.config/kawaribanko/hook.toml` |

## Layout

| Where | What |
|---|---|
| `crates/proto` | The JSON the daemon answers with. The CLI and the widget share these types |
| `crates/client` | Talking to the daemon (state folder, secret, one request over the socket), the language. Used by `kwb` and the integrations |
| `crates/kwb` | Daemon, CLI, supervisor, `kwb setup` / `kwb doctor`. Knows no particular software |
| `crates/comfy` | `kwb-comfy` (`kwb comfy`). Talks to the daemon only through `kwb run`, `/holders`, `/servers` and `/status` |
| `crates/agents` | `kwb-agents` (`kwb agents hook / line / rules / setup / doctor`): the hook for Claude Code, Codex and Antigravity, and Claude Code's status line |
| `crates/winrun` | `kwb-winrun.exe`, the Windows helper. Built on Windows |
| `crates/widget` | The Windows widget (Tauri 2). Built on Windows, outside the root workspace |
| `tests/test_daemon.py` | End-to-end tests: real daemons against a fake GPU, driven from outside. Python standard library only |

An integration is any program named `kwb-NAME`. `kwb NAME ...` runs it with `KWB` set to the calling `kwb`; `kwb setup` and `kwb doctor` run its `setup` and `doctor`.

## Tests

```bash
cargo test
cargo build && python3 -m unittest tests.test_daemon
node --test crates/widget/tests/*.test.js
```

GitHub Actions runs the same on Linux and Windows for every pull request. Pushing a `v*` tag builds the release files and publishes them.

## Not there yet

Sharing out to other machines, GPUs other than NVIDIA, Windows without WSL, builds for other than x86_64.

## License

MIT
