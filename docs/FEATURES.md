# 機能カタログとトグル（Features）

`haribote-muse` に実装済みの全機能を一覧化し、利用者が自分の環境に必要なものだけを選んで有効化できるようにするための仕組みです。

## 基本方針

- **既定 16 機能は有効（後方互換）**。設定ファイルが無い環境では従来どおり動きます。
- **新規の `secret_drop` / `inmu_route` は既定で無効（opt-in / 安全側）**。`features enable <id>`、`features apply-profile full`、または `features.json` で明示的に有効化します。
- 機能の有効/無効は `~/.config/muse-ops/features.json`（1 ファイル、JSON）で管理します。
- `muse-ops features` サブコマンドで調査・切替・プロファイル適用ができます。
- **明示的な CLI 利用は拒否、自動処理はスキップ** を基本方針とします。
  - 無効化された機能のコマンドを直接実行すると、stderr に理由と有効化コマンドを出して **exit 3** で終了します。
  - cron ラッパー（`scripts/muse-ops-*.sh`）は無効時に **無出力・exit 0** でスキップします。
  - Hermes gateway plugin（`plugins/t3-thread-watch`）は無効な機能のフック・コマンドを登録せず、実行時チェックでもスキップします。
  - `hooks/discord-profile-sync` は `discord_profile` 無効時に更新処理を起動しません。
  - `muse-ops features` 自体は常に利用可能です。
- 依存関係があります。`features enable` は必要な依存機能を自動で有効化し、`features disable` は依存する機能が有効な間はエラーで拒否します。手動編集で依存が欠けた場合も、依存先を含めて無効（effective disabled）として扱い、理由を表示します。
- 設定ファイルが壊れている場合、Rust CLI は明示エラー（exit 1）にします。plugin / hook は警告ログを出して全機能有効へフォールバックします（ゲートウェイを止めないため）。

## 設定ファイル

解決優先順位（上位が優先）:

1. `--features-file <path>`（グローバル CLI 引数。`muse-ops features ...` の後ろにも書けます）
2. 環境変数 `MUSE_OPS_FEATURES_FILE`
3. plugin 設定 `t3-thread-watch.settings.features_file`（plugin/hook のみ）
4. 既定パス `~/.config/muse-ops/features.json`

書き込み時は `0700` ディレクトリ・`0600` ファイルで、一時ファイル + `fsync` + `rename` による原子的書き込みを行います（`flock` 併用）。機能設定に秘密情報は書きません。

### スキーマ

```json
{
  "version": 1,
  "profile": "custom",
  "features": {
    "task_store": true,
    "todo": true,
    "event_inbox": true,
    "thread_watch": true,
    "thread_watch_auto": true,
    "thread_watch_gc": true,
    "inbox_wake": true,
    "error_watch": true,
    "service_watch": true,
    "verify_thread": true,
    "capacity": true,
    "stats": true,
    "discord_profile": false,
    "tailnet_forward": false,
    "mcp_server": true,
    "secret_drop": true,
    "inmu_route": true,
    "sanitize_check": true
  }
}
```

- `features` に無い ID は各機能の既定値（既定 16 機能は `true`、`secret_drop` / `inmu_route` は `false`）として扱います。
- `profile` は目安のラベルです。`features` が空で `profile` だけ書かれた `{"profile":"core"}` 形式も受理します。
- 全機能 true の例は [`config/features.example.json`](../config/features.example.json) を参照してください。

## コマンド

```bash
# 全機能の一覧（ID / 状態 / カテゴリ / 既定 / 依存 / コマンド）
muse-ops features list
muse-ops features list --json

# 全体サマリ / 個別詳細
muse-ops features status
muse-ops features status thread_watch
muse-ops features status todo --json

# 個別トグル（冪等。不明 ID は exit 2）
muse-ops features enable inbox_wake
muse-ops features disable tailnet_forward

# プロファイル適用
muse-ops features apply-profile minimal
muse-ops features apply-profile core
muse-ops features apply-profile full

# 機械判定（exit code: 0=enabled, 1=disabled, 2=unknown/error）
muse-ops features is-enabled thread_watch
muse-ops features is-enabled todo --json

# 別ファイルを使う
muse-ops --features-file /path/to/features.json features list
```

