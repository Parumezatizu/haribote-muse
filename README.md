# Haribote Muse

Hermes Agent を窓口とし、T3 Code へのリポジトリ作業委託・進捗監視・死活監視・閉域網ポート転送・Discord Bot プロフィール同期を行うための運用ツール群です。任意の長期記憶デーモン（例: `babelea-memory-consolidator`）と組み合わせた常駐運用にも対応します。

## 前提条件（固定前提と環境要件）

このリポジトリは別の Linux 環境でも環境変数・CLI 引数で動作するよう設定を外部化していますが、サブコマンドごとに以下の外部前提を持ちます。

- **OS / サービス管理**: `service-watch` は Linux の `systemd --user`（`systemctl --user is-active`）を前提とします。コマンドパス自体は `SYSTEMCTL_BIN` / `--systemctl-bin` で差し替え可能です。
- **T3 Code CLI**: `thread-watch` は `t3 thread show <id> --json --messages 10` を実行できる T3 Code CLI を前提とします。
- **Hermes Agent**: `thread-watch` の自動停止（`JOB_ID` 指定時）は `hermes cron pause <job_id>` を、`discord-profile` は Hermes の `state.db`（SQLite、`sessions` / `messages` テーブル）と `config.yaml` のスキーマを前提とします。
- **Discord Application API**: `discord-profile` は `PATCH <DISCORD_API_BASE>/applications/@me`（`Authorization: Bot <token>`）を呼び出します。エンドポイントと `User-Agent` は環境変数/引数で上書きできます。
- **OpenCode Go usage API（任意）**: `discord-profile` は `OPENCODE_GO_API_KEY` が設定されている場合のみ `OPENCODE_USAGE_URL`（既定 `https://opencode.ai/zen/go/v1/usage`）へ問い合わせます。未設定または別プロバイダ運用時は usage 行を省略して動作します。
- **Tailscale / オーバーレイネットワーク（任意）**: `tailnet-forward` 自体は任意の listen IP に bind する汎用 TCP forwarder です。`systemd/t3-tailnet-forward.service.example` では例として `tailscaled.service` への順序依存を含めています。

## 構成

- **入口**: Discord DM → Hermes Gateway（受付・即答・タスク振り分け・承認仲介）
- **実行**: T3 Code threads（リポジトリ作業） / Hermes `delegate_task`（非開発タスク）
- **記憶（任意）**: `babelea-memory-consolidator` 等の外部長期記憶デーモン（Tier 1 SSOT / Tier 2 episodes / Tier 3 thread history）。エージェント固有の対話設定は Hermes 内蔵メモリに分離
- **監視・中継**: Rust バイナリ `muse-ops`（`thread-watch` / `thread-watch-ensure` / `thread-watch-gc` / `service-watch` / `error-watch` / `tailnet-forward` / `secret-drop` / `discord-profile` / `task` / `todo` / `event` / `inbox` / `verify-thread` / `capacity` / `stats` / `mcp` / `sanitize-check` / `inmu-route` / `features`）
- **機能選択（Features）**: 実装済み全機能を `muse-ops features` と `~/.config/muse-ops/features.json` で取捨選択できる（既定 16 機能は有効、新規の `secret_drop` / `inmu_route` は既定で無効の opt-in）。詳細は [`docs/FEATURES.md`](docs/FEATURES.md)
- **外部公開なし**: daemon は loopback、遠隔アクセスは Tailscale 等の閉域網限定（詳細は `docs/architecture.md`）

## 機能選択（Features）・プロファイル・クイックスタート

既定 16 機能は有効で、新規の `secret_drop` / `inmu_route` は既定で無効（opt-in）です。`muse-ops features` で必要なものだけを有効化できます（`full` プロファイルまたは `config/features.example.json` で全 18 機能を有効化できます）。全機能の目的・対応コマンド/フック・依存・既定値・無効化時の挙動は [`docs/FEATURES.md`](docs/FEATURES.md)、公開前の確認項目は [`docs/RELEASE_CHECKLIST.md`](docs/RELEASE_CHECKLIST.md)、設定例は [`config/features.example.json`](config/features.example.json) を参照してください。
リリース用の日付別変更履歴は [`CHANGELOG.md`](CHANGELOG.md) を参照してください。

### クイックスタート

```bash
cargo build --release
install -Dm755 target/release/muse-ops ~/.local/bin/muse-ops

# 設定なし = 既定 16 機能が有効（新規 opt-in 2 機能は無効）。必要に応じてプロファイルを適用する
muse-ops features list                    # 機能一覧（--json で機械可読）
muse-ops features apply-profile minimal   # minimal | core | full
muse-ops features enable thread_watch     # 個別トグル（冪等、依存は自動有効化）
muse-ops features disable discord_profile # 依存機能が有効な間は拒否される
muse-ops features status                  # 現在の有効/無効サマリ
muse-ops features is-enabled capacity     # exit 0=enabled / 1=disabled / 2=unknown
```

### プロファイル

| プロファイル | 含まれる機能 | 用途 |
|---|---|---|
| `minimal` | `sanitize_check`, `task_store` | 公開前検査とタスク保存だけの最小構成 |
| `core` | `minimal` + `todo`, `event_inbox`, `thread_watch`, `thread_watch_auto`, `thread_watch_gc`, `inbox_wake`, `error_watch`, `service_watch`, `verify_thread`, `capacity`, `stats`, `mcp_server` | T3 監視・受信箱・plugin wake・MCP stdio サーバーまでの標準構成（Discord profile / tailnet forward / secret-drop / inmu-route なし） |
| `full` | 全 18 機能 | 全機能を有効化（opt-in の `secret_drop` / `inmu_route` も含む） |

### 公開機能一覧（概要）

| カテゴリ | 機能 ID | 主な入口 |
|---|---|---|
| core | `task_store`, `todo`, `event_inbox` | `muse-ops task` / `todo` / `event`・`inbox`、Discord `/todo` |
| watcher | `thread_watch`, `thread_watch_auto`, `thread_watch_gc`, `inbox_wake`, `error_watch`, `service_watch` | `thread-watch*` / `error-watch` / `service-watch`、plugin フック、cron ラッパー |
| verification | `verify_thread`, `sanitize_check` | `verify-thread` / `sanitize-check` |
| operations | `capacity`, `stats` | `capacity` / `stats` |
| integration | `discord_profile`, `tailnet_forward`, `mcp_server`, `secret_drop`（既定無効）, `inmu_route`（既定無効） | `discord-profile` + hook、`tailnet-forward` + systemd 例、`mcp`、`secret-drop`、`inmu-route` |

### 無効化時の挙動

- 無効な機能の CLI を直接実行すると、理由と有効化コマンドを stderr に出して **exit 3** で終了します（`muse-ops features` 自体は常に利用可能）。
- 自動処理はスキップします: cron ラッパー `scripts/muse-ops-*.sh` は無出力・exit 0、Hermes plugin は無効なフック/コマンド（`post_tool_call`、背景 inbox wake、`/todo`）を登録せず実行時も skip、`hooks/discord-profile-sync` は `discord_profile` 無効時に起動しません。
- 依存関係は `features enable` で自動有効化、`features disable` では依存先が有効な間はエラーになります。
- 設定パスは `--features-file <path>` > 環境変数 `MUSE_OPS_FEATURES_FILE` > `~/.config/muse-ops/features.json` の順で解決します（plugin は settings の `features_file` も参照）。

### 選んだ機能だけ入れる導入手順の例

```bash
# 例: minimal から始めて、T3 監視と /todo だけ足す
muse-ops features apply-profile minimal
muse-ops features enable thread_watch
muse-ops features enable todo          # task_store は既に有効
muse-ops features list

# plugin は thread_watch_auto / inbox_wake / todo を使う場合のみ配置
scripts/install-t3-thread-watch-plugin.sh install
# discord_profile を使う場合のみ hook とラッパーを配置
#   cp -a hooks/discord-profile-sync ~/.hermes/hooks/
#   cp scripts/muse-ops-discord-profile*.sh ~/.hermes/scripts/
# tailnet_forward を使う場合のみ systemd unit を配置
#   cp systemd/t3-tailnet-forward.service.example ~/.config/systemd/user/t3-tailnet-forward.service
# cron ラッパーは使う機能のものだけ ~/.hermes/scripts/ へ配置
```

## ディレクトリ

