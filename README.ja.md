# kawaribanko

[English](README.md) | 日本語

1枚のGPUを、本人とAIエージェントがかわりばんこに使うための窓口。WSL（Windowsのウィジェット付き）と、素の Linux で動く。NVIDIAのGPUが1枚要る。Rust で書いてあり、`kwb` という一つの実行ファイルがデーモンも CLI も作業の監督も兼ねる。ComfyUI と Claude Code との連携は、別の実行ファイル `kwb-comfy` と `kwb-agents` にある。

## 入れ方

```bash
curl -fsSL https://raw.githubusercontent.com/nomadoor/kawaribanko/main/install.sh | sh
```

最新のリリースから `kwb`、`kwb-comfy`、`kwb-agents`、`kwb-winrun.exe` を `~/.local/bin` に入れ（`KWB_INSTALL_DIR` で変えられる）、`kwb setup` を起こす。ソースから作るなら:

```bash
cargo install --git https://github.com/nomadoor/kawaribanko kwb kwb-comfy kwb-agents
kwb setup
```

`kwb setup` がすること。どれも聞いてからする（`--yes` で全部はい）。

- 言語を決めて `~/.config/kawaribanko/config.toml` に書く（`--lang ja` / `--lang en`）
- GPUが読めるか確かめ、窓口を起こす。古い版の窓口が動いていれば起こし直す（走っている作業は続く）
- WSL の中なら、`kwb-winrun.exe` があるか見る
- 見つかった連携の `setup` を呼ぶ。`kwb agents setup` は Claude Code、Codex、Antigravity にフックを（Claude Code にはステータスラインも）入れ、`kwb comfy setup` は古い登録を直す

うまく動かないときは `kwb doctor` が、何が足りないかを一行ずつ言う。

