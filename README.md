# kawaribanko

English | [日本語](README.ja.md)

A queue for one GPU, shared in turns by you and your AI agents. *Kawaribanko* is Japanese for "taking turns".

When agents start renders, trainings and image generations at the same time, they all slow to a crawl. kawaribanko runs the heavy jobs one at a time, in a sensible order, and shows who has the GPU now and when it frees up.

- Runs on WSL (with a Windows tray widget) and on plain Linux. Needs one NVIDIA GPU
- Works with ComfyUI and with AI coding agents (Claude Code, Codex, Antigravity)
- English and Japanese

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/nomadoor/kawaribanko/main/install.sh | sh
```

This puts `kwb` in `~/.local/bin`, then `kwb setup` walks you through the language, the GPU and the agents' hooks. When something does not work, run `kwb doctor`.

The Windows widget: `kawaribanko-widget-setup.exe` from [Releases](https://github.com/nomadoor/kawaribanko/releases).

## Use

Wrap a command that uses the GPU in `kwb run`. It runs when its turn comes.

```bash
kwb run --label "turntable" -- blender -b scene.blend -a
kwb status
```

For ComfyUI: `kwb comfy workflow.json --port 8188`.

You need not tell your agents about it. The hook `kwb setup` adds stops a command that would use the GPU outside the queue, and tells the agent to use `kwb run`.

## More

- [docs/reference.md](docs/reference.md): every command, how the queue decides, ComfyUI, the hooks, safety, settings
- [docs/development.md](docs/development.md): layout and tests

## License

MIT
