# kawaribanko

[![English](https://img.shields.io/badge/lang-English-blue)](README.md) [![日本語](https://img.shields.io/badge/lang-%E6%97%A5%E6%9C%AC%E8%AA%9E-red)](README.ja.md)

A queue for one GPU, shared in turns by you and your AI agents. *Kawaribanko* is Japanese for "taking turns".

When several agents, unaware of each other, start renders, trainings and image generations at the same time, they fight over the GPU and everything stalls. kawaribanko puts the heavy jobs in a queue and runs them in turn. You can also reorder the jobs that are waiting.

<img src="docs/images/widget-en.png" width="320" alt="The Windows widget: the running job and its time left, the queue, GPU, VRAM, CPU and RAM">

- Shows who is using the GPU now, and when it frees up
- Runs on WSL (with a Windows widget) and Linux
- NVIDIA GPUs only
- A ComfyUI generation is watched as one job, from sending it until it finishes
- Works with Claude Code, Codex and Antigravity

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/nomadoor/kawaribanko/main/install.sh | sh
```

This puts `kwb` and its integrations in `~/.local/bin`. Then `kwb setup` asks for the language, checks the GPU, and asks whether to add the hook to your agents. When something does not work, run `kwb doctor`.

The Windows widget: `kawaribanko-widget-setup.exe` from [Releases](https://github.com/nomadoor/kawaribanko/releases).

## Use

Wrap a command that uses the GPU in `kwb run`. It runs when its turn comes.

```bash
kwb run --label "turntable" -- blender -b scene.blend -a
kwb status
```

For ComfyUI: `kwb comfy workflow.json --port 8188`, with a workflow saved by ComfyUI's "Export (API)".

When an agent tries to use the GPU outside the queue, the hook `kwb setup` adds stops the command and tells the agent to use `kwb run`. It goes by the names of common commands only, such as Blender renders and training scripts.

## More

- [docs/reference.md](docs/reference.md): every command, how the queue decides, ComfyUI, the hooks, safety, settings
- [docs/development.md](docs/development.md): layout and tests

## License

MIT
