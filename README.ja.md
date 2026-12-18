# kawaribanko

[![English](https://img.shields.io/badge/lang-English-blue)](README.md) [![日本語](https://img.shields.io/badge/lang-%E6%97%A5%E6%9C%AC%E8%AA%9E-red)](README.ja.md)

1枚のGPUを、自分と何人ものAIエージェントがかわりばんこに使うための窓口です。

複数のエージェントが互いを知らずにレンダリングや学習、画像生成を同時に始めると、それぞれがGPUを奪い合い、処理がつまります。kawaribanko は重い作業をキューに載せ、順番に処理します。待っている作業の順番を変えることもできます。

- いま誰がGPUを使っていて、いつ空くかを表示します
- WSL と Linux に対応しています
- NVIDIA のGPUにのみ対応しています
- ComfyUI などには、専用の見張りが入ります
- Claude Code、Codex、Antigravity に対応しています

## 入れ方

```bash
curl -fsSL https://raw.githubusercontent.com/nomadoor/kawaribanko/main/install.sh | sh
```

`kwb` を `~/.local/bin` に入れたあと、`kwb setup` が言語、GPU、エージェントのフックを順に聞きながら整えます。うまく動かないときは `kwb doctor` を使ってください。

Windows のウィジェットは、[Releases](https://github.com/nomadoor/kawaribanko/releases) の `kawaribanko-widget-setup.exe` から入れます。

## 使い方

GPUを使うコマンドを `kwb run` で包むと、順番が来たときに走ります。

```bash
kwb run --label "ターンテーブル" -- blender -b scene.blend -a
kwb status
```

ComfyUI の生成は `kwb comfy workflow.json --port 8188` で並べます。

エージェントに使い方を教えておく必要はありません。`kwb setup` が入れるフックが、キューを通さずにGPUを使おうとしたコマンドを止め、`kwb run` を使うよう伝えます。

## 詳しい説明

- [docs/ja/reference.md](docs/ja/reference.md)：すべてのコマンド、順番の決め方、ComfyUI、フック、安全、設定
- [docs/ja/development.md](docs/ja/development.md)：作りとテスト

## ライセンス

MIT
