# Haribote Muse (ハリボテMuse) — Muse 運用スタック

Hermes Agent を窓口にし、T3 Code にリポジトリ作業を委託し、長期記憶デーモン（例: `babelea-memory-consolidator`）と組み合わせて常駐エージェントとして運用するための**汎用運用スタック**です。

> **OpenRig は別概念・別リポジトリ**です。このリポジトリには含めません。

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
- **記憶（任意）**: `babelea-consolidated` 等（Tier 1 SSOT / Tier 2 episodes / Tier 3 thread history）。個人の好みは Hermes 内蔵メモリのみ
- **監視・中継**: Rust バイナリ `muse-ops`（`thread-watch` / `service-watch` / `tailnet-forward` / `discord-profile`）
- **外部公開なし**: daemon は loopback、遠隔アクセスは Tailscale 等の閉域網限定（詳細は `docs/architecture.md`）

## ディレクトリ

```
Cargo.toml / Cargo.lock              Rust crate（バイナリ名 muse-ops）
src/                                 Rust 実装
tests/                               結合テスト（cli.rs / discord_profile.rs）
scripts/muse-ops-thread-watch.sh     Hermes cron 用の薄いラッパー
scripts/muse-ops-service-watch.sh    Hermes cron 用の薄いラッパー
scripts/muse-ops-discord-profile.sh        Hermes cron 用の薄いラッパー
scripts/muse-ops-discord-profile-usage.sh  1分毎 usage 更新用の薄いラッパー
hooks/discord-profile-sync/                Hermes Gateway Event Hook（ctx/model 即時同期）
plugins/t3-thread-watch/                   Hermes Plugin（T3 launch/send 時の自動 watcher 登録）
systemd/*.service.example                  systemd user unit テンプレート
config/.env.example                        環境変数の名前だけのサンプル
docs/architecture.md                       全体アーキテクチャ
skills/                                    Hermes 用スキル
```

> `docs/internal/publication-inventory.md` は作成元の作業メモ（非公開想定）です。公開リポジトリへ出す際は除外してください。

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

1. **CLI 引数**（例: `--health-url`, `--state-dir`, `--hermes-home`）
2. **プロセス環境変数**（例: `T3_HEALTH_URL`, `STATE_DIR`, `HERMES_HOME`）
3. **`$HERMES_ENV_PATH`（既定 `$HERMES_HOME/.env`）** — `discord-profile` のシークレット（`DISCORD_BOT_TOKEN`, `OPENCODE_GO_API_KEY`）のみフォールバック参照
4. **組み込み既定値**（パス系は `HERMES_HOME` の値を基準に展開）

各サブコマンドの CLI 引数は `muse-ops <subcommand> --help` で確認できます。

## 環境変数・引数一覧

### 共通 / ラッパー

| 環境変数 | CLI 引数 | 必須/任意 | 既定値 | 説明 |
|---|---|---|---|---|
| `MUSE_OPS_BIN` | — | 任意 | `PATH` 上の `muse-ops` → `~/.local/bin/muse-ops` | `scripts/*.sh` が起動するバイナリパス |
| `HERMES_HOME` | `--hermes-home` | 任意 | `~/.hermes` | Hermes データディレクトリの基準パス |

### `muse-ops thread-watch`

T3 Code の 1 スレッドを監視し、終了時のみ最終応答を DeepSeek（OpenCode Go 経由）で簡潔に日本語要約してリンク付きで 1 回出力します。要約 API の失敗・タイムアウト・キー未設定時は生メッセージを最大 1200 文字へ短縮してフォールバック出力します（通知は落としません）。