```
Cargo.toml / Cargo.lock              Rust crate（バイナリ名 muse-ops）
src/                                 Rust 実装（機能カタログ/トグルは src/features.rs）
tests/                               結合テスト（cli.rs / features.rs / mcp.rs / secret_drop.rs / inmu_route.rs / discord_profile.rs / todo.rs / task_store.rs / error_watch.rs 他）
tests/plugin/                        plugin / hook の Python 単体テスト
scripts/muse-ops-thread-watch.sh     Hermes cron 用の薄いラッパー（features 尊重）
scripts/muse-ops-service-watch.sh    Hermes cron 用の薄いラッパー（features 尊重）
scripts/muse-ops-error-watch.sh      Hermes cron 用の薄いラッパー（features 尊重）
scripts/muse-ops-discord-profile.sh        Hermes cron 用の薄いラッパー（features 尊重）
scripts/muse-ops-discord-profile-usage.sh  1分毎 usage 更新用の薄いラッパー（features 尊重）
scripts/install-t3-thread-watch-plugin.sh  plugin の安全な install / rollback ヘルパー
hooks/discord-profile-sync/                Hermes Gateway Event Hook（ctx/model 即時同期、features 尊重）
plugins/t3-thread-watch/                   Hermes Plugin（watcher自動登録 + 受信箱wake + /todo、features 尊重）
systemd/*.service.example                  systemd user unit テンプレート
config/.env.example                        環境変数の名前だけのサンプル
config/features.example.json               機能設定サンプル
docs/architecture.md                       全体アーキテクチャ
docs/FEATURES.md                           全機能カタログ・プロファイル・トグル仕様
docs/INMU_ROUTE.md                         inmu-route の仕様・セットアップ・llama-server 例
docs/RELEASE_CHECKLIST.md                  公開機能チェックリストと検証手順
DECISIONS.md                               設計判断の記録（secret-drop の Vault 連携など）
skills/                                    Hermes 用スキル
```

## ビルドと配置

```bash
cargo test
cargo build --release
install -Dm755 target/release/muse-ops ~/.local/bin/muse-ops
```

ラッパースクリプト（`scripts/*.sh`）は以下の優先順位で `muse-ops` バイナリを解決します:
1. `MUSE_OPS_BIN` 環境変数
2. `PATH` 上の `muse-ops`
3. `$HOME/.local/bin/muse-ops`

## 設定の優先順位

全サブコマンドで共通して以下の優先順位で設定を解決します（上位が優先）:

1. **CLI 引数**（例: `--health-url`, `--state-dir`, `--hermes-home`, `--features-file`）
2. **プロセス環境変数**（例: `T3_HEALTH_URL`, `STATE_DIR`, `HERMES_HOME`, `MUSE_OPS_FEATURES_FILE`）
3. **`$HERMES_ENV_PATH`（既定 `$HERMES_HOME/.env`）** — `discord-profile` のシークレット（`DISCORD_BOT_TOKEN`, `OPENCODE_GO_API_KEY`）のみフォールバック参照
4. **組み込み既定値**（パス系は `HERMES_HOME` の値を基準に展開。機能設定は `~/.config/muse-ops/features.json`、無ければ既定 16 機能は有効・新規 `secret_drop` / `inmu_route` は無効）

各サブコマンドの CLI 引数は `muse-ops <subcommand> --help` で確認できます。

## 環境変数・引数一覧

### 共通 / ラッパー

| 環境変数 | CLI 引数 | 必須/任意 | 既定値 | 説明 |
|---|---|---|---|---|
| `MUSE_OPS_BIN` | — | 任意 | `PATH` 上の `muse-ops` → `~/.local/bin/muse-ops` | `scripts/*.sh` が起動するバイナリパス |
| `HERMES_HOME` | `--hermes-home` | 任意 | `~/.hermes` | Hermes データディレクトリの基準パス |

### `muse-ops thread-watch`

T3 Code の 1 スレッドを検知専用で監視します。終了時はイベントストア（`~/.local/share/muse-ops/events.jsonl`）へ完了イベントを記録して cron job を pause するだけで、**stdout に通知本文を出さず Discord へ直接投稿しません**。対談役（Muse）は gateway plugin が未処理イベントを Discord DM セッションへ注入（wake）して起こします。LLM 要約は既定で無効で、`--summarize` / `THREAD_WATCH_SUMMARIZE=1` を明示した場合のみイベントの `summary` に保存します（stdout には出しません）。

| 環境変数 | CLI 引数 | 必須/任意 | 既定値 | 説明 |
|---|---|---|---|---|
| `THREAD_ID` | `--thread-id` | 必須（未指定時は無出力で exit 0） | なし | 監視対象の T3 Code スレッド ID |
| `JOB_ID` | `--job-id` | 任意 | なし | 通知後に `hermes cron pause` するジョブ ID |
| `T3_BIN` | `--t3-bin` | 任意 | `PATH` 上の `t3` → `~/.local/bin/t3` → `t3` | T3 CLI バイナリ |
| `HERMES_BIN` | `--hermes-bin` | 任意 | `PATH` 上の `hermes` → `~/.local/bin/hermes` → `hermes` | Hermes CLI バイナリ |
| `STATE_DIR` | `--state-dir` | 任意 | `$HERMES_HOME/cache` | 重複防止マーカー保存先 |
| `HERMES_HOME` | `--hermes-home` | 任意 | `~/.hermes` | `STATE_DIR` / `.env` 未指定時の基準ディレクトリ |
| `HERMES_ENV_PATH` | `--env-path` | 任意 | `$HERMES_HOME/.env` | `OPENCODE_GO_API_KEY` フォールバック参照先 |
| `OPENCODE_GO_API_KEY` | — | 任意 | env → `$HERMES_ENV_PATH` | 任意の要約を明示有効化した場合の API キー（未設定時は生本文の短縮フォールバック） |
| `OPENCODE_GO_CHAT_URL` / `OPENCODE_GO_BASE_URL` | `--summarize-url` | 任意 | `https://opencode.ai/zen/go/v1/chat/completions` | Chat Completions URL（`--summarize` 時のみ使用） |
| `THREAD_WATCH_SUMMARY_MODEL` | `--summary-model` | 任意 | `deepseek-v4.1-flash` | 要約に使用するモデル名（`--summarize` 時のみ） |
| `THREAD_WATCH_SUMMARY_TIMEOUT_SECS` | `--summary-timeout-secs` | 任意 | `20` | 要約 HTTP タイムアウト秒数 |
| `THREAD_WATCH_SUMMARIZE` | `--summarize` / `--no-summarize` | 任意 | **無効** | `1`/`true` または `--summarize` でイベント保存用の要約を任意有効化。既定は検知専用で LLM を呼ばない |
| `MUSE_OPS_EVENTS_FILE` | `--events-file` | 任意 | `~/.local/share/muse-ops/events.jsonl` | 完了イベント保存先 |

- 実行中・一時的な CLI 異常時は無出力で exit 0
- 承認待ち・質問待ち（`pendingRequestCount > 0` / `waitingForInput` / DB の未解決 runtime request）を検知すると、`status=needs_approval` のイベントを `events.jsonl` へ1回だけ記録します（cron は pause せず、`t3_watch_wait_<THREAD_ID>.marker` で重複抑止。待機解除時に同マーカーを削除）。gateway plugin は専用プロンプトで対談役を wake します
- `pendingBackgroundTasks > 0` または DB 上で稼働中サブエージェントがある場合は、親スレッドが `completed` でも終了と誤検知しません
- `completed|failed|cancelled|interrupted|rolled_back` でイベントを記録し、cron job を pause。`t3_watch_done_<THREAD_ID>.marker` で重複を防止
- **stdout には常に何も出力しません**。cron の `--deliver` が残っていても空出力なので Discord へ二重通知されません
- イベント記録に失敗した場合はマーカーを書かず、次回 cron tick で再試行します
- OpenCode Go 経路向けに必要な `x-opencode-session` ヘッダを自動付与します（要約有効時）
- Hermes cron の `--script` は `.sh/.bash` 以外を Python として実行するため、`scripts/muse-ops-thread-watch.sh` を経由します。

```bash
THREAD_ID=<thread-id> JOB_ID=<cron-job-id> \
scripts/muse-ops-thread-watch.sh

# cron 登録例（Hermes 使用時、1分毎・約24時間）
# 出力は空なので --deliver は互換用に残しても二重通知されない
hermes cron create "every 1m" --name "t3-watch-<name>" --no-agent \
  --script muse-ops-thread-watch.sh --deliver discord:<chat_id> \
  --no-wrap-response --catch-up off --repeat 1440
```

### `muse-ops error-watch`（T3 provider エラー監視）

T3 Code の状態 DB（既定 `~/.t3/userdata/statev2.sqlite`）にある `error` / `terminal_failure` 型ターンアイテムを読み取り専用で走査し、指定スレッドの `payload_json` から抽出したメッセージがパターンに一致する**新しい**項目だけを通知します。特定スレッド・特定エラー専用の使い捨てスクリプトを置き換える汎用機能です。

