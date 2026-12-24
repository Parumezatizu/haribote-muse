# Haribote Muse (ハリボテMuse) — Muse 運用スタック

Hermes Agent を Discord 窓口にし、T3 Code にリポジトリ作業を委託し、babelea の長期記憶と組み合わせて常駐エージェント「Muse」として動かすための**個人運用スタック**です。

> **OpenRig は別概念・別リポジトリ**です。OpenRig はアバター生成・編集ツール本体であり、このリポジトリには含めません。

## 現在の状態

- 非公開（private）の初期スナップショット
- 公開用にsanitize済みのスクリプト・スキル・ドキュメントのみを収録
- 認証情報、個人記憶、会話履歴、ローカル固有のIP/IDは含めない

## 構成

- **入口**: Discord DM → Hermes Gateway（受付・即答・タスク振り分け・承認仲介）
- **実行**: T3 Code threads（リポジトリ作業） / Hermes delegate_task（非開発タスク）
- **記憶**: babelea-consolidated（Tier 1 SSOT / Tier 2 episodes / Tier 3 thread history）。個人の好みは Hermes 内蔵メモリのみ
- **監視・中継**: Rust バイナリ `muse-ops`（thread-watch / service-watch / tailnet-forward）
- **外部公開なし**: daemon は loopback、遠隔アクセスは Tailscale 限定（詳細は `docs/architecture.md`）

## ディレクトリ

```
Cargo.toml / Cargo.lock              Rust crate（バイナリ名 muse-ops）
src/                                 Rust 実装
tests/cli.rs                         結合テスト
scripts/muse-ops-thread-watch.sh     Hermes cron 用の薄いラッパー
scripts/muse-ops-service-watch.sh    Hermes cron 用の薄いラッパー
scripts/muse-ops-discord-profile.sh  Hermes cron 用の薄いラッパー
systemd/*.service.example            systemd user unit 例
config/.env.example                  環境変数の名前だけのサンプル
docs/architecture.md                 全体アーキテクチャ
docs/publication-inventory.md        公開化に向けた棚卸し（作業用）
skills/                              Muse で使っている自作/改変スキル
```

## ビルドと配置

```bash
cargo test
cargo build --release
install -Dm755 target/release/muse-ops ~/.local/bin/muse-ops
```

## サブコマンド

### `muse-ops thread-watch`

T3 Code の1スレッドを監視し、終了時のみ最終応答とリンクを1回出力します。

- 環境変数: `THREAD_ID`（必須）、`JOB_ID`（任意、通知後に `hermes cron pause`）、`T3_BIN`（任意）、`HERMES_BIN`（任意）、`STATE_DIR`（既定 `~/.hermes/cache`）
- 実行中・承認待ち（`pendingRequestCount > 0` / `waitingForInput`）・一時的なCLI異常時は無出力で exit 0
- `completed|failed|cancelled|interrupted|rolled_back` で終了通知し、`t3_watch_done_<THREAD_ID>.marker` により重複を防止

Hermes cron の `--script` は `.sh/.bash` 以外をPythonとして実行するため、ラッパーを使います。

```bash
THREAD_ID=<thread-id> JOB_ID=<cron-job-id> \
STATE_DIR=~/.hermes/cache \
scripts/muse-ops-thread-watch.sh
```

バイナリは環境変数 `MUSE_OPS_BIN` で上書き可能（既定 `~/.local/bin/muse-ops`）。cron 登録例:

```bash
hermes cron create "every 5m" --name "t3-watch-<name>" --no-agent \
  --script muse-ops-thread-watch.sh --deliver discord:<chat_id> \
  --no-wrap-response --catch-up off --repeat 288
```

### `muse-ops service-watch`

T3 Code サービスの死活を監視し、平常時は無出力、ダウン時/復旧時のみ通知します。

- 環境変数: `T3_SERVICE_NAME`（既定 `t3code.service`）、`T3_HEALTH_URL`（既定 `http://127.0.0.1:3773/`）、`STATE_PATH`（既定 `~/.hermes/cache/t3_service_watch_state.json`）
- `systemctl --user is-active <service>` と HTTP GET の両方が正常なら healthy
- 状態は JSON ファイルに保存

```bash
scripts/muse-ops-service-watch.sh
```

### `muse-ops tailnet-forward`

指定した listen address だけに bind し、TCP を双方向中継します。LAN には bind しません。

- 環境変数: `FORWARD_LISTEN_HOSTS`（カンマ区切り、必須）、`FORWARD_PORTS`（既定 `3773,18796`）、`FORWARD_TARGET_HOST`（既定 `127.0.0.1`）
- `systemd/t3-tailnet-forward.service.example` を参照（Rust バイナリを直接 exec）

```bash
FORWARD_LISTEN_HOSTS=<tailscale-ipv4>,<tailscale-ipv6> \
  ~/.local/bin/muse-ops tailnet-forward
```

### `muse-ops discord-profile`

最新の active Discord セッションと OpenCode Go usage から Discord Bot「Muse」のプロフィール（application description）を生成し、前回から変化がある場合だけ `PATCH /applications/@me` します。

- 表示内容（400文字以内に安全に切り詰め）:
  - モデルと effort（`config.yaml` の `agent.reasoning_overrides` → `agent.reasoning_effort` の順で解決）
  - 現在のコンテキスト使用量（`state.db` の最新 Discord セッション、`model_config._usage_anchor` とメッセージ差分から算出）
  - OpenCode Go usage（5h / 週 / 月。取得失敗時は状態ファイルの古いキャッシュを使用、無ければ行を省略）
- 環境変数: `HERMES_HOME`、`HERMES_STATE_DB`、`HERMES_CONFIG_PATH`、`HERMES_ENV_PATH`、`DISCORD_PROFILE_STATE_PATH`（既定 `$HERMES_HOME/cache/discord_profile_state.json`）、`DISCORD_API_BASE`（既定 `https://discord.com/api/v10`）、`OPENCODE_USAGE_URL`、`OPENCODE_GO_API_KEY` / `DISCORD_BOT_TOKEN`（env または `$HERMES_HOME/.env`）
- `--dry-run`: Discord へ送らず、生成した description とデータ元を出力
- 変化なしなら PATCH しません。API 失敗・429 は秘密情報を出さずに stderr へエラーを出して exit 1

```bash
# 確認のみ
~/.local/bin/muse-ops discord-profile --dry-run

# 更新（Hermes cron からは薄いラッパー経由）
~/.local/bin/muse-ops discord-profile

# Hermes cron 登録例（live 設定は手動で追加）
hermes cron create "every 5m" --name "discord-profile" --no-agent \
  --script muse-ops-discord-profile.sh --no-wrap-response --catch-up off
```

## 関連リポジトリ（既存の公開repo）

- https://github.com/Parumezatizu/babelea-memory-consolidator
- https://github.com/Parumezatizu/t3code-memory-plugin
- https://github.com/Parumezatizu/t3code-quota-plugin
- https://github.com/Parumezatizu/t3code-subagent-roster
- https://github.com/Parumezatizu/t3code-unbound

## 含めないもの（private/local に残すもの）

`.env` の実値、`config.yaml`、個人メモリ（MEMORY.md / USER.md）、babelea の個人ストア・履歴、T3 の認証データ、会話ログ・キャッシュ、Tailscale IP・マシン名・Discord ID・個人パス、権利不明の生成アセット。

## ライセンス

未定（初期 private snapshot）。
