# `muse-ops inmu-route`（inmu ルーター）

日本語プロンプトを **Engramer メモリ**（純 Rust 実装）で解決し、メモリに登録された定型フレーズならサーバー無しで即答、未登録・一般発話なら **llama.cpp OpenAI 互換サーバー**（例: `gemma4-atmos-sft`）へフォールバックするサブコマンドです。定型フレーズ応答用の Engramer メモリと、一般雑談・ロールプレイ応答用のローカル LLM フォールバックを分離ルーティングします。

- 一般雑談・未登録フレーズ → ローカル LLM フォールバック（例: `gemma4-atmos-sft`）
- メモリ登録済みの定型フレーズ → Engramer 外付けメモリ
- 命名について: サブコマンド名 `inmu-route`、機能 ID `inmu_route`、`--mode gay`、JSON の `route: "gay"` / `fallback_reason: "mode_gay"` は既存スクリプト・テストとの後方互換のための識別子です。`gay` はフォールバック LLM 強制モードの識別子を意味します。
- 学習で混ぜず、実行時のルーティングだけで分離する
- 本番バイナリは Rust のみで動作（Python 実行時依存なし、メモリは事前エクスポート済み JSON を読む）

## セットアップ

メモリ JSON・`tokenizer.json`（任意でゴールデン JSON）を既定ディレクトリへ置きます。

```bash
install -d ~/.local/share/muse-ops/inmu-route
cp <dataset>/engram_chat_v3/engram_router_memory.json \
   ~/.local/share/muse-ops/inmu-route/engram_router_memory.json
cp <dataset>/tokenizer/gemma4-12b/tokenizer.json \
   ~/.local/share/muse-ops/inmu-route/tokenizer.json
# 検証用（任意。テストはこれがあると golden 全体を実行する）
cp <dataset>/engram_chat_v3/engram_router_golden.json \
   ~/.local/share/muse-ops/inmu-route/engram_router_golden.json
```

既定パスはすべて `~` を `$HOME` で展開します。CLI フラグ > 環境変数 > 既定の順で解決されます。

| 設定 | CLI フラグ | 環境変数 | 既定値 |
|---|---|---|---|
| メモリ JSON | `--memory <JSON>` | `MUSE_INMU_MEMORY` | `~/.local/share/muse-ops/inmu-route/engram_router_memory.json` |
| トークナイザ | `--tokenizer <tokenizer.json>` | `MUSE_INMU_TOKENIZER` | `~/.local/share/muse-ops/inmu-route/tokenizer.json` |
| フォールバック URL | `--base-url <URL>` | `MUSE_INMU_BASE_URL` | `http://127.0.0.1:8123` |
| フォールバック model | `--model <MODEL>` | `MUSE_INMU_MODEL` | `gemma4-atmos-sft` |
| 最大生成トークン数 | `--max-tokens <N>` | — | `128` |
| フォールバック timeout 秒 | `--timeout-secs <SECS>` | `MUSE_INMU_TIMEOUT_SECS` | `120` |
| ルーティング mode | `--mode auto\|engramer\|gay` | — | `auto` |

チャットテンプレートはメモリ構築時と完全一致する固定形式を使うため、`chat_template.jinja` の指定は不要です（メモリ構築時の apply_chat_template 出力と同じく、thinking 無効時の空 thought channel を含みます）。

## 使い方

```bash
# 通常出力: 回答テキストのみ
muse-ops inmu-route ask "114514の読み方教えて"

# JSON 出力: 1 行の JSON のみ
muse-ops inmu-route ask "114514の読み方教えて" --json
# => {"route":"engramer","answer":"いいよ、こいよ","prompt":"114514の読み方教えて","engramer_tokens":[...],"engramer_hit":true,"fallback_used":false}

# Engramer のみ（サーバー不要。未ヒット時は answer="" / engramer_hit=false）
muse-ops inmu-route ask "114514の読み方教えて" --mode engramer --json

# フォールバック LLM を直接使う（テスト・切り分け用）
muse-ops inmu-route ask "朝のあいさつは？" --mode gay --base-url http://127.0.0.1:8123 --json

# 診断ログを stderr へ
muse-ops inmu-route ask "114514の読み方教えて" --verbose --json
```

`muse-ops inmu-route --help` / `muse-ops inmu-route ask --help` に実例と全フラグを表示します。

### 出力

正常時の JSON フィールド:

| フィールド | 型 | 意味 |
|---|---|---|
| `route` | `"engramer"` \| `"gay"` | 実際に回答を生成した経路 |
| `answer` | string | 回答テキスト |
| `prompt` | string | 入力プロンプト |
| `engramer_tokens` | number[] | Engramer が貪欲生成した回答トークン ID（stop token は含まない）。フォールバック時は `[]` |
| `engramer_hit` | bool | 最長 suffix lookup がメモリにヒットしたか |
| `fallback_used` | bool | llama.cpp フォールバックを呼んだか |
| `fallback_reason` | string（任意） | `mode_gay` / `engramer_miss` |
| `error` | string（任意） | エラー時のみ。HTTP エラー・タイムアウト・ファイル不正など |

エラー時は非ゼロ終了（通常は exit 1）し、`--json` では `error` を含む JSON を stdout に出します。`--mode gay` ではメモリ・トークナイザを読みません。

## ルーティング仕様

1. 入力をチャットプロンプト文字列に整形する（メモリ構築時と同一）:

   ```text
   <bos><|turn>user\n{prompt}<turn|>\n<|turn>model\n<|channel>thought\n<channel|>
   ```

2. `tokenizer.json` で `add_special_tokens=false` 相当でトークン化する（Rust `tokenizers` クレート。`EncodeOptions::no_specials()`）。
3. メモリの最長 suffix lookup: 長さ `min(max_order, len(ids))` から `min_order` まで降順に試し、最初に一致した context の candidate 列を返す。
4. 貪欲生成: candidate のうち `weight` が最大の token を選び、ids 末尾へ追加。candidate が空になったら終了。選んだ token が `stop_token_ids` に含まれる場合はそれを出力に含めず終了。`--max-tokens` に達しても終了。
5. 生成した token 列を特殊トークン除外でデトークン化し、回答とする（`--mode` が `auto`/`engramer` で初回 lookup ヒット時）。
6. `auto` で初回 lookup がヒットしない場合、または `--mode gay` の場合は llama.cpp サーバーへフォールバックする。`--mode engramer` はフォールバックせず、未ヒットを `engramer_hit=false` / `answer=""` として返す。

### メモリ JSON 形式

```json
{
  "version": 1,
  "min_order": 12,
  "max_order": 32,
  "stop_token_ids": [106],
  "contexts": [[2, 105, "..."], "..."],
  "candidates": [[[8591, 15.421084]], "..."]
}
```

- `contexts` と `candidates` は同順・同数。各 context は長さ `min_order`〜`max_order` の token ID 列（padding なし）。
- 各 candidate 列は `[token_id, weight]` の配列で、weight 降順を想定（実装は最大 weight を選択、同値は先頭優先）。
- `version` は `1` のみ対応。`contexts`/`candidates` 件数不一致や順序範囲不正は明示エラー。
- 読み込み時に `HashMap<Vec<u32>, usize>` の索引を構築するため、起動ごとにファイル全体をパースする。v3（18.65MB / 139,176 contexts）でも 1 回の CLI 起動で実用的な時間・メモリで動作することを確認済み（下記「性能」参照）。

### フォールバック HTTP 仕様

`POST {base_url}/v1/chat/completions` に以下を送ります。

```json
{
  "model": "gemma4-atmos-sft",
  "messages": [{"role": "user", "content": "<prompt>"}],
  "max_tokens": 128,
  "stream": false
}
```

`choices[0].message.content` を回答として返します。非 2xx HTTP、接続失敗、タイムアウト、JSON/フィールド欠落は明確なエラーメッセージ付きの非ゼロ終了になります。

### llama-server の起動例

```bash
llama-server \
  -m /path/to/gemma-4-12b-q8.gguf \
  --lora /path/to/style-lora.gguf \
  --alias gemma4-atmos-sft \
  --host 127.0.0.1 --port 8123
```

`--base-url`（または `MUSE_INMU_BASE_URL`）を `http://127.0.0.1:8123` に合わせ、`--model` はサーバーの alias（既定 `gemma4-atmos-sft`）を指定します。

## 機能トグル

`muse-ops features` のカタログに `inmu_route` を追加しています（カテゴリ `integration`、既定無効の opt-in、`full` プロファイルに含む、`core`/`minimal` には含まない）。有効化するには `muse-ops features enable inmu_route` または `muse-ops features apply-profile full` を実行します。無効時は他サブコマンド同様に stderr へ理由と有効化コマンドを出して **exit 3** で終了します。