`features list --json` の各要素には `id`, `name`, `description`, `category`, `default`,
`enabled`（依存込みの実効値）, `configuredEnabled`, `source`（`config` / `default`）,
`dependencies`, `commands`, `hooks`, `assets`, `notes`, `profiles`,
`enableCommand`, `disableCommand` が含まれます。

## 機能一覧

| ID | 名前 / 目的 | カテゴリ | 対応コマンド・フック・アセット | 依存 | 既定 |
|---|---|---|---|---|---|
| `task_store` | タスク永続ストア（task.json / brief.md / log.jsonl / artifacts.json、T3 メインスレッド自動同期） | core | `muse-ops task` | なし | 有効 |
| `todo` | TODO/案件ダッシュボード（手動タスク・T3・受信箱の統合表示） | core | `muse-ops todo`, Discord `/todo`（plugin） | `task_store` | 有効 |
| `event_inbox` | 完了・承認待ち・provider エラーイベントの受信箱 | core | `muse-ops event`, `muse-ops inbox` | なし | 有効 |
| `thread_watch` | T3 スレッド終了・承認待ちの検知（stdout 通知なし、イベント記録と cron pause） | watcher | `muse-ops thread-watch`, `scripts/muse-ops-thread-watch.sh` | `event_inbox` | 有効 |
| `thread_watch_auto` | T3 起動/送信直後の cron watcher 自動登録・再アーム | watcher | `muse-ops thread-watch-ensure`, plugin `post_tool_call` フック, `scripts/install-t3-thread-watch-plugin.sh` | `thread_watch` | 有効 |
| `thread_watch_gc` | 古い paused watcher cron / 自動スクリプト / マーカーの GC | watcher | `muse-ops thread-watch-gc` | `thread_watch` | 有効 |
| `inbox_wake` | 未処理イベントを Discord DM セッションへ wake 注入（完了・承認待ち・エラー専用プロンプト） | watcher | plugin `pre_gateway_dispatch` + 背景ポーラー | `event_inbox` | 有効 |
| `error_watch` | T3 state DB の error / terminal_failure から 503/502/429 等の新規検知 | watcher | `muse-ops error-watch`, `scripts/muse-ops-error-watch.sh` | なし（`--to-inbox` は `event_inbox` が必要） | 有効 |
| `service_watch` | systemd --user ユニット + HTTP ヘルスの死活監視 | watcher | `muse-ops service-watch`, `scripts/muse-ops-service-watch.sh` | なし | 有効 |
| `verify_thread` | 親検証 CLI（file_change/command_execution 件数、成果物、commit、Linux 制約） | verification | `muse-ops verify-thread` | なし（`--record` は `task_store` が必要） | 有効 |
| `capacity` | 並列実行・クォータ保護ゲート | operations | `muse-ops capacity` | なし | 有効 |
| `stats` | 運用テレメトリ集計（完了率・エラー率・滞留・受入進捗） | operations | `muse-ops stats` | なし | 有効 |
| `discord_profile` | Discord Bot プロフィール同期（ctx/model/usage 分離更新） | integration | `muse-ops discord-profile`, `scripts/muse-ops-discord-profile*.sh`, `hooks/discord-profile-sync` | なし | 有効 |
| `tailnet_forward` | Tailnet 限定 TCP 中継（loopback へ転送） | integration | `muse-ops tailnet-forward`, `systemd/t3-tailnet-forward.service.example` | なし | 有効 |
| `mcp_server` | MCP stdio サーバー（`muse_todo_*` / `muse_task_*` / `muse_inbox_*` / `muse_cron_list` の 10 ツール公開、`--read-only` 対応） | integration | `muse-ops mcp`（`src/mcp.rs`） | `task_store` | 有効 |
| `secret_drop` | tailnet 限定の単回 URL フォームからログイン ID/パスワードを Hermes Vault へ直接保存 | integration | `muse-ops secret-drop` | なし | 無効（opt-in） |
| `inmu_route` | inmu ルーター（Engramer メモリ優先・未ヒット時 llama.cpp フォールバック） | integration | `muse-ops inmu-route` | なし | 無効（opt-in） |
| `sanitize_check` | 公開前サニタイズ検査（個人パス・Discord ID・private IP・秘密情報） | verification | `muse-ops sanitize-check` | なし | 有効 |

