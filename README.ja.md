# kawaribanko

[English](README.md) | 日本語

1枚のGPUを、自分と何人ものAIエージェントがかわりばんこに使うための窓口。

エージェントがレンダリングや学習や画像生成を同時に始めると、どれもひどく遅くなる。kawaribanko は重い作業を一つずつ、いい順番で走らせ、いま誰がGPUを使っていて、いつ空くかを見せる。

- WSL（Windowsのトレイに窓が出る）と、素の Linux で動く。NVIDIAのGPUが1枚要る
- ComfyUI と、AIのエージェント（Claude Code、Codex、Antigravity）に対応する
- 英語と日本語

## 入れ方

```bash
curl -fsSL https://raw.githubusercontent.com/nomadoor/kawaribanko/main/install.sh | sh
```

`kwb` を `~/.local/bin` に入れ、続けて `kwb setup` が、言語、GPU、エージェントのフックを聞きながら整える。うまく動かないときは `kwb doctor`。

Windowsの窓は、[Releases](https://github.com/nomadoor/kawaribanko/releases) の `kawaribanko-widget-setup.exe` で入れる。

## 使い方

GPUを使うコマンドを `kwb run` で包む。順番が来たら走る。

```bash
kwb run --label "ターンテーブル" -- blender -b scene.blend -a
kwb status
```

ComfyUI の生成は `kwb comfy workflow.json --port 8188`。

エージェントに教えておかなくてもいい。`kwb setup` が入れるフックが、窓口を通さずにGPUを使おうとしたコマンドを止めて、`kwb run` を使うよう言い返す。

## もっと詳しく

- [docs/ja/reference.md](docs/ja/reference.md) すべてのコマンド、順番の決め方、ComfyUI、フック、安全、設定
- [docs/ja/development.md](docs/ja/development.md) 作りとテスト

## ライセンス

MIT