Windowsのウィジェットは、[Releases](https://github.com/nomadoor/kawaribanko/releases) の `kawaribanko-widget-setup.exe` を Windows で開いて入れる。

## 使い方

```bash
kwb run --label "turntable 1-24" --key "turntable-cycles-1080p-24f" -- blender.exe -b scene.blend -f 1..24
kwb status
```

`kwb run` は順番が来るまで待ち、コマンドを走らせ、ログを流し、作業の終了コードで戻る。窓口のデーモンが動いていなければ、自分で起こす。

| コマンド | すること |
|---|---|
| `kwb run [--label] [--key] [--eta 40m] [--light] [--after ID] [--uses NAME] [--detach] [--quiet] [--wait-limit 8m] -- CMD...` | 順番を待ってから走らせる |
| `kwb comfy WORKFLOW.json --port N [--host H] [--label] [--key] [--eta] [--detach] ...` | ComfyUIの生成を一本、順番が来てから投げ、終わるまでを一つの作業にする |
| `kwb status [--json]` | 走っている作業、待っている順、始まる見込み、最近終わった作業 |
| `kwb wait ID [--timeout 8m] [--logs]` | 終わるまで待ち、その作業の終了コードで戻る |
| `kwb logs ID [-f] [--tail N] [--timeout 8m]` | 作業のログ。`-f` は `kwb wait --logs` と同じく、端末でなければ8分で戻る |
| `kwb show ID [--json]` | 作業一つの状態、終了コード、理由、ログの場所、あとに残したVRAM |
| `kwb hold` / `kwb release` | 一時停止 / やめる。走っている作業は最後まで走り、次を始めない |
| `kwb move ID --top` / `--last` / `--before ID` | 順番を入れ替える。待ちが空になるか `kwb auto` まで、手で決めた順になる |
| `kwb auto` | 自動の並べ方に戻す |
| `kwb cancel ID [--force]` | 取り消す。走っていればSIGTERMで止める。`--force` はSIGKILL |
| `kwb users` | 窓口の外でGPUにつながっているプロセス（分かる範囲） |
| `kwb holder [NAME [--remove \| -- CMD...]]` | 居座りの一覧、登録、外す（下の「居座り」） |
| `kwb serve NAME [--ready CMD] [--label] [--detach] -- CMD...` | サーバーを順番が来てから起こし、準備ができたら順番を返して居座りにする（下の「居座り」） |
| `kwb setup [--yes] [--lang ja]` / `kwb doctor` | 入れたあとの準備 / 何が足りないかを確かめる |
| `kwb NAME ...` | git と同じく、`kwb` の隣か PATH の `kwb-NAME` を起こす（`kwb comfy`、`kwb agents`） |

言語は `KAWARIBANKO_LANG`、`config.toml` の `lang`、ロケール（`LC_ALL`、`LC_MESSAGES`、`LANG`）の順で決まり、`ja` で始まらなければ英語になる。

## AIのエージェントが使うとき

- `--key` を付ける。同じ種類の作業の実績から見込みが出て、短い作業が先に回る。`--eta` を付けると、その回の見込みとして実績より優先し、過去の申告のずれで補正する
- 走り出したあとは、作業がログに出す進み具合（`45%` や `45/100`。tqdm、学習、レンダリングの多くが出す）から、その進む速さで残りを出す。初めての作業でも残りがわかる。進み具合を出さない作業は、前の実績から出す
- 端末でないところ（Claude Code の Bash など）から呼ぶと、`kwb run` と `kwb wait` と `kwb logs -f` は8分たったら作業を残したまま戻る（`0` で無制限）。終了コードは75。続きは `kwb wait ID`、ログは `kwb logs ID -f`。長いと分かっていれば最初から `--detach`
- 待っているあいだに止める（Ctrl-C、SIGTERM、SIGHUP）と取り消しになる。走り始めたあとに止めると、見るのをやめるだけで作業は続く
- 同じ作業を二重に並べたくなければ `--submit-id` に決まった印を渡す。同じ印なら同じ作業になる
- 取り消された作業は終了コード130。シグナルで終わった作業は128+N
- 作業のあと、走っていたあいだのいちばん低いときより VRAM が 1GB 以上増えたままなら、`kwb run` の終わりと `kwb show` に出る。登録のないサーバーが残っている印なので、そういうサーバーは `kwb serve` で起こす（登録された居座りに投げただけなら、その居座りはほかの作業の前に下ろされる）

### フック（Claude Code、Codex、Antigravity）

`kwb agents hook` は、AIのエージェントのシェルの道具に掛ける PreToolUse フック（中身は別の実行ファイル `kwb-agents`）。窓口を通さずにGPUの作業を始めようとすると、断って `kwb run` の使い方を返す。試したエージェント（Claude Code、Codex、Antigravity の Gemini）は、断られると自分で `kwb run` に包み直した。`kwb agents setup` が、見つかったエージェントそれぞれに入れる。

| エージェント | ファイル | 注意 |
|---|---|---|
| Claude Code | `~/.claude/settings.json`（`CLAUDE_CONFIG_DIR`） | 下のステータスラインも |
| Codex | `~/.codex/hooks.json`（`CODEX_HOME`） | 新しいフックは、Codex の `/hooks` で信頼するまで走らない |
| Antigravity（agy） | `~/.gemini/config/hooks.json` | 名前 `kawaribanko`、`run_command` に掛ける |

Claude Code と Codex に手で入れるなら:

```json
{
  "hooks": {
    "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "timeout": 10,
      "command": "[ -x \"$HOME/.cargo/bin/kwb-agents\" ] && \"$HOME/.cargo/bin/kwb-agents\" hook || true"}]}]
  }
}
```

ほかのフックがあるときは、`hooks` の中に足す。

- Codex は sandbox の中でコマンドを走らせ、そこからは窓口のソケットにつなげない。`kwb run` がそう言い、Codex は sandbox の外で走らせる承認を求めてくる。並べた作業はどのみち sandbox の外で走るので、それでよい

### Claude Code のステータスライン

`kwb agents line` は窓口を一行で出す（`kwb agents setup` が入れる。別のステータスラインがあれば触らない）。いつも見ている Claude Code の入力欄の下に、空くまでの残りが出る。

```text
GPU ComfyUI krea2 · 残り3分 · 待ち2
GPU 窓口の外で使用中 · 待ち1
GPU 一時停止中
GPU 空き
```

走っている作業が複数あるときは、いちばん早く終わるものを出す。デーモンが動いていなければ何も出さず、起こしもしない。0.8秒で答えがなければあきらめる。`~/.claude/settings.json` に入れる。

```json
{
  "statusLine": {
    "type": "command",
    "command": "[ -x \"$HOME/.cargo/bin/kwb-agents\" ] && \"$HOME/.cargo/bin/kwb-agents\" line || true",
    "refreshInterval": 5
  }
}
```

- 断るのは、Blenderのレンダリング（`-b`、`-f`、`-a`）、学習（`train*.py`、`torchrun`、`accelerate launch`、`ns-train`）、NVENCを使う ffmpeg、ComfyUIの `/prompt` へのPOST。この一覧は [`crates/agents/rules.toml`](crates/agents/rules.toml) にあり、`~/.config/kawaribanko/hook.toml` に同じ形で書けば足せる（`replace_defaults = true` で置き換え）。`kwb agents rules` で、いま効いている一覧と、自分のファイルが読めないときの理由が出る
- `kwb` で始まるコマンド、`blender --version` のような軽いもの、読めない入力は通す
- デーモンが動いていないときは何も断らない。窓口が止まっているあいだは邪魔をしない
- 名前で見ているだけなので、すり抜ける書き方はいくらでもある。守らせる仕組みではなく、忘れたときに思い出させるためのもの

## ComfyUIの生成

`kwb comfy` の中身は別の実行ファイル `kwb-comfy`。ComfyUIはいつも立っているサーバーなので、`kwb run curl ...` で包むと curl がすぐ終わり、生成は窓口の外で続いてしまう。`kwb comfy` は、ワークフローを投げてから自分の `prompt_id` が終わるまでを一つの作業にする。

- ワークフローは、ComfyUIの「Export (API)」で保存したもの。画面用の形は断る
- 投げる前に、ポートと印（`extra_data` の `kawaribanko`）をログに書く。投げた返事が来なかったときは、キューと履歴を印で探す。見つからなくても投げ直さない（同じ生成が二つ走るから）
- 生成のあいだは、ComfyUIの WebSocket（`/ws`）からステップの進みを受け、`kawaribanko: 進み 3/8（KSampler）、残り約5秒`（英語なら `kawaribanko: progress 3/8 (KSampler), about 5s left`）とログに書く。どの作業もこの行をログに書けば、窓口はそれを残りに使う。残りは2ステップ目からの速さで出す（1ステップ目にはモデルの読み込みが混じるから）。デーモンはこの行があれば、前の実績より優先して残りに使い、そこに同じ種類の前の回の「最後のステップのあと」（デコードと保存の時間。終わりにログに書く）を足す。WebSocket につながらなければ、進みなしで同じように動く
- 終わったら、書き出したファイルをログに出す
- 取り消すと、この生成だけをComfyUIのキューから外すか、走っていれば止め、キューを出るまで見届ける（30秒まで）。止めるときは `prompt_id` を添えるので、新しいComfyUIならほかの生成は止まらない。古いComfyUIはそのとき走っているものを止める
- ラベルの既定は `ComfyUI ワークフローの名前`、見込みの種類（`--key`）の既定は `comfy:ワークフローの名前`
- 終わってもモデルは下ろさない。同じComfyUIの次の生成は、読み込みなしですぐ走る。そのComfyUIを `ComfyUI ホスト:ポート` という居座りとして登録し、ほかの作業が始まる前に下ろさせる

## 居座り

GPUにモデルを載せたまま待つもの（ComfyUI、モデルを置いておくサーバーなど）を居座りと呼ぶ。作業を始める直前に、その作業が使わない居座りをすべて下ろす。レンダリングや学習は空いたVRAMで始まり、同じ居座りを使う作業が続くあいだは載せたままになる。

- `kwb holder 名前 -- 下ろすコマンド` で登録する。例: `kwb holder ollama -- ollama stop llama3`
- `kwb run --uses 名前` の作業の前では、その居座りは下ろさない
- 下ろすコマンドは作業のログに出る。失敗しても、1分たっても終わらなくても、作業は始める
- サーバーを起こすなら `kwb serve 名前 --ready 確かめるコマンド -- 起こすコマンド`。順番が来てから起こし、`--ready` のシェルのコマンドが成功するまで順番を持つ（1秒ごと、一回10秒まで。15分たっても準備ができなければ止める。`--ready` がなければ起こしてすぐ返す）。準備ができる前に終わったら、終了コードが0でも失敗になる。準備ができたら順番を返し、その名前の居座りになる。下ろし方はサーバーを止めること（SIGTERM、30秒で止まらなければ SIGKILL）なので、下ろすコマンドを知らないサーバーでもよい。例: `kwb serve tts --ready 'curl -sf http://127.0.0.1:8088/health' -- uv run python -m tts_server --port 8088`
  - 起きているあいだは順番を持たない。`kwb status` に「居座り」として出る。サーバーが自分で終われば居座りから外れる
  - 同じ名前のサーバーは一つだけ。`kwb holder` で登録した名前も使えず、起きているサーバーの名前を `kwb holder` で変えたり外したりもできない。止められたあと、起こし直すのは使う側（もう一度 `kwb serve`）
  - `kwb serve` で起こしたComfyUIに `kwb comfy` で投げるときは `--uses 名前` を付ける。付けないと、投げる前にそのComfyUIが止められる
  - `--after サーバーの番号` の作業は、サーバーが起きたら始まる。見込みは前に起きるまでにかかった時間で出す
  - `kwb run` の中から `setsid nohup ... &` でサーバーを切り離すと、監督は子孫が終わるまで待つので、その作業は順番を持ったまま終わらない。だから `kwb serve` を使う
- `kwb comfy` は自分のComfyUIを登録する。その下ろし方は、`/free` を送ってVRAMが減らなくなるのを待つ（15秒まで。何も載っていなければ約1.5秒）。そのComfyUIでほかの生成が走っているか待っているときは `/free` しない
- 登録はTCPの窓口からはできない（デーモンが走らせるコマンドになるから）

## 決まりごと

- 一度に走るのは一つ。`--light` の作業どうしだけ、2つまで並べる
- 自動の並べ方は、待ちすぎた作業が古い順、次に見込みのある作業が短い順、最後に見込みの分からない作業が来た順。待ちすぎは10分か、その作業の見込みの3倍の長いほう。1分の作業の前に2時間の作業が戻ってくることはなく、長い作業も待たされ続けはしない
- 依存待ち（`--after`）の重い作業より後ろの作業は追い越さない。その作業が待っている前提の作業だけを先に通す
- 窓口が順番を出していないのに、GPUの消費電力が上限の20%以上の計測が5回（5秒）続いたら、窓口の外の作業とみなして次を始めない。10回静かになったら戻す。使用率が読めなければ始めない
  - 使用率ではなく消費電力で見る。ブラウザや軽いゲームの描画は、GPUが低いクロックのまま使用率だけ30〜70%に上がるが、電力は上限の数%にとどまる。レンダリング、学習、生成は上限の20%を大きく超える
  - ゲームのように人がその場で触っている作業は守らない。重ねてAIの作業が始まってもよい。消費電力が読めないGPUでは、使用率で同じ線を見る
- 窓口の外の判定は、窓口の作業が何も走っていないときだけする。自分たちの作業の負荷の下では、ほかの人の使用を見分けられないから。順番が詰まっているあいだに手でGPUを使いたいときは、窓の一時停止を押す（走っている作業は最後まで走り、次は始まらない）
- 作業が終わったら、そのプロセスが消えたあとに始まった計測を一回だけ見て、静かなら次の作業を始める（待ちは2〜3秒）。消費電力が上限の20%以上なら、作業が外で続けている仕事（追いかけていただけのコンテナの学習など）があるとみて始めず、そのまま続けば窓口の外の使用になる。捕まるのは、その一回のときにもう電力が出ている仕事だけ。サーバーに生成を送ってすぐ終わる作業は、サーバーがモデルを読んでいるあいだ電力が低いので捕まらない

## 作業の見張り方

- 作業は監督のプロセス（`kwb __shim`）の下で走る。監督は印（`KAWARIBANKO_JOB`）を持ち続け、親を失った子孫を引き取り（子の刈り取り役、subreaper）、子孫が一つ残らず終わってから終了コードをファイルに書いて終わる
- コマンドが先に終わり、それが起こしたプロセスだけが残っているときは、`kwb status` にそう出し、`kwb show` に残っているプロセスを出す。そのあいだGPUが10分（`KAWARIBANKO_LEFT_QUIET` 秒）静かで、残ったプロセスのCPUも平均で一つのコアの5%未満なら、残ったプロセスは止めずに置いて順番を返す（待っているだけのランナーや接続。前処理のようにCPUを使っているあいだは返さない。CPUもほとんど使わずに待つ段階や、Windows側のプロセスの仕事は見分けられない）。置いたプロセスは理由の欄に残る。作業の結果はコマンドの終了コード、かかった時間はコマンドが終わるまで。置いたプロセスがあとでGPUを使えば、窓口の外の使用になる
- 印を持つプロセスは、別のセッションやプロセスグループに移っても見つける。`env -i` で印を消した子も、監督が生きているあいだは順番を持つ
- デーモンが落ちて起き直しても、走っていた作業を引き継ぎ、終わった作業の終了コードを監督のファイルから読む
- 取り消しは、作業が残っているあいだ見回りのたびに送り直す。送る前に pidfd で相手を固定し、印か起動時刻で本人か確かめる
- Windowsのプログラム（`blender.exe` のように `.exe` で終わるもの）は、監督が `kwb-winrun.exe` を通して走らせる。手伝いは自分ごと Job Object に入ってからプログラムを起こすので、プログラムが起こしたプロセスもその中に入る。手伝いは中のプロセスが全部終わるまで待ち、プログラムの終了コードで終わる。取り消しで手伝いが止まると、Job Object が閉じて中のプロセスがまとめて止まる
  - 手伝いがないと、監督にはWSLの側しか見えず、Blenderが起こしたプロセスを待つことも止めることもできない。そのときはログにそう書いて、そのまま走らせる
  - プログラムそのものは、監督がWSLの側（作業のフォルダとPATH）で探して、Windowsのパスに直してから手伝いに渡す。引数のパスはそのままWindowsのプログラムに渡るので、WSLのパスは `wslpath -w` で直して渡す

`kwb-winrun.exe` は Windows の cargo で作り（`<you>` は WSL のユーザー名、`kawaribanko` はこのリポジトリを置いた場所）、`kwb` と同じ場所（`~/.cargo/bin`）か PATH の通ったところに置く。

```bat
set CARGO_TARGET_DIR=%USERPROFILE%\.kawaribanko-build
cargo build --release --manifest-path \\wsl.localhost\Ubuntu\home\<you>\kawaribanko\crates\winrun\Cargo.toml
copy %USERPROFILE%\.kawaribanko-build\release\kwb-winrun.exe \\wsl.localhost\Ubuntu\home\<you>\.cargo\bin\
```

## Windowsの窓

Windowsのデスクトップに置く小さな窓。走っている作業を一本ずつ帯で出し（それぞれの進み具合と残り。残りは1分を切ると秒で出す）、その下に待っている順、GPU、VRAM、CPU、RAM を出す。ヘッダーのボタンは一時停止、設定、畳むの三つ。行の右の持ち手をドラッグして順番を入れ替える。畳むとヘッダーだけになり、いちばん早く終わる作業の帯の塗りがそのままヘッダーに描かれる（何も走れないときは、その理由が出る）。切り替えに動きはつけない。形は `design/widget.html`。設定は歯車から開き、いちばん上の「‹ 設定」の行で戻る。中身は背景の透明度、いつも手前、ログインで起こす、自動の並べ方に戻すボタンがある。ログインで起こすは、最初に起こしたときにオンになる（設定で切れば、そのまま切れている）。

窓はタスクトレイに住み、タスクバーには出ない。トレイのアイコンの点の形と色で、走っている（GPUが空くまでの分数を橙の数字で。100分からは「2h」のように時間で。残りの分からない作業があれば橙の円）、待ちだけ（橙の輪）、一時停止（橙の二本）、窓口の外で使用中（白の !）、空き（明るい灰の小さな円）、つながっていない（灰の輪）がわかる。右クリックのメニューは「表示」「一時停止」「終了」。

置き方は二つあり、設定の「置き方」で切り替える（既定はトレイから出す）。

- トレイから出す: 起こしても窓は出ない。アイコンを左クリックすると、Windows のクイック設定や通知と同じように、タスクバーの縁から滑り出てくる（約270msで、終わりにゆっくり止まる）。もう一度アイコンを押すか、ほかの所をクリックすると、タスクバーの側へ滑って引っ込む（約170msで、だんだん速く）。置く場所も Windows に合わせ、タスクバーと画面の端から12px離す。タスクバーが左か右なら画面の下に、下か上ならアイコンの上（下）に出る。タスクバーの側は、作業領域が画面から欠けている辺で決める（自動で隠れるタスクバーなら、アイコンにいちばん近い辺）。出たあとヘッダーをつかんで動かすと浮いた窓になり、ほかの所をクリックしても引っ込まない。浮いているあいだはヘッダーに × が出て、それかトレイのアイコンでしまう。浮いた窓は、デスクトップに置くときと同じく画面の端や角に吸い付き、設定を開いたり畳んだりしてもその場所に残る。次に出すときは、またタスクバーの横に出る。全画面のウィンドウばかりで、置いておく隙間がない人向け
- デスクトップに置く: 左クリックで窓を出し入れし、置いた場所に残る。ヘッダーをつかんで動かし、画面の端や角（タスクバーを除いた作業領域）に16px以内まで近づけると、ドラッグの途中でもそこに吸い付く（さらに引けば離れる）。吸い付いた辺の側は角丸をやめ、端とのあいだにすき間を出さない。右か下の端に吸い付いているあいだは、畳んだり設定を開いたりしても、その端から離れない

知らせは、詰まって人の手が要るときだけ Windows の通知で出す。窓口の外でGPUが使われて待ちが3分以上止まったとき、一時停止したまま待ちが10分以上止まったとき、走っている作業が見込みの2倍かつ5分以上を超えたとき。それぞれ続いているあいだに一度だけ。作業が始まった、終わったは知らせない。窓が勝手に出てくることはない。通知に「kawaribanko」の名前とアイコンを出すため、最初の通知のときに `HKCU\Software\Classes\AppUserModelId\local.kawaribanko.widget` を書く。

Alt+F4 では窓を隠すだけで、窓口とのつながりは残る。二つ目を起こすと、一つ目の窓が出る。

窓は起動、終了、panic を `%LOCALAPPDATA%\kawaribanko\widget.log` に書く。画面を持たない作りなので、落ちた理由はここにしか残らない。終了を書かずに消えたときは、次の起動でそう書く。256KB を超えると `widget.old.log` に移す。

窓は `wsl.exe -e sh -lc "exec kwb feed"` を一本走らせ、その標準入出力の JSON 行でデーモンと話す。なので WSL 側に `kwb` を入れておく。TCP の窓口も秘密の写しも使わない。CPU と RAM は窓が Windows 側で読む。

ふつうは Releases のインストーラーで入れる。自分でビルドするなら Windows の cargo で（Rust 1.95 以上、WebView2）。WSL の `kwb` を入れ替えたら、動いているデーモンも `kwb daemon` を止めて起こし直す（古いデーモンは束での移動を受けない）。

```bat
set CARGO_TARGET_DIR=%USERPROFILE%\.kawaribanko-build
cargo build --release --manifest-path \\wsl.localhost\Ubuntu\home\<you>\kawaribanko\crates\widget\Cargo.toml
%USERPROFILE%\.kawaribanko-build\release\kawaribanko.exe
```

`KAWARIBANKO_FEED` に JSON の単語の並びを入れると、`kwb feed` を起こすコマンドを変えられる（試し用のデーモンにつなぐときなど）。

## 置き場所と安全

- 状態は `~/.local/state/kawaribanko/`（SQLite、ログ、秘密、CLI用のソケット）。所有者だけが開けるフォルダ（0700）で、`KAWARIBANKO_HOME` で変えられる
- CLIは、状態フォルダの中のUnixソケット `sock` で窓口と話す。ほかのユーザーやほかのサービスに秘密や作業の環境変数を渡すことがない
- TCPの窓口 `127.0.0.1:7419` は既定では開かない。Windowsの窓は使わない（`KAWARIBANKO_TCP=1` で開く、`KAWARIBANKO_PORT` で番号を変える）。どちらの窓口も、状態フォルダの `token` の値を `X-Kawaribanko` ヘッダーで求め、`Origin` や `Sec-Fetch-*` の付いたブラウザからの要求は断る。TCPの窓口では作業を並べられない（見ることと、本人のボタンだけ）
- 作業の環境変数（APIキーが入り得る）は、作業を起動した時点で、または取り消した時点でデータベースから消す
- 自動で起こすデーモンには、呼んだ側の環境変数を渡さない（`HOME`、`PATH`、`KAWARIBANKO_*` など必要なものだけ）
- デーモンは1ユーザーに1つ。環境によらず `~/.local/state/kawaribanko.lock` を握る
- 作業は呼んだ人の umask で走る（デーモン自身の 077 ではない）
- `daemon.log` は10MBを超えると、次に起こすとき `daemon.log.1` に回す
- 終わってから14日たった作業のログは消す。nvidia-smi は毎回起動せず、一つを動かしたまま毎秒読ませる。それが固まっても作業の見張りは止まらず、GPUは「測れない」になり、起動し直す

テストや調整用の環境変数

| 変数 | 意味 |
|---|---|
| `KAWARIBANKO_TICK` | 見回りの間隔（秒、既定1） |
| `KAWARIBANKO_HIGH` / `_STOP_AFTER` / `_RESUME_AFTER` | 窓口の外の判定（消費電力の上限に対する%、続けて何回で止めるか、何回静かなら戻すか。既定は 20 / 5 / 10） |
| `KAWARIBANKO_FAKE_GPU` | nvidia-smi の代わりに読むファイル（テスト用。自動で起こすデーモンには渡さない） |
| `KAWARIBANKO_LOCK` | ロックの場所（テスト用。自動で起こすデーモンには渡さない） |
| `KAWARIBANKO_STALE` | GPUの読みが何秒更新されなければ「測れない」にするか（既定10） |
| `KAWARIBANKO_TCP` | `1` でTCPの窓口を開く |
| `KAWARIBANKO_WHO` / `KAWARIBANKO_SESSION` | 表示に出す「誰が」 |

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

## まだないもの

ほかのPCへの割り振り、軽い作業の山の実測、NVIDIA以外のGPU、WSLのないWindows、x86_64以外の配布物。

## ライセンス

MIT