### 無効化時の挙動の詳細

| 機能 | 直接 CLI | 自動処理 |
|---|---|---|
| `thread_watch` | exit 3 + 有効化案内 | cron ラッパーは exit 0 無出力。plugin の自動登録も依存関係で抑止 |
| `thread_watch_auto` | `thread-watch-ensure` が exit 3 | plugin は `post_tool_call` フックを登録しない（実行時も skip） |
| `thread_watch_gc` | `thread-watch-gc` が exit 3 | — |
| `inbox_wake` | — | plugin は背景ポーラーを起動せず `pre_gateway_dispatch` も登録しない。実行時も CLI を呼ばず skip |
| `todo` | `todo` が exit 3 | plugin は `/todo` コマンドを登録しない。実行時は無効メッセージを返す。todo 表示内の受信箱参照は `event_inbox` 無効時に skip |
| `event_inbox` | `event` / `inbox` が exit 3 | `thread_watch` / `inbox_wake` は依存として無効。`error-watch --to-inbox` は exit 3 |
| `task_store` | `task` が exit 3 | `todo` は依存として無効。`verify-thread --record` は exit 3 |
| `error_watch` | `error-watch` が exit 3 | cron ラッパーは exit 0 無出力 |
| `service_watch` | `service-watch` が exit 3 | cron ラッパーは exit 0 無出力 |
| `discord_profile` | `discord-profile` が exit 3 | hook は更新を起動しない。cron ラッパーは exit 0 無出力 |
| `tailnet_forward` | `tailnet-forward` が exit 3 | systemd unit は別途 `systemctl --user disable --now` で停止する |
| `mcp_server` | `mcp` が exit 3 | — |
| `secret_drop` | `secret-drop` が exit 3 | — |
| `inmu_route` | `inmu-route` が exit 3 | — |
| `verify_thread` / `capacity` / `stats` / `sanitize_check` | 各コマンドが exit 3 | — |

## プロファイル

| プロファイル | 含まれる機能 | 用途 |
|---|---|---|
| `minimal` | `sanitize_check`, `task_store` | まず公開前検査とタスク保存だけ使う最小構成。通知・監視・外部連携なし |
| `core` | `minimal` + `todo`, `event_inbox`, `thread_watch`, `thread_watch_auto`, `thread_watch_gc`, `inbox_wake`, `error_watch`, `service_watch`, `verify_thread`, `capacity`, `stats`, `mcp_server` | T3 監視・受信箱・plugin wake・MCP stdio サーバーまで含む標準運用。Discord プロフィール同期と tailnet 中継は含まない |
| `full` | 全 18 機能 | このリポジトリの全機能を有効化（opt-in の `secret_drop` / `inmu_route` も含む） |

```bash
muse-ops features apply-profile minimal   # => sanitize_check + task_store
muse-ops features apply-profile core      # => Discord profile / tailnet forward / secret-drop / inmu-route 以外の 14 機能
muse-ops features apply-profile full      # => 全 18 機能
```

## セットアップ例（必要な機能だけ入れる）