| 環境変数 | CLI 引数 | 必須/任意 | 既定値 | 説明 |
|---|---|---|---|---|
| — | `--thread-id <id>` | 任意（`--active` 時は省略可） | なし | 監視対象の T3 Code スレッド ID。`--thread-id a --thread-id b` のように繰り返す |
| — | `--active` | 任意 | `false` | T3 state DB から running/waiting 等の全アクティブスレッドを自動抽出して単一 cron で一括監視（既定パターンに `502` / `429` / `UND_ERR_SOCKET` を追加） |
| — | `--to-inbox` | 任意 | `false` | 検知を `events.jsonl` へ `source=error-watch` / `status=provider_error` で記録し、紐づく task の `log.jsonl` も更新して対談役 wake 対象にする |
| — | `--events-file <path>` | 任意 | `$MUSE_OPS_EVENTS_FILE` → `~/.local/share/muse-ops/events.jsonl` | `--to-inbox` の記録先 |
| — | `--tasks-dir <path>` | 任意 | `~/.local/share/muse-ops/tasks` | `--to-inbox` で task ログを更新する task_store ルート |
| — | `--pattern <str>` | 任意（複数指定可） | `503`, `Service Unavailable`（`--active` 時は上記5種） | 大文字小文字を無視した部分一致パターン。指定時は既定パターンを置き換える（例: `--pattern 502`） |
| — | `--since <ISO8601>` | 任意 | 状態ファイルの `lastSeenAt` | 指定時刻以降（`>=`、境界含む）の項目のみ対象。初回に過去のエラーを通知したくない場合に使う |
| `MUSE_OPS_ERROR_WATCH_STATE` | `--state-file <path>` | 任意 | `$XDG_DATA_HOME/muse-ops/error-watch/watch-<threadhash>-<patternhash>.json` | 重複防止状態ファイル。明示時は1ファイルにスレッド×パターン別エントリを保存 |
| — | `--once` | 任意 | 単回スキャン | cron 向けに1回スキャンして終了（未指定でも単回スキャン） |
| — | `--json` | 任意 | `false` | 検知結果を JSON 形式で出力 |
| `T3_DB_PATH` | `--t3-db <path>` | 任意 | `~/.t3/userdata/statev2.sqlite` | T3 Code 状態 SQLite のパス（読み取り専用オープン） |

- **検知対象**: `orchestration_v2_projection_turn_items` の `type IN ('error','terminal_failure')`。`payload_json` の `failure.message` → `message` / `error` / `text` / `detail` / `reason` / `summary` → `title` → 生 JSON の順でメッセージを抽出し、`updated_at DESC, ordinal DESC` の最新一致項目を1件検知します。
- **出力**: 新規該当エラーが無ければ**標準出力は空・exit 0**。検知時のみ `⚠️ T3 Code エラー検知（自動通知・未検証）: HTTP 503`、スレッドのタイトル/ID、時刻、概要（最大600文字、超過分は `…`）を出力します。スレッド情報の `payload_json` に `link` / `url` があれば URL 行も付けます。`--json` は同じ内容を `{"detections":[...]}` で出力します（該当なしは空・exit 0）。
- **重複防止**: 状態ファイルは `{"version":1,"entries":{"<threadId>|<patternHash>":{"lastKey":"<ordinal>|<updatedAt>","lastSeenAt":"...","lastNotifiedAt":"...","lastKind":"..."}}}` 形式。同一 `ordinal|updatedAt` の項目は1回だけ通知し、`--since` 省略時は前回の `lastSeenAt` 以降を走査します。既定の状態パスはスレッドID集合とパターン集合のハッシュで分離されるため、別スレッド・別パターンの監視が互いに影響しません。
- **既存 watcher / plugin との組み合わせ**: `thread-watch` は正常終了を `events.jsonl` に記録して gateway plugin が対談役を wake する仕組みですが、`error-watch` は provider エラー検知専用の独立した no-agent cron watchdog です。`events.jsonl` や完了マーカーには触れず、検知時だけ stdout に短文を出すので、Hermes cron の `--no-agent --deliver discord:<chat_id>` でそのまま Discord へ届きます。`thread-watch` / `service-watch` と並行運用でき、通常終了の wake フローを妨げません。

```bash
# 単体実行（検知時のみ標準出力に表示）
muse-ops error-watch --thread-id '<thread-id>' --once

# 複数スレッド・複数パターン・JSON
muse-ops error-watch \
  --thread-id '<thread-id-1>' --thread-id '<thread-id-2>' \
  --pattern 503 --pattern 'Service Unavailable' --pattern 502 \
  --since 2026-12-25T00:00:00Z --once --json

# 全アクティブスレッド一括監視 + inbox/task log 連携（単一 cron で運用）
muse-ops error-watch --active --to-inbox --once --json

# Hermes cron 登録例: 薄いラッパーに引数を埋め込み、1分毎に no-agent 実行
# ~/.hermes/scripts/muse-ops-error-watch-<name>.sh:
#   #!/usr/bin/env bash
#   exec "$HOME/.local/bin/muse-ops" error-watch --thread-id '<thread-id>' --once
hermes cron create "every 1m" --name "muse-error-watch-<name>" --no-agent \
  --script muse-ops-error-watch-<name>.sh --deliver discord:<chat_id> \
  --no-wrap-response --catch-up off
```

**既存の一時スクリプト（`~/.hermes/scripts/t3_503_watch_746a866d.sh`）からの移行手順（live 未適用）**:

1. 新しいバイナリをビルド・配置する（旧バイナリはバックアップ）。
   ```bash
   cargo build --release
   cp -a ~/.local/bin/muse-ops ~/.local/bin/muse-ops.bak-$(date +%Y%m%d-%H%M%S) 2>/dev/null || true
   install -Dm755 target/release/muse-ops ~/.local/bin/muse-ops
   ```
2. 新ラッパーを作成する（旧スクリプトは削除せず残す）。初回通知を抑えたい場合は旧スクリプトの `since` 値（例: `2026-12-25T08:56:48Z`）を `--since` に渡す。省略すると初回に既存の最新一致エラーを1回通知する。
   ```bash
   cp scripts/muse-ops-error-watch.sh ~/.hermes/scripts/muse-ops-error-watch-<name>.sh
   # 上記スクリプトの exec 行に --thread-id '<thread-id>' --since '<old-since>' --once を追記
   ~/.hermes/scripts/muse-ops-error-watch-<name>.sh; echo "exit=$?"
   ```
3. 新 cron ジョブを `--no-agent --deliver discord:<chat_id>` で登録し、旧 cron ジョブを pause/無効化する。旧状態ファイル（`~/.hermes/cache/t3_503_watch_746a866d.state`）は新形式と互換がないため移行せず、`--since` で境界を合わせる。
4. しばらく並行確認後、旧スクリプトと旧 cron を削除する。

**ロールバック手順**:
- 新 cron ジョブを pause/削除し、旧 `t3_503_watch_746a866d.sh` の cron を resume する。
- 必要なら `install -Dm755 ~/.local/bin/muse-ops.bak-<timestamp> ~/.local/bin/muse-ops` で旧バイナリへ戻す（新サブコマンドは追加のみで既存 `todo` / `inbox` / `thread-watch` / `event` の挙動・データ形式は変えていない）。
- 新状態ファイル `~/.local/share/muse-ops/error-watch/` 配下を削除すれば次回再度初回検知となる。

### `muse-ops thread-watch-ensure`（自動ウォッチャー登録・再アーム）

指定した T3 Code スレッドに対する 1 分毎の Hermes cron ウォッチャーを冪等に作成・更新・再アームします。`plugins/t3-thread-watch/` を `~/.hermes/plugins/t3-thread-watch/` へ配置して `hermes plugins enable t3-thread-watch` を実行すると、Hermes からの `t3_thread_launch` / `t3_thread_send` の直後に `post_tool_call` フック経由で自動実行されます。

| 環境変数 | CLI 引数 | 必須/任意 | 既定値 | 説明 |
|---|---|---|---|---|
| `THREAD_ID` | `--thread-id` | 必須 | なし | 監視対象の T3 Code スレッド ID |
| — | `--title` | 任意 | なし | cron ジョブ名生成用タイトル |
| `THREAD_WATCH_DELIVER` | `--deliver` | 任意 | 既存 cron / `sessions.json` から自動検出 | 通知先（例: `discord:<chat_id>`） |
| `THREAD_WATCH_SCHEDULE` | `--schedule` | 任意 | `every 1m` | cron スケジュール |
| `THREAD_WATCH_REPEAT` | `--repeat` | 任意 | `1440` | 繰り返し上限（約 24 時間） |
| — | `--rearm` | 任意 | `false` | 完了マーカーを削除し、pause 済み既存ジョブを `resume` する |
| `HERMES_HOME` | `--hermes-home` | 任意 | `~/.hermes` | Hermes データディレクトリ |
| `HERMES_BIN` | `--hermes-bin` | 任意 | `PATH` の `hermes` → `~/.local/bin/hermes` | Hermes CLI バイナリ |
| `STATE_DIR` | `--state-dir` | 任意 | `$HERMES_HOME/cache` | マーカーディレクトリ |
| — | `--dry-run` | 任意 | `false` | 実行予定内容のみ表示 |

### `muse-ops task`（タスク専用永続ストア / SSOT）

会話コンテキストのコンパクションや新セッションで要件・禁止事項（例: `Windows禁止`、`Linux上のみ`）・受入条件・検証証跡が失われるのを防ぐため、タスクごとの専用ディレクトリを唯一の正（SSOT）として永続化します。

#### 保存構造

既定 `~/.local/share/muse-ops/tasks/<task-id>/`（`MUSE_OPS_TASKS_DIR` / `--tasks-dir` で上書き）配下に 4 ファイルを保持します（ディレクトリ権限 `0700`、ファイル権限 `0600`、一時ファイル `sync_all` + `rename` によるアトミック書き込み、秘密情報は保存しない）:

- `task.json` — メタデータ
  - `schemaVersion`: `1`
  - `id`, `title`, `project`（T3 `task_folders` の単一リポジトリ名または `projection_projects` 名）, `projectId`（任意）
  - `source`: `"manual"`（手動・レガシー移行） | `"t3"`（T3 メインエージェント自動同期）
  - `model`: T3 モデル名（`source="t3"` 時、任意）
  - `status`: `backlog | active | waiting | blocked | done | archived`
  - `createdAt`: ISO8601 UTC（作成時のみ設定・以後不変。T3 同期タスクは T3 側の作成時刻を保持）
  - `updatedAt`: ISO8601 UTC（T3 更新・`note` / `update` / `verify` / イベント紐付け / `status`変更 / `touch` / `archive` 等の変更で更新。古い時刻へ逆行しない）
  - `lastActivityAt`: ISO8601 UTC（T3 実活動 / 完了検知 / ユーザー操作 / メモ追記 / 検証等の実活動で更新。`task update --no-activity` 等のメタデータのみ変更では据え置き）
  - `closedAt`, `archivedAt`: nullable
  - `staleAfterDays`: 既定 `14`
  - `threadIds`: 紐づく T3 Code スレッド ID の配列
  - `constraints`: 禁止事項・制約の配列（例: `["Windows禁止", "Linux上のみ"]`。T3 依頼文の構造化見出しから抽出できた範囲のみ保存し、不明時は空配列 `[]`）
  - `acceptance`: 受入条件の配列（`{"id", "text", "status": "pending|pass|fail|blocked", "evidence"}`。構造化見出しから抽出できた範囲のみ保存し、不明時は空配列 `[]`）
  - `links`: 関連 URL の配列
- `brief.md` — 元の依頼・背景（T3 初回ユーザーメッセージ全文。取得不能時は捏造せず `(取得不能: ...)` と明記）、制約・禁止事項、受入条件（未抽出時は `(未抽出)`）、リンク（人間可読 Markdown）
- `log.jsonl` — 追記専用の判断・イベント・T3同期・検証・ステータス履歴
- `artifacts.json` — 実在検証した証跡の配列（`path`, `sizeBytes`, `sha256`, `verifiedAt`, `verdict` [`pass|fail|unverified|blocked`], `note`）

#### メインエージェント T3 スレッドの自動取り込み・同期（`task sync`）

手動タスクだけでなく、**トップレベルで動くメインエージェント T3 スレッド**を一級対象として `~/.t3/userdata/statev2.sqlite`（`T3_DB_PATH` / `--t3-db`、常に `SQLITE_OPEN_READ_ONLY` で読取）からタスクストアへ自動生成・同期します。

- **対象と除外**: `deleted_at` がある削除済みスレッド、およびサブエージェント/子スレッド（`lineage.parentThreadId` / `relationshipToParent="subagent"`、`orchestration_v2_projection_subagents.child_thread_id`、`thread:subagent:*` / `thread:delegated-task:*`）は除外し、トップレベルのメインエージェントスレッドのみを取り込みます。
- **決定的 ID と冪等性**: `threadId` から決定的な `t3-<prefix>-<sha256_12>` を生成します。再実行しても重複ディレクトリを作らず、T3 側に変化がないタスクはファイルを一切書き換えません。既に手動タスクが同じ `threadId` を `threadIds` に持つ場合は重複生成せず手動タスクを維持します（`linkedManual`）。
- **ステータスマッピング**:
  - `settled` / `archivedAt` → `archived`
  - `waiting` / `approval` / 未解決 `runtime_requests` / `waitingForInput` / `snoozed` → `waiting`
  - `running` / `starting` / `queued` / `preparing` → `active`
  - `failed` / `interrupted` / `cancelled` / `rolled_back` / `error`（未settle） → `blocked`
  - `completed`（未settle） → `done`
  - 実行前 / `idle` → `backlog`
- **自動同期**: `muse-ops task sync` の明示実行に加え、`muse-ops task list` と `muse-ops todo` 実行時にも自動同期します（`--no-sync` で抑止可。`--tasks-dir` のみを分離指定して `--t3-db` / `T3_DB_PATH` を指定しない場合はグローバル DB を混ぜません）。

#### 日時・stale・archive候補判定とデフォルト除外

- **`stale` は保存値を信じず読み取り時に計算**: 未完了タスク（`done` / `archived` 以外）について `now - updatedAt >= staleAfterDays`（既定 14 日）で動的に判定します（`updatedAt` が破損している場合のみ `task.json` の mtime を補助参照）。
- **`done` のアーカイブ候補**: `status == "done"` かつ `now - updatedAt > 30日` のタスクは `archiveCandidate` として扱います（自動削除はしません）。
- **古いタスクをデフォルト参照しない**: `muse-ops task list` と `muse-ops todo` のデフォルト表示は、`archived`・`stale`（14日以上更新のない未完了タスク）・`archiveCandidate`（完了後30日超の `done` タスク）を除外し、更新が止まったプロジェクトを勝手に文脈や集計へ混ぜない設計です。
  - `--all` を付けると除外対象も含めて表示し、`STALE(>=14日)` / `ARCHIVE候補(>30日)` / `ARCHIVED` ラベルを付与します。
  - 明示 ID 指定の `muse-ops task show <id>` は `stale` / `archived` であっても常に全情報を表示します。

```bash
# T3 state DB からトップレベルのメインエージェントスレッドを読み取り専用で同期（冪等）
muse-ops task sync
muse-ops task sync --t3-db ~/.t3/userdata/statev2.sqlite --dry-run --json

# 新規作成（手動タスク: 禁止事項・受入条件・T3スレッド紐付けを永続化）
muse-ops task new "Fuwarig Linux-only検証" --project Fuwarig --status active \
  --brief "Linux上のみで再検証を実施" \
  --constraint "Windows禁止" --constraint "Linux上のみ" \
  --acceptance "cargo test 全パス" --thread <threadId>

# 一覧（自動syncの上、既定は現役タスクのみ / --all で stale・archived・30日超done も表示）
muse-ops task list
muse-ops task list --project fuwarig --json
muse-ops task list --all
muse-ops task list --no-sync

# 明示参照（stale/archived でも常に表示）
muse-ops task show <taskId>
muse-ops task show <taskId> --json

# 更新・メモ追記・活動記録・実在証跡検証・アーカイブ
muse-ops task update <taskId> --status waiting --add-thread <threadId> --add-constraint "pushしない"
muse-ops task note <taskId> "Wine環境でのみ確認する方針に合意"
muse-ops task verify <taskId> --path /path/to/artifact --verdict pass --acceptance ac-1 --note "実ファイル確認"
muse-ops task touch <taskId> --reason "T3進捗確認"
muse-ops task archive <taskId>

# 既存 ~/.config/muse-ops/todo.json からの移行（移行前に自動バックアップ作成、冪等）
muse-ops task migrate
```

#### 既存 `todo.json`・`inbox` との関係、Live適用・ロールバック

- **既存 `todo.json` からの移行**: `muse-ops task migrate`（または `muse-ops todo` 初回実行時の自動移行）は、先に `~/.config/muse-ops/todo.json.bak-<timestamp>` へバックアップを作成してから、未移行タスクの `id` / `title` / `project` / `status` / `owner` / `note` / `link` / `updatedAt` を欠損なくタスクストアへ移行します（既存タスクディレクトリは上書きしません）。`muse-ops todo add/done/reopen` はタスクストアを更新しつつ互換ミラーとして `todo.json` も更新します。
- **`event` / `inbox` 連携**: `thread-watch` / `event record` / `inbox verify <threadId>` / `inbox dismiss <threadId> --reason ...` 実行時、該当 `threadId` を `threadIds` に持つタスクがあれば `log.jsonl`（および `verify` / `dismiss` 時は `artifacts.json`）へ自動記録し、`updatedAt` / `lastActivityAt` を更新します。該当タスクが無い場合は従来通り動作します。

```bash
# Live適用手順（バックアップ取得 → ビルド → 配置 → 既存todo移行 → T3メインスレッド同期）
cp -a ~/.local/bin/muse-ops ~/.local/bin/muse-ops.bak-$(date +%Y%m%d-%H%M%S)
cargo build --release
install -Dm755 target/release/muse-ops ~/.local/bin/muse-ops
muse-ops task migrate
muse-ops task sync
muse-ops task list
muse-ops todo

# ロールバック手順
install -Dm755 ~/.local/bin/muse-ops.bak-YYYYMMDD-HHMMSS ~/.local/bin/muse-ops
# todo.json を移行前状態へ戻す場合（task migrate が出力した .bak を指定）:
cp -a ~/.config/muse-ops/todo.json.bak-YYYYMMDDTHHMMSS ~/.config/muse-ops/todo.json
# ~/.local/share/muse-ops/tasks/ は旧バイナリから参照されないため残置しても影響なし（不要なら mv で退避）
```

### `muse-ops todo`（TODO/案件ダッシュボード）

Muse/Hermes の LLM・MCP・ゲートウェイに依存せず、ローカルファイルと T3 state DB / CLI だけで「今実行中 / 要確認 / 待ち・ブロック / 未着手 / 完了」を一覧表示します。