```bash
muse-ops features disable inmu_route
muse-ops features enable inmu_route
muse-ops features is-enabled inmu_route
```

## 検証とテスト

```bash
# 全テスト（データセット未配置の環境では golden 系テストは skip 表示で PASS）
cargo test

# データセットを指定して golden 全件（v3: inmu 1749 + general 50）を in-process 検証
MUSE_INMU_ROUTE_TEST_DATA=<v3 dataset dir> cargo test --release --bin muse-ops golden -- --nocapture
# => golden ok: inmu 1749/1749 matched, general 0/50 hits

# 旧 v2 golden（inmu 500 + general 30）
MUSE_INMU_ROUTE_TEST_DATA=<v2 dataset dir> cargo test --release --bin muse-ops golden -- --nocapture
# => golden ok: inmu 500/500 matched, general 0/30 hits

# 実バイナリを 1 件ずつ起動するフル CLI 検証（重いので opt-in）
MUSE_INMU_FULL_GOLDEN=1 MUSE_INMU_ROUTE_TEST_DATA=<v3 dataset dir> \
  cargo test --release --test inmu_route full_golden_cli_through_binary -- --nocapture
```

データセットディレクトリには `tokenizer.json`、`engram_router_memory.json`、`engram_router_golden.json` を置くか、シンボリックリンクします。未指定時は `~/.local/share/muse-ops/inmu-route/` を探索します。

フォールバック経路はローカルのモック HTTP サーバー（Rust 標準ライブラリの `TcpListener`）でリクエスト内容、レスポンス処理、HTTP エラー、タイムアウト、不正レスポンスを結合テストしています。

## 性能（参考実測）

release ビルド・v3 メモリ（18,649,934 bytes / 139,176 contexts）・既定パスで、`--verbose` により内訳を計測した一例です（マシン負荷により変動）。

| 項目 | 実測 |
|---|---|
| トークナイザ読み込み（`tokenizer.json` 32MB） | 約 1,105 ms |
| メモリ JSON 読み込み + 索引構築（18.65MB / 139,176 contexts） | 約 82 ms |
| プロンプトのトークン化（23 tokens） | 約 0.1 ms |
| 最長 suffix lookup + 貪欲生成（6 tokens） | 0.1 ms 未満 |
| 1 回の `ask` 合計（プロセス起動含む wall time） | 約 1.22 s |
| 最大 RSS（Engramer 経路） | 約 236 MB |
| `--mode gay`（トークナイザ・メモリ非ロード） | 10 ms 未満 / 約 7 MB |

起動時間・メモリの大半はトークナイザ（26 万語彙・約 51 万 merges）の読み込みが占めます。Engramer のメモリ読み込みと検索自体は軽量です（139k contexts で 100ms 未満）。1 回の質問ごとにプロセス起動する CLI として約 1 秒台で応答するため実用範囲と判断しています。

### ゴールデン検証実績

- v3 ゴールデン: inmu **1749/1749 完全一致**、general **0/50 ヒット**（release in-process 全件テスト、および実バイナリを 1749 回起動する `MUSE_INMU_FULL_GOLDEN=1` 検証の両方で一致）。
- v2 ゴールデン: inmu **500/500 完全一致**、general **0/30 ヒット**（release in-process 全件テスト）。
- `chat_ids` は全ケースでゴールデンと完全一致（チャットテンプレート + トークン化の検証を全件で実施）。

## 既知の制約

- Engramer メモリは登録済みフレーズ（v2: 500 件、v3: 1749 件 = 500 件 + 言い回しテンプレート 1249 件）のみに応答する。未登録の inmu 発言や言い回しはメモリにヒットせず、`auto` では llama.cpp フォールバックへ送られる。完全な意味理解・汎化は行わない。
- 一般発話（ゴールデン general）はヒットしないことを確認済みで、`auto` ではフォールバックへ進む。フォールバック先サーバーが未起動ならエラー終了する。
- `--mode engramer` はフォールバックを行わず、未ヒット時は空回答（`engramer_hit=false`）を返す。
- 起動ごとにメモリ JSON（v3 で 18.65MB）とトークナイザ（32MB）を読み込む。常駐サーバーではなく 1 回の問い合わせで終了する CLI のため、起動に約 1 秒台・最大 RSS 約 236MB を要する（上記「性能」参照）。
- ストリーミング出力には未対応（回答を一括で返す）。
- メモリの学習・更新・エクスポートは本コマンドの範囲外（既存データを読み取り専用で使う）。