```bash
# 1) ビルドと配置（バイナリは共通）
cargo build --release
install -Dm755 target/release/muse-ops ~/.local/bin/muse-ops

# 2) プロファイルを選ぶ（または features enable/disable で個別調整）
muse-ops features apply-profile minimal
muse-ops features list

# 3) 選んだ機能に応じて周辺アセットを配置する
#  - thread_watch / thread_watch_auto / inbox_wake / todo を使う場合のみ plugin を配置
scripts/install-t3-thread-watch-plugin.sh install
#  - discord_profile を使う場合のみ hook と cron ラッパーを配置
#    cp -a hooks/discord-profile-sync ~/.hermes/hooks/
#    cp scripts/muse-ops-discord-profile*.sh ~/.hermes/scripts/
#  - tailnet_forward を使う場合のみ systemd unit を配置
#    cp systemd/t3-tailnet-forward.service.example ~/.config/systemd/user/t3-tailnet-forward.service
#  - service_watch / error_watch / thread_watch の cron は使うものだけ登録
#    cp scripts/muse-ops-service-watch.sh ~/.hermes/scripts/
#    cp scripts/muse-ops-error-watch.sh ~/.hermes/scripts/
#    cp scripts/muse-ops-thread-watch.sh ~/.hermes/scripts/
```

plugin を配置済みでも、`features.json` で `thread_watch_auto` / `inbox_wake` / `todo` を無効にすれば該当フック・コマンドは登録されません。cron ラッパーも無効時は何もせず exit 0 で戻ります。

## 関連アセット（トグル対象外を含む）

| アセット | 対応機能 / 扱い |
|---|---|
| `plugins/t3-thread-watch/` | `thread_watch_auto`（`post_tool_call`）, `inbox_wake`（背景ポーラー + `pre_gateway_dispatch`）, `todo`（`/todo`）。承認待ち・provider エラー専用 wake プロンプトも `inbox_wake` に含む |
| `scripts/install-t3-thread-watch-plugin.sh` | plugin の安全な install / rollback ヘルパー（`thread_watch_auto` 等で使用） |
| `scripts/muse-ops-thread-watch.sh` | `thread_watch` 用 cron ラッパー（無効時 exit 0） |
| `scripts/muse-ops-service-watch.sh` | `service_watch` 用 cron ラッパー（無効時 exit 0） |
| `scripts/muse-ops-error-watch.sh` | `error_watch` 用 cron ラッパー（無効時 exit 0） |
| `scripts/muse-ops-discord-profile.sh` / `-usage.sh` | `discord_profile` 用 cron ラッパー（無効時 exit 0） |
| `hooks/discord-profile-sync/` | `discord_profile` の Gateway Event Hook（無効時は処理を起動しない） |
| `systemd/t3-tailnet-forward.service.example` | `tailnet_forward` の unit テンプレート |
| `systemd/t3-memory-daemon.service.example` | 任意の外部長期記憶デーモン（例: `babelea-memory-consolidator`）用の参考 unit。muse-ops の機能トグル対象外 |
| `skills/t3-code-delegation/SKILL.md` | Hermes 用スキル（ドキュメント資産。トグル対象外） |
| `skills/creative/live2d-avatar-production/` | Hermes 用スキルと参照資料（ドキュメント資産。トグル対象外） |
| `config/.env.example` / `config/features.example.json` | 環境変数名サンプル / 機能設定サンプル |

## プライバシーとセキュリティの注意

- **個人 ID・個人パス・トークン・Discord ユーザー/チャット ID・Tailscale IP をリポジトリや `features.json` に書かないでください。**
- Discord のチャット/ユーザー ID は plugin settings（`~/.hermes/config.yaml` の `plugins.entries.t3-thread-watch.settings`）または環境変数（`T3_WAKE_DISCORD_CHAT_ID` / `T3_WAKE_DISCORD_USER_ID`）で指定します。
- トークン類は `chmod 600` の `.env` や環境変数で管理し、`features.json` には真偽値だけを保存します。
- `features.json` は `muse-ops features` 経由で書き込むと `0700` ディレクトリ / `0600` ファイルになります。
- 公開前に `muse-ops sanitize-check --root . --include-untracked --json` を必ず実行し、`ok: true` を確認してください。
- 詳細な確認項目は [`docs/RELEASE_CHECKLIST.md`](RELEASE_CHECKLIST.md) を参照してください。