- **タスクストア参照（SSOT）と T3 メインスレッド自動同期**: `~/.local/share/muse-ops/tasks/<task-id>/`（`MUSE_OPS_TASKS_DIR` / `--tasks-dir`）を実体として表示します。実行時にレガシー `todo.json` の自動移行と、`~/.t3/userdata/statev2.sqlite`（`T3_DB_PATH` / `--t3-db`）からのトップレベルメインエージェントスレッド自動同期（`--no-sync` で抑止可）を行います。同じ `threadId` に対する `todo` / `inbox` / 手動タスク / 自動同期タスクの重複表示は自動排除され、手動タスクで明示紐付け済みの `threadId` は手動タスクが優先されます。既定では `archived`（settle済みT3スレッド含む）・`stale`（14日以上未更新の未完了タスク、`--stale-after-days` で上書き可）・完了後30日超の `done` タスクを除外し、`--all` 指定時のみラベル付きで表示します。
- **T3 CLI フォールバック**: T3 state DB にスレッド投影テーブルが無い環境や `--no-sync` 指定時は、`T3_BIN` / `--t3-bin` → `~/.t3/runtime/versions/*/t3` の最新版 → `PATH` の `t3` を解決し、タイムアウト付きで `t3 thread list --json --project <id>` を実行します。
- **分類**: `running`（未settle）→ 今実行中、`waitingForInput`/blocked/snoozed → 待ち・ブロック、完了/失敗/中断だが未settle → 要確認、settled → 完了（既定では非表示、`--all` で表示）。`running` のまま `--stale-minutes`（既定30分、`MUSE_OPS_STALE_MINUTES`）以上更新がなければ `STALE` 表示。
- **完了イベント受信箱**: `~/.local/share/muse-ops/events.jsonl`（`MUSE_OPS_EVENTS_FILE` / `--events-file`）に記録された未処理イベントを「要確認」の先頭に `[INBOX] 自動通知（未検証）` として表示します。検証済みイベントは既定では表示せず、`--all` で完了側に `verified` として表示します。`inbox` サマリ件数は JSON の `inbox` に出ます。
- **キャッシュ**: ライブ取得成功時に `~/.local/share/muse-ops/todo-cache.json`（`MUSE_OPS_TODO_CACHE` / `--cache-file`）へ保存。T3 CLI 失敗・タイムアウト時はキャッシュにフォールバックし、キャッシュも無ければ手動タスクと受信箱だけを表示します。
- **補助情報（任意）**: `$HERMES_HOME/cron/jobs.json` があれば Hermes cron の有効/一時停止件数と有効ジョブ名を表示します（通知先などの秘密情報は出力しません）。
- `--json` で機械可読、`--project <name|id>` で絞り込み、`--html` で自己完結 HTML を出力。

```bash
muse-ops todo                                  # 人間向けダッシュボード
muse-ops todo --project haribote-muse --json
muse-ops todo --all                            # settle済み/検証済みも表示
muse-ops todo add "〇〇を確認" --project haribote-muse --status active
muse-ops todo list
muse-ops todo done task-xxxx
muse-ops todo reopen task-xxxx
muse-ops todo --html > /tmp/todo.html
```

### `muse-ops event` / `muse-ops inbox`（完了イベント受信箱）

T3 完了イベントを永続化し、対談役（Muse）の検証・TODO・記憶への反映を漏らさないための受信箱です。

```bash
# 記録（thread-watch は終了検知時に自動で記録する。他の watcher からも同コマンドで記録可能）
muse-ops event record --thread <threadId> --status completed --title "..." \
  --link https://app.t3.codes/... --model ... --project ... --summary "watcher要約"

# 一覧（既定は未処理のみ。--all で verified/dismissed も表示）
muse-ops inbox list
muse-ops inbox list --all --json

# 実スレッド/成果物を確認したら検証済みへ（未処理一覧・todo の要確認先頭から消える）
muse-ops inbox verify <threadId>

# 重複などで対応不要なら理由付きで却下
muse-ops inbox dismiss <threadId> --reason "重複通知"
```

イベント項目: `eventId` / `threadId` / `title` / `status` / `completedAt` / `link` / `model` / `projectId` / `source` / `watcherSummary`（要約有無）/ `summary` / `state`（`unprocessed|verified|dismissed`）/ `processed` / `verified` / `verifiedAt` / `dismissedAt` / `dismissReason` / `injected` / `injectedAt` / `injectionAttempts` / `lastInjectionError`。

`thread-watch` の自動通知（wake）は「自動通知（未検証）」のシグナルであり、最終確定ではありません。通知時点でイベントが記録され、gateway plugin が Discord DM へ注入し、`muse-ops todo` の要確認先頭に未処理として現れます。

**対談役（Muse）の運用**:
1. watcher から完了通知が来たら、まず `muse-ops inbox list`（または `muse-ops todo`）で未処理イベントを拾う。
2. watcher 要約だけを根拠に完了報告しない。`link` / `threadId` の実スレッド、変更ファイル、テスト出力、成果物を直接確認する。
3. 確認できたら `muse-ops inbox verify <threadId>`。
4. 対談役として結果を報告し、必要なら T3 スレッドを settle する。
5. 残タスク・フォローアップを `muse-ops todo add ...` で TODO へ反映する。

### watchdog → inbox → 対談役 wake（Hermes gateway plugin）

`muse-ops thread-watch` は検知専用でイベントを記録し、Hermes gateway plugin `t3-thread-watch` が未処理イベントを監視して、対象の Discord DM セッションへ `ctx.inject_message(origin=...)` で内部プロンプトを注入します（platform `discord`, chat_id `<DISCORD_CHAT_ID>`, user_id `<DISCORD_USER_ID>`, `chat_type=dm`）。

1. cron watcher（`thread-watch`）が T3 完了を検知 → `events.jsonl` にイベント記録（`event_id` 決定的ハッシュ, `source=watcher`, `injected=false`, `state=unprocessed`）、cron pause。stdout なし。
2. gateway plugin のバックグラウンド monitor が `muse-ops inbox pending --json` を定期実行（既定5秒、`T3_WAKE_POLL_SECONDS` / plugin設定 `poll_seconds`）。
3. 未処理・未投入イベントごとに `ctx.inject_message(注入文, origin={platform: discord, chat_id: <DISCORD_CHAT_ID>, chat_type: dm, user_id: <DISCORD_USER_ID>})` を呼ぶ（`discord_chat_id` / `discord_user_id` 未設定時は明示警告を出して安全にスキップ）。
4. `True` が返った場合のみ `muse-ops inbox mark-injected <eventId>` で `injected=true` を永続化（`event_id` 単位で二重注入防止）。
5. `False` または例外なら `muse-ops inbox mark-injection-failed <eventId>` を記録し、`injected=false` のまま未処理を保持して次回 poll で再試行。対談役 busy 時は gateway の queue/steering に任せる。
6. gateway 再起動後も `events.jsonl` の未処理・未投入イベントを同じ `inbox pending` から拾い直す。

注入文例:
```
[T3完了イベント（未検証）] event=<eventId> thread=<threadId> title=<title> link=<link> status=<status> model=<model> source=watcher
これは自動通知（未検証）です。`muse-ops inbox` と実スレッド・成果物を確認し、受入条件と照合して検証すること。検証後にユーザーへ報告し、TODO/記憶を更新、対象スレッドをsettleし、今後の進め方を協議すること。watcher要約だけで完了扱い・記憶化しない。 検証後は `muse-ops inbox verify <threadId>` を実行する。
```

`inbox` の追加CLI（pluginが使用）:
```bash
muse-ops inbox pending --json              # state=unprocessed かつ injected=false のイベント
muse-ops inbox mark-injected <eventId>     # 注入受理後に injected=true を永続化
muse-ops inbox mark-injection-failed <eventId> --error "..."  # 失敗記録（未処理のまま）
```

**Live適用（未適用の成果物。gateway設定は自動変更しません）**:
```bash
cd ~/project/haribote-muse
cargo build --release
install -Dm755 target/release/muse-ops ~/.local/bin/muse-ops

# 既存プラグインをバックアップし、repoのプラグインを配置（configは触らない）
scripts/install-t3-thread-watch-plugin.sh install

# ~/.hermes/config.yaml の plugins に以下を手動追加（既存 enabled に t3-thread-watch がある前提）
# plugins:
#   enabled:
#     - t3-thread-watch
#   entries:
#     t3-thread-watch:
#       allow_gateway_injection: true
#       settings:
#         discord_chat_id: "<DISCORD_CHAT_ID>"
#         discord_user_id: "<DISCORD_USER_ID>"
#         poll_seconds: 5

# 反映（gateway再起動。起動時にloop内でpluginがロードされ background task が開始する）
hermes gateway restart
```
- `allow_gateway_injection: true` がないと `inject_message` は拒否され、イベントは未処理のまま再試行されます。
- pluginが起動時のloop外（control socket経由のlive reload等）でロードされた場合、background task は次の inbound 時の `pre_gateway_dispatch` で開始されます。確実に即時開始するには `hermes gateway restart` を使ってください。
- 既存cron watcherとの互換: cronジョブ・`--deliver`設定・マーカーはそのまま利用可能。新バイナリでは出力が空になるだけで二重通知しません。イベント記録とwake注入は gateway plugin と `muse-ops` の同一 `events.jsonl` を共有します（`MUSE_OPS_EVENTS_FILE` を両者で揃える）。

