# kawaribanko を作るとき

## 作り

| 場所 | 中身 |
|---|---|
| `crates/proto` | デーモンが返す JSON の型（`status`、`jobs/ID`、`users`）。CLI と窓が同じ型を使う |
| `crates/client` | 窓口と話すためのライブラリ（状態フォルダ、秘密、ソケットでの一回の要求）。`kwb` と連携が使う |
| `crates/kwb` | デーモン、CLI、作業の監督、`kwb setup` と `kwb doctor`（`setup.rs`）。順番（`order.rs`）、見込み（`estimate.rs`）、GPUの判定（`gpu.rs`）、/proc の見張り（`procs.rs`）、SQLite（`store.rs`）、HTTP（`http.rs`）。特定のソフトのことは知らない。`kwb 名前 ...` は、git と同じく PATH の上の `kwb-名前` を起こす |
| `crates/comfy` | `kwb-comfy`（`kwb comfy`）。ComfyUIに投げて、終わるまで見る。進みを読む WebSocket、居座りとしての下ろし方（`kwb-comfy __free`）。本体とは `kwb run`、`/holders`、`/servers`、`/status` でだけ話す |
| `crates/agents` | `kwb-agents`（`kwb agents hook / line / rules / setup / doctor`）。Claude Code、Codex、Antigravity のフックと、Claude Code のステータスライン。断る決まりは `rules.toml` |
| `crates/kwb/src/feed.rs` | `kwb feed`。窓のための行の出入り口 |
| `crates/winrun` | `kwb-winrun.exe`。Windowsのプログラムを Job Object の中で走らせる手伝い。Windows でだけビルドする |
| `crates/widget` | Windowsの窓（Tauri 2）。Windows でだけビルドし、ルートの workspace には入れない。画面は `ui/`、見本は `design/widget.html` |
| `tests/test_daemon.py` | 本物のデーモンを偽のGPUで動かし、HTTP と `kwb` を外から叩く端から端までのテスト。Python の標準ライブラリだけで書いてある |

## テスト

```bash
cargo test
cargo build && python3 -m unittest tests.test_daemon
node --test crates/widget/tests/*.test.js
```

GitHub Actions（`.github/workflows/ci.yml`）が、PR ごとに Linux と Windows で同じものを流す。タグ `v*` を押すと `release.yml` が配布物を作って Releases に置く。

`KWB` に別の実行ファイル（release ビルドなど）を渡すと、端から端までのテストをそれに向けて流す。Windowsのプログラムのテストは、WSLの中で `kwb-winrun.exe` が PATH にあるときだけ走る。

