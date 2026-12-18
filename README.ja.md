# kawaribanko

[![English](https://img.shields.io/badge/lang-English-blue)](README.md) [![日本語](https://img.shields.io/badge/lang-%E6%97%A5%E6%9C%AC%E8%AA%9E-red)](README.ja.md)

1枚のGPUを、自分と何人ものAIエージェントがかわりばんこに使うための窓口です。

複数のエージェントが互いを知らずにレンダリングや学習、画像生成を同時に始めると、それぞれがGPUを奪い合い、処理がつまります。kawaribanko は重い作業をキューに載せ、順番に処理します。待っている作業の順番を変えることもできます。

<img src="docs/images/widget-ja.png" width="320" alt="Windows のウィジェット。走っている作業と残り時間、待っている作業、GPU、VRAM、CPU、RAM">

- いま誰がGPUを使っていて、いつ空くかを表示します
- WSL（Windows のウィジェット付き）と Linux に対応しています
- NVIDIA のGPUにのみ対応しています
- ComfyUI の生成は、投げてから終わるまでを一つの作業として見張ります
- Claude Code、Codex、Antigravity に対応しています

## 入れ方

```bash
curl -fsSL https://raw.githubusercontent.com/nomadoor/kawaribanko/main/install.sh | sh
```

`kwb` と連携のプログラムを `~/.local/bin` に入れたあと、`kwb setup` が言語を聞き、GPU を確かめ、エージェントにフックを入れるかを聞きます。うまく動かないときは `kwb doctor` を使ってください。

Windows のウィジェットは、[Releases](https://github.com/nomadoor/kawaribanko/releases) の `kawaribanko-widget-setup.exe` から入れます。

## 使い方

GPUを使うコマンドを `kwb run` で包むと、順番が来たときに走ります。

```bash
kwb run --label "ターンテーブル" -- blender -b scene.blend -a
kwb status
```

ComfyUI の生成は `kwb comfy workflow.json --port 8188` で並べます。ワークフローは ComfyUI の「Export (API)」で保存したものを使います。

エージェントがキューを通さずにGPUを使おうとしたときは、`kwb setup` が入れるフックがそのコマンドを止め、`kwb run` を使うよう伝えます。見分けるのは Blender のレンダリングや学習のスクリプトのような、よく使うコマンドの名前だけです。

## 詳しい説明

- [docs/ja/reference.md](docs/ja/reference.md)：すべてのコマンド、順番の決め方、ComfyUI、フック、安全、設定
- [docs/ja/development.md](docs/ja/development.md)：作りとテスト

## ライセンス

MIT