**ロールバック手順**:
```bash
# 1) pluginをバックアップから戻す（install時に表示された backup パスを指定）
scripts/install-t3-thread-watch-plugin.sh rollback ~/.hermes/plugins/t3-thread-watch.bak-YYYYMMDD-HHMMSS
# 2) ~/.hermes/config.yaml の plugins.entries.t3-thread-watch を削除（enabledから外す場合は t3-thread-watch も削除）
# 3) gateway再起動
hermes gateway restart
# 4) 必要なら旧バイナリへ戻す（イベントは events.jsonl に残る。inbox pending は未処理を再提示するため、
#    旧方式へ完全に戻す場合は必要に応じて未処理イベントを verify/dismiss する）
```

### `muse-ops service-watch`

T3 Code サービスの死活を監視し、平常時は無出力、ダウン時/復旧時のみ通知します。

| 環境変数 | CLI 引数 | 必須/任意 | 既定値 | 説明 |
|---|---|---|---|---|
| `T3_SERVICE_NAME` | `--service-name` | 任意 | `t3code.service` | `systemctl --user is-active` の対象ユニット名 |
| `T3_HEALTH_URL` | `--health-url` | 任意 | `http://127.0.0.1:3773/` | 死活確認 URL（`http://` / `https://` 対応） |
| `STATE_PATH` | `--state-path` | 任意 | `$STATE_DIR/t3_service_watch_state.json` | 前回状態を保存する JSON ファイルパス |
| `STATE_DIR` | `--state-dir` | 任意 | `$HERMES_HOME/cache` | `STATE_PATH` 未指定時の保存先ディレクトリ |
| `HERMES_HOME` | `--hermes-home` | 任意 | `~/.hermes` | `STATE_DIR` 未指定時の基準ディレクトリ |
| `SYSTEMCTL_BIN` | `--systemctl-bin` | 任意 | `systemctl` | `systemctl` コマンドのパス |
| — | `--config <path>` | 任意 | なし | 複数サービス設定 JSON（`{"services":[{"name","unit","url"}]}` または配列）。`unit` のみ / `url` のみも可 |
| — | `--target name:unit:url` | 任意（複数指定可） | なし | CLI からマルチターゲットを追加（`unit` または `url` は空可。例: `web::http://127.0.0.1:8080/`） |
| — | `--json` | 任意 | `false` | 各ターゲット状態と遷移を JSON で出力 |

- 単体モード（`--config` / `--target` なし）: `systemctl --user is-active <service>` と HTTP GET（2xx/3xx）の両方が正常なら healthy（従来通り、既定 state は `t3_service_watch_state.json`）
- マルチモード: 全ターゲットを1回の実行・1つの state JSON（既定 `t3_services_watch_state.json`、`0700`/`0600` + `flock` + atomic write）で監視し、healthy↔down 遷移時のみ通知

```bash
# 従来の単体監視
scripts/muse-ops-service-watch.sh

# 複数サービス設定例 ~/.config/muse-ops/services.json
# {
#   "services": [
#     {"name": "t3code", "unit": "t3code.service", "url": "http://127.0.0.1:3773/"},
#     {"name": "memory", "unit": "t3-memory-daemon.service", "url": "http://127.0.0.1:18796/health"},
#     {"name": "dashboard", "unit": "hermes-dashboard.service", "url": ""}
#   ]
# }
muse-ops service-watch --config ~/.config/muse-ops/services.json --json
```

### `muse-ops tailnet-forward`

指定した listen address だけに bind し、TCP を双方向中継します。LAN には bind しません。

| 環境変数 | CLI 引数 | 必須/任意 | 既定値 | 説明 |
|---|---|---|---|---|
| `FORWARD_LISTEN_HOSTS` | `--listen-hosts` | 必須 | なし | カンマ区切りの listen IP/ホスト（例: `<tailnet-ipv4>,<tailnet-ipv6>`） |
| `FORWARD_PORTS` | `--ports` | 任意 | `3773,18796` | カンマ区切りの中継ポート番号 |
| `FORWARD_TARGET_HOST` | `--target-host` | 任意 | `127.0.0.1` | 転送先ホスト |

- systemd user unit のテンプレートは `systemd/t3-tailnet-forward.service.example` を参照してください。

```bash
FORWARD_LISTEN_HOSTS=<tailnet-ipv4>,<tailnet-ipv6> \
  muse-ops tailnet-forward
```

### `muse-ops secret-drop`（tailnet 限定ワンタイム Vault 投入フォーム、既定無効の opt-in）

Discord DM でログイン情報を送らずに、iPhone 等の tailnet 端末で開ける **1 回限りの URL 入力フォーム** から Hermes Vault の `login` アイテムへ直接保存します。提出された ID / パスワードは `muse-ops` プロセス内で暗号化され、stdout / stderr / ログ / URL / 引数 / 環境変数には出ません。成功時に CLI が最後に出力するのは Vault の handle 1 行だけです。

> **セキュリティ前提**: MVP は HTTP（TLS なし）です。**tailnet 内の WireGuard 暗号化を前提** としており、**公開インターネットや LAN に晒さないでください**。`--bind` は loopback（`127.0.0.0/8`, `::1`）または Tailscale/tailnet アドレス（Tailscale CGNAT 帯 `100.64/10`, ULA `fd7a:115c:a1e0::/48`）のみ許可され、それ以外は exit 2 で拒否されます。

```bash
# PixAI の例（<tailnet-ipv4> はこのホストの Tailscale IPv4 に置き換える）
muse-ops secret-drop --site https://pixai.art --label PixAI --bind <tailnet-ipv4> --ttl 180

# 出力例（秘密情報以外の起動情報のみ）
# site: https://pixai.art
# label: PixAI
# expires_in: 180s
# secret-drop url: http://<tailnet-ipv4>:<port>/s/<one-time-token>
# ...（iPhone で URL を開き ID / パスワードを送信）...
# vault_xxxxxxxxxxxx
```

- 起動時に 32 バイト（256 bit）の CSPRNG token を base64url で生成し、`/s/<token>` に埋め込みます。token は 1 回の有効な POST で消費され、TTL 超過・使用済み・不正 token は拒否されます。token 比較は SHA-256 ハッシュの constant-time 比較です。
- フォームは日本語 UI・外部 CDN / スクリプトなしのインライン HTML。`Cache-Control: no-store`、CSP（`default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; ...`）、`X-Frame-Options: DENY`、`Referrer-Policy: no-referrer`、`X-Content-Type-Options: nosniff` を全レスポンスに付与します。
- Host ヘッダは実際に bind した `host:port` のみ許可。リクエストボディ上限は 64 KiB、ヘッダ上限 16 KiB、接続ごとにタイムアウトあり、リクエスト内容や token はログに残しません。
- 保存先は `~/.hermes/vault/`（`HERMES_HOME` / `--hermes-home` で変更可）。既存 `agent/vault_store.py` と同じ Fernet 暗号化（`vault.key` + `vault.json.enc`）、同じ origin 正規化、同じ `.vault.lock` flock を使い、既存アイテムを保持したまま `origin` に束縛した `login` アイテムを atomic に追記します。OS keychain に鍵を置く設定の vault では事前に `hermes vault key migrate --to file` が必要です。
- パスワード・ID は `zeroize` バッファで扱い、平文を一時ファイルへ書きません（atomic write の一時ファイルは暗号文と鍵のみ）。panic 時もペイロードを出力しないフックを設定します。
- 成功後は終了し、`hermes vault list` / `browser_vault action=list` から見える handle が発行されます。既存の `browser_vault` の fill でそのままログインに使えます。

| 環境変数 | CLI 引数 | 必須/任意 | 既定値 | 説明 |
|---|---|---|---|---|
| `HERMES_HOME` | `--hermes-home` | 任意 | `~/.hermes` | Vault の基準ディレクトリ（`<home>/vault`） |
| — | `--site` | 必須 | なし | Vault アイテムの origin（例: `https://pixai.art`。パスは origin に正規化） |
| — | `--label` | 任意 | site のホスト | 表示名（Vault の label） |
| — | `--bind` | 任意 | `127.0.0.1` | listen する loopback / tailnet IP（公開 IP・LAN IP は拒否） |
| — | `--port` | 任意 | `0` | listen ポート（`0` で空きポート自動選択） |
| — | `--ttl` | 任意 | `180` | URL の有効秒数（`1..=86400`） |

- 機能トグル: `secret_drop` は既定無効の opt-in。使用前に `muse-ops features enable secret_drop`（または `muse-ops features apply-profile full`）で有効化します。無効時は `secret-drop` が exit 3 になります。

### `muse-ops discord-profile`

最新の active Discord セッションと任意の usage API から Discord Bot の application description を生成し、前回から変化がある場合だけ `PATCH /applications/@me` します。`--refresh <usage|ctx|model|all>` で更新契機を分離しつつ、共通 state キャッシュ（`sessionCache` / `usageCache`）を使って常に description 全体を再構成・冪等更新します。