| 環境変数 | CLI 引数 | 必須/任意 | 既定値 | 説明 |
|---|---|---|---|---|
| `THREAD_ID` | `--thread-id` | 必須（未指定時は無出力で exit 0） | なし | 監視対象の T3 Code スレッド ID |
| `JOB_ID` | `--job-id` | 任意 | なし | 通知後に `hermes cron pause` するジョブ ID |
| `T3_BIN` | `--t3-bin` | 任意 | `PATH` 上の `t3` → `~/.local/bin/t3` → `t3` | T3 CLI バイナリ |
| `HERMES_BIN` | `--hermes-bin` | 任意 | `PATH` 上の `hermes` → `~/.local/bin/hermes` → `hermes` | Hermes CLI バイナリ |
| `STATE_DIR` | `--state-dir` | 任意 | `$HERMES_HOME/cache` | 重複防止マーカー保存先 |
| `HERMES_HOME` | `--hermes-home` | 任意 | `~/.hermes` | `STATE_DIR` / `.env` 未指定時の基準ディレクトリ |
| `HERMES_ENV_PATH` | `--env-path` | 任意 | `$HERMES_HOME/.env` | `OPENCODE_GO_API_KEY` フォールバック参照先 |
| `OPENCODE_GO_API_KEY` | — | 任意 | env → `$HERMES_ENV_PATH` | DeepSeek 要約用 API キー（未設定時は短縮フォールバック） |
| `OPENCODE_GO_CHAT_URL` / `OPENCODE_GO_BASE_URL` | `--summarize-url` | 任意 | `https://opencode.ai/zen/go/v1/chat/completions` | Chat Completions URL |
| `THREAD_WATCH_SUMMARY_MODEL` | `--summary-model` | 任意 | `deepseek-v4.1-flash` | 要約に使用するモデル名 |
| `THREAD_WATCH_SUMMARY_TIMEOUT_SECS` | `--summary-timeout-secs` | 任意 | `20` | 要約 HTTP タイムアウト秒数 |
| `THREAD_WATCH_SUMMARIZE` | `--no-summarize` | 任意 | 有効 | `0`/`false` または `--no-summarize` で要約を無効化 |

- 実行中・承認待ち（`pendingRequestCount > 0` / `waitingForInput`）・一時的な CLI 異常時は無出力で exit 0
- `completed|failed|cancelled|interrupted|rolled_back` で終了通知し、`t3_watch_done_<THREAD_ID>.marker` により重複を防止
- OpenCode Go 経路向けに必要な `x-opencode-session` ヘッダを自動付与します
- Hermes cron の `--script` は `.sh/.bash` 以外を Python として実行するため、`scripts/muse-ops-thread-watch.sh` を経由します。

```bash
THREAD_ID=<thread-id> JOB_ID=<cron-job-id> \
scripts/muse-ops-thread-watch.sh

# cron 登録例（Hermes 使用時、1分毎・約24時間）
hermes cron create "every 1m" --name "t3-watch-<name>" --no-agent \
  --script muse-ops-thread-watch.sh --deliver discord:<chat_id> \
  --no-wrap-response --catch-up off --repeat 1440
```

### `muse-ops thread-watch-ensure`（自動ウォッチャー登録・再アーム）

指定した T3 Code スレッドに対する 1 分毎の Hermes cron ウォッチャーを冪等に作成・更新・再アームします。`plugins/t3-thread-watch/` を `~/.hermes/plugins/t3-thread-watch/` へ配置して `hermes plugins enable t3-thread-watch` を実行すると、Muse からの `t3_thread_launch` / `t3_thread_send` の直後に `post_tool_call` フック経由で自動実行されます。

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

- `systemctl --user is-active <service>` と HTTP GET（2xx/3xx）の両方が正常なら healthy

```bash
scripts/muse-ops-service-watch.sh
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

## 関連リポジトリ（例）

- https://github.com/Parumezatizu/babelea-memory-consolidator
- https://github.com/Parumezatizu/t3code-memory-plugin
- https://github.com/Parumezatizu/t3code-quota-plugin
- https://github.com/Parumezatizu/t3code-subagent-roster
- https://github.com/Parumezatizu/t3code-unbound

## 含めないもの（private/local に残すもの）

`.env` の実値、`config.yaml`、個人メモリ（`MEMORY.md` / `USER.md`）、長期記憶ストア・履歴、T3 の認証データ、会話ログ・キャッシュ、Tailscale IP・マシン名・Discord ID・個人パス、権利不明の生成アセット。

## ライセンス

MIT（`Cargo.toml` 記載）。
