# Developing kawaribanko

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