| 環境変数 | CLI 引数 | 必須/任意 | 既定値 | 説明 |
|---|---|---|---|---|
| `DISCORD_BOT_TOKEN` | — | 実更新時は必須（`--dry-run` は不要） | env → `$HERMES_ENV_PATH` | Discord Bot トークン |
| `OPENCODE_GO_API_KEY` | — | 任意 | env → `$HERMES_ENV_PATH` | OpenCode Go usage 取得用キー（未設定時は usage 行省略） |
| `DISCORD_PROFILE_REFRESH` | `--refresh` | 任意 | `all` | 更新契機（`usage` / `ctx` / `model` / `all`） |
| `HERMES_HOME` | `--hermes-home` | 任意 | `~/.hermes` | 各種既定パスの基準ディレクトリ |
| `HERMES_STATE_DB` | `--state-db` | 任意 | `$HERMES_HOME/state.db` | Hermes SQLite セッション DB パス |
| `HERMES_CONFIG_PATH` | `--config-path` | 任意 | `$HERMES_HOME/config.yaml` | Hermes `config.yaml` パス |
| `HERMES_SESSIONS_JSON` | `--sessions-json` | 任意 | `$HERMES_HOME/sessions/sessions.json` | セッション単位の `/model` 上書き参照先 |
| `HERMES_ENV_PATH` | `--env-path` | 任意 | `$HERMES_HOME/.env` | シークレットのフォールバック参照先 |
| `DISCORD_PROFILE_STATE_PATH` | `--state-path` | 任意 | `$HERMES_HOME/cache/discord_profile_state.json` | 前回 description / `sessionCache` / `usageCache` 保存先（atomic write） |
| `DISCORD_API_BASE` | `--discord-api-base` | 任意 | `https://discord.com/api/v10` | Discord API ベース URL |
| `DISCORD_USER_AGENT` | `--discord-user-agent` | 任意 | `DiscordBot (https://github.com/Parumezatizu/haribote-muse, 0.1)` | Discord API 送信時の `User-Agent` |
| `OPENCODE_USAGE_URL` | `--opencode-usage-url` | 任意 | `https://opencode.ai/zen/go/v1/usage` | usage 取得エンドポイント URL |
| `MUSE_OPS_CONTEXT_LENGTH` | `--context-length` | 任意 | `config.yaml` → 組み込み表 → `256000` | コンテキスト上限トークン数の明示上書き |

- **推奨運用（契機分離）**:
  - **usage（1分毎）**: `scripts/muse-ops-discord-profile-usage.sh`（`--refresh usage`）を Hermes cron `every 1m` で実行
  - **ctx（応答後即時） / model（モデル・effort 変更時）**: `hooks/discord-profile-sync/` を `~/.hermes/hooks/discord-profile-sync/` へ配置し、`agent:end`・`command:model`・`command:reasoning`・軽量ファイル監視（picker 変更捕捉）で自動起動
- `--dry-run`: Discord へ送らず、生成した description とデータ元を出力
- 変化なしなら PATCH しません。API 失敗・429 は秘密情報を出さずに stderr へエラーを出して exit 1

```bash
# 確認のみ
muse-ops discord-profile --dry-run

# 1分毎 usage 更新用 Hermes cron 登録例
hermes cron create "every 1m" --name "muse-discord-profile-usage" --no-agent \
  --script muse-ops-discord-profile-usage.sh --no-wrap-response --catch-up off
```

### `muse-ops thread-watch-gc`（終了済み watcher の自動 GC）

古い `paused` な `t3-watch-*` cron ジョブ、対応する `t3_watch_auto_*.sh`、完了/待機マーカーを安全に掃除します。

| CLI 引数 | 既定値 | 説明 |
|---|---|---|
| `--older-than-days <N>` | `7` | この日数以上経過した paused ジョブ / 孤立スクリプト / マーカーを対象にする |
| `--dry-run` | `false` | 削除予定だけを表示し、cron・スクリプト・マーカーを変更しない |
| `--json` | `false` | `removedCronJobs` / `removedScripts` / `removedMarkers` / `skippedProtected` / `skippedRecent` を JSON 出力 |
| `--hermes-home` / `--hermes-bin` / `--state-dir` / `--events-file` / `--t3-db` / `--now` | 各既定 | テスト・分離実行用の上書き |

- 保護対象: 稼働中（enabled / 非 paused）の cron が使うスクリプト・スレッド、未処理の `events.jsonl` イベントに紐づくスレッド、T3 state DB 上で running/waiting 等のアクティブスレッド。保護したものは `skippedProtected` に理由付きで記録します。

### `muse-ops verify-thread`（親検証の決定論的 CLI）

T3 SQLite を読み取り専用で集計し、虚偽完了・成果物実在・Linux 制約を機械検証します。

```bash
muse-ops verify-thread <thread-id> \
  [--task <task-id>] [--check-path <path> ...] [--check-commit <sha> ...] \
  [--linux-only] [--record] [--json] [--t3-db <path>] [--tasks-dir <path>]
```

- 集計: `file_change` 件数、`command_execution` 件数、`error`/`terminal_failure` 件数、実行開始時刻（最古 run の `requested_at` / スレッド作成時刻）、worktree、`git status --short`
- `file_change == 0 && command_execution == 0` の場合は `verdict: "SUSPECT_FALSE_REPORT"`（exit 1）
- `--check-path`: 実在・サイズ・mtime（実行開始後か）・SHA256 を検査
- `--check-commit`: `git cat-file -t <sha>` が `commit` であることを検査
- `--linux-only`: スレッドの turn item / message 履歴から `C:\` パスや tailnet IP への SSH 痕跡を検査し、違反があれば `FAIL`
- `--record`: 紐づく task（または `--task` 指定タスク）の `artifacts.json` と `log.jsonl` に検証結果を追記
- exit code: `0` = PASS、`1` = FAIL / SUSPECT_FALSE_REPORT、`2` = 引数・DB・収集エラー

### `muse-ops capacity [--json]`（並列実行・クォータ保護ゲート）

T3 state DB のアクティブスレッド・稼働中サブエージェント数と、クォータスナップショット（既定 `~/.t3/quota-plugin/snapshot.json`、`--quota-snapshot` / `--quota-url` で上書き）を集約し、並列実行の可否を返します。

- 主なフィールド: `activeThreads`, `activeGeminiThreads`, `activeSubagents`, `maxParallel`（既定 2）, `lowQuotaPercent`（既定 15）, `quota`, `geminiMinRemainingPercent`, `allowParallel`, `reasons`, `recommended {action, fallbackModel, message}`
- `activeGeminiThreads >= maxParallel` または Gemini 残量 `<= lowQuotaPercent` または provider status 異常で `allowParallel: false` とし、`serialize` / `fallback_deepseek` / `serialize_or_fallback`（fallback 例: `opencode-go/deepseek-v4.1-flash`）を返します。スナップショットが無い場合は警告付きでクォータ判定をスキップします。

### `muse-ops stats [--days N] [--json]`（運用テレメトリ集計）

`events.jsonl`・`task_store`・T3 SQLite から、期間内（既定7日、`--now` で基準時刻を上書き可）のモデル別完了率、503/429 エラー率、平均所要時間、イベントの verify/dismiss 率、未検証滞留時間、タスクの blocked/stale/受入条件進捗をローカル集計します。`--events-file` / `--tasks-dir` / `--t3-db` で対象を上書きできます。

### `muse-ops inmu-route`（inmu 応答ルーター）

定型フレーズ応答用の Engramer メモリ（JSON）と、一般雑談・ロールプレイ応答用のローカル LLM（llama.cpp OpenAI 互換 server、既定 `http://127.0.0.1:8123` / `gemma4-atmos-sft`）を分離ルーティングする純 Rust サブコマンドです。サブコマンド名 `inmu-route`、機能 ID `inmu_route`、`--mode gay`、JSON の `route: "gay"` / `fallback_reason: "mode_gay"` は後方互換のための識別子で、`gay` はフォールバック LLM 強制モードを指します。入力プロンプトを chat テンプレートに載せてトークン化し、メモリの最長 suffix lookup がヒットすれば貪欲生成で即答（`route=engramer`）、未ヒットなら `/v1/chat/completions` へフォールバック（`route=gay`）します。Python 実行時依存はありません。

```bash
# メモリとトークナイザを既定ディレクトリへ配置
install -d ~/.local/share/muse-ops/inmu-route
cp <dataset>/engram_chat_v3/engram_router_memory.json ~/.local/share/muse-ops/inmu-route/
cp <dataset>/tokenizer/gemma4-12b/tokenizer.json ~/.local/share/muse-ops/inmu-route/

# 実行例
muse-ops inmu-route ask "114514の読み方教えて"
muse-ops inmu-route ask "114514の読み方教えて" --json
# => {"route":"engramer","answer":"いいよ、こいよ","prompt":"114514の読み方教えて","engramer_tokens":[...],"engramer_hit":true,"fallback_used":false}
muse-ops inmu-route ask "朝のあいさつは？" --mode gay --base-url http://127.0.0.1:8123 --json
```

- 主なフラグ/環境変数: `--memory`（`MUSE_INMU_MEMORY`）、`--tokenizer`（`MUSE_INMU_TOKENIZER`）、`--base-url`（`MUSE_INMU_BASE_URL`）、`--model`（`MUSE_INMU_MODEL`、既定 `gemma4-atmos-sft`）、`--max-tokens`（既定 128）、`--timeout-secs`、`--mode auto|engramer|gay`、`--json`、`--verbose`。
- `--json` のエラー時も `error` フィールド付き JSON を返し非ゼロ終了します。`--mode engramer` はサーバー無しで動作します。
- 詳細（メモリ JSON 形式・ルーティング仕様・llama-server 例・検証コマンド・既知の制約）は [`docs/INMU_ROUTE.md`](docs/INMU_ROUTE.md) を参照。
- 機能トグル: `inmu_route`（既定無効の opt-in。`muse-ops features enable inmu_route` / `apply-profile full` で有効化、無効時は exit 3）。

### `muse-ops sanitize-check`（公開前サニタイズ検査）

追跡ファイル（または `--path` / `--include-untracked`）を走査し、個人ホームパス、17〜20桁の Discord snowflake ID、tailnet CGNAT / プライベート LAN IP、API キー・Discord webhook URL・秘密鍵 PEM を検出します。

```bash
cargo run --quiet -- sanitize-check --root . --include-untracked --json
# ok=true / findings=[] なら exit 0、検出時は exit 1
```

- プレースホルダ表記（`<DISCORD_CHAT_ID>`, `<DISCORD_USER_ID>`, `~/project/...`, `/home/<user>/...`, `<tailnet-ipv4>` 等）は許可されます。
- `Cargo.lock` のチェックサム等は誤検知しないよう snowflake 検査から除外しています。

### `muse-ops mcp`（MCP stdio サーバー）

`muse-ops mcp` は newline-delimited JSON-RPC 2.0（1 行 1 メッセージ）の MCP stdio サーバーを起動し、Haribote Muse の運用ツールを `muse_*` 名で公開します。stdout には JSON-RPC レスポンス／通知だけを書き、ログやエラーは stderr に出します。

```bash
muse-ops mcp [--read-only] [--allow-tools a,b] \
  [--tasks-dir <path>] [--todo-file <path>] [--events-file <path>] [--hermes-home <path>]
```

| オプション | 説明 |
|---|---|
| `--read-only` | 書き込み系ツールを `tools/list` に出さず、`tools/call` でも拒否する（推奨） |
| `--allow-tools <comma-separated>` | 指定したツールだけを公開する（`--enable-tool <name>` はエイリアス。複数指定可） |
| `--tasks-dir` / `--todo-file` / `--events-file` / `--hermes-home` | 各データのパス上書き（省略時は環境変数・既定パス） |

公開ツール（10 本）:

| ツール名 | 種別 | 説明 |
|---|---|---|
| `muse_todo_list` | read | 手動 TODO 一覧（status / project 部分一致 / includeArchived） |
| `muse_tasks_list` | read | task_store のタスク一覧（status / source / project / limit / includeArchived） |
| `muse_task_get` | read | タスク詳細、artifacts、直近ログ、brief 先頭 32KB |
| `muse_inbox_list` | read | 完了イベント受信箱一覧（state / status / limit） |
| `muse_cron_list` | read | `<hermes_home>/cron/jobs.json` の cron 一覧（includeDisabled / enabledOnly） |
| `muse_todo_create` | write | 手動タスク作成（task_store + legacy `todo.json` ミラー） |
| `muse_todo_update` | write | 手動タスクの status / note 更新（ミラー反映） |
| `muse_task_note` | write | タスクの note 追記・更新 |
| `muse_inbox_verify` | write | 実物確認済みイベントを verified にする（実物を確認してから呼ぶ） |
| `muse_inbox_dismiss` | write | イベントを理由付きで dismissed にする |

登録例（MCP クライアントの stdio サーバー設定。`command` は PATH 上の `muse-ops` かインストール先バイナリへのパスに置き換える）:

```json
{
  "mcpServers": {
    "muse-ops": {
      "command": "muse-ops",
      "args": ["mcp", "--read-only"]
    }
  }
}
```

- T3 Code の環境 MCP に登録する場合も同じ `command` / `args` を指定します。書き込みが必要な場合のみ `--read-only` を外し、`--allow-tools` で必要なツールだけに絞ってください。
- Pi ハーネス経由で使う場合は、Pi 側の MCP 設定（`~/.pi/agent/mcp.json`）への登録も別途必要です。
- 機能トグル: `mcp_server`（既定有効、`task_store` に依存）。無効時は `muse-ops mcp` が exit 3 になります。

### 統合ブランチ（P0/P1）の live 導入手順とロールバック

**このリポジトリでの実装・テスト・コミットは live 環境（`~/.local/bin/muse-ops`、`~/.hermes/plugins`、scripts、cron、config、実データ）を変更しません。** 適用は親の最終確認後に以下を実行します。

```bash
# 1) 現行 live のバックアップ（タイムスタンプ付き）
TS=$(date +%Y%m%d-%H%M%S)
cp -a ~/.local/bin/muse-ops ~/.local/bin/muse-ops.bak-$TS
cp -a ~/.hermes/plugins/t3-thread-watch ~/.hermes/plugins/t3-thread-watch.bak-$TS 2>/dev/null || true

# 2) 検証
cd ~/project/haribote-muse
cargo test
python3 -m unittest -v tests/plugin/test_t3_thread_watch.py
cargo run --quiet -- sanitize-check --root . --include-untracked --json

# 3) バイナリとプラグインを配備（config.yaml は自動変更しない）
cargo build --release
install -Dm755 target/release/muse-ops ~/.local/bin/muse-ops
bash scripts/install-t3-thread-watch-plugin.sh install

# 4) ~/.hermes/config.yaml の plugins.entries.t3-thread-watch に設定が入っていることを確認
#    （実IDはconfig側に置き、repoへ書かない）
#    plugins:
#      enabled: [t3-thread-watch]
#      entries:
#        t3-thread-watch:
#          allow_gateway_injection: true
#          settings:
#            discord_chat_id: "<DISCORD_CHAT_ID>"
#            discord_user_id: "<DISCORD_USER_ID>"
#            poll_seconds: 5

# 5) 反映と疎通確認
hermes gateway restart
diff -u ~/.hermes/plugins/t3-thread-watch/__init__.py plugins/t3-thread-watch/__init__.py
muse-ops capacity --json
muse-ops stats --days 7 --json
muse-ops sanitize-check --root . --include-untracked --json
muse-ops thread-watch-gc --older-than-days 7 --dry-run --json
```

- データ互換: `events.jsonl` / `todo.json` / `todo-cache.json` / `service-watch` state / `error-watch` state / `task_store` の既存 JSON/JSONL 形式は維持し、次回書き込み時に `0700` ディレクトリ・`0600` ファイルへ統一されます（初回適用前に必要なら `~/.local/share/muse-ops/` と `~/.config/muse-ops/` をバックアップしてください）。
- P0-1 の live ドリフト解消: `scripts/install-t3-thread-watch-plugin.sh install` 実行後、live plugin と `plugins/t3-thread-watch/__init__.py` の差分はゼロになります（Discord ID は `DEFAULT_DISCORD_*` ではなく config / 環境変数で指定）。
- 旧 per-thread `error-watch` cron / 単発ラッパーは、`muse-ops error-watch --active --to-inbox --once` の単一 cron へ移行後、`muse-ops thread-watch-gc --dry-run` で確認しながら整理します。

**ロールバック手順**:

```bash
# plugin をバックアップから戻す
bash scripts/install-t3-thread-watch-plugin.sh rollback ~/.hermes/plugins/t3-thread-watch.bak-<TIMESTAMP>
# バイナリを旧版へ戻す
cp -a ~/.local/bin/muse-ops.bak-<TIMESTAMP> ~/.local/bin/muse-ops
# gateway 再起動
hermes gateway restart
```

- 新サブコマンド（`thread-watch-gc` / `verify-thread` / `capacity` / `stats` / `sanitize-check`）は追加のみで、旧バイナリへ戻しても既存データの読み取り・既存 CLI は継続利用できます。新形式の state JSON（マルチ `service-watch` 等）を旧バイナリで読む場合は使用しないでください。

## 関連リポジトリ

- https://github.com/Parumezatizu/babelea-memory-consolidator
- https://github.com/Parumezatizu/t3code-memory-plugin

## セキュリティと非公開対象

以下のローカル設定・機密データはリポジトリに含めず、各ホストのローカルファイル（`.env` は `chmod 600`）で管理してください。

- 各種トークン・API キー（`.env` 実値、T3 Code 認証データ）
- ホスト固有設定（`config.yaml`、Tailscale IP、ホスト名、Discord ユーザー ID）
- セッション履歴・キャッシュ・長期記憶ストア・個人メモリ（`MEMORY.md` / `USER.md`）
- `~/.config/muse-ops/features.json` などのローカル機能設定（秘匿値は書かず、ID 類は plugin settings / 環境変数で指定）

## ライセンス

MIT（`Cargo.toml` 記載）。
