# 公開リリースチェックリスト（全機能公開 + 機能取捨選択）

対象リポジトリ: `Parumezatizu/haribote-muse`（PUBLIC）
作業ブランチ: `release/public-all-features`（base: `feat/p0-p1-integration` = `5a7d9ae`）
このチェックリストは公開前に実物・実テスト出力で確認した結果を記録します。live 環境は変更していません。

## 1. 全機能の公開カバレッジ

| 機能 / アセット | 実体（公開 repo 内） | 機能 ID | テスト / 検証 | 状態 |
|---|---|---|---|---|
| thread-watch | `src/thread_watch.rs`, `scripts/muse-ops-thread-watch.sh` | `thread_watch` | `tests/cli.rs`, `tests/p0_watch_and_gc.rs`, `tests/todo.rs` | 確認済み |
| thread-watch-ensure（自動登録） | `src/thread_watch_ensure.rs`, plugin `post_tool_call` | `thread_watch_auto` | `tests/cli.rs`, `tests/plugin/test_t3_thread_watch.py` | 確認済み |
| thread-watch-gc | `src/thread_watch_gc.rs` | `thread_watch_gc` | `tests/p0_watch_and_gc.rs` | 確認済み |
| event / inbox 受信箱 | `src/events.rs` | `event_inbox` | `tests/todo.rs`, `tests/concurrency.rs` | 確認済み |
| inbox wake（完了・承認待ち・provider_error wake） | `plugins/t3-thread-watch/__init__.py` | `inbox_wake` | `tests/plugin/test_t3_thread_watch.py` | 確認済み |
| Discord `/todo` | `plugins/t3-thread-watch/__init__.py` | `todo` | `tests/plugin/test_t3_thread_watch.py` | 確認済み |
| task ストア / T3 メインスレッド同期 | `src/task_store.rs` | `task_store` | `tests/task_store.rs` | 確認済み |
| todo ダッシュボード（HTML/JSON 含む） | `src/todo.rs` | `todo` | `tests/todo.rs`, `tests/cli.rs` | 確認済み |
| error-watch（`--active` / `--to-inbox` 含む） | `src/error_watch.rs`, `scripts/muse-ops-error-watch.sh` | `error_watch` | `tests/error_watch.rs`, `tests/p1_features.rs` | 確認済み |
| service-watch（マルチターゲット含む） | `src/service_watch.rs`, `scripts/muse-ops-service-watch.sh` | `service_watch` | `tests/cli.rs`, `tests/p1_features.rs` | 確認済み |
| verify-thread | `src/verify_thread.rs` | `verify_thread` | `tests/p1_features.rs` | 確認済み |
| capacity | `src/capacity.rs` | `capacity` | `tests/p2_features.rs` | 確認済み |
| stats | `src/stats.rs` | `stats` | `tests/p2_features.rs` | 確認済み |
| discord-profile + hook + usage wrapper | `src/discord_profile.rs`, `hooks/discord-profile-sync/`, `scripts/muse-ops-discord-profile*.sh` | `discord_profile` | `tests/discord_profile.rs`, `tests/plugin/test_discord_profile_hook.py` | 確認済み |
| tailnet-forward + systemd 例 | `src/tailnet_forward.rs`, `systemd/t3-tailnet-forward.service.example` | `tailnet_forward` | `tests/cli.rs` | 確認済み |
| secret-drop | `src/secret_drop.rs` | `secret_drop` | `tests/secret_drop.rs`, `tests/cli.rs`, `tests/features.rs` | 確認済み |
| inmu-route | `src/inmu_route.rs`, `docs/INMU_ROUTE.md` | `inmu_route` | `tests/inmu_route.rs`, `tests/cli.rs`, `tests/features.rs` | 確認済み |
| MCP stdio サーバー（mcp） | `src/mcp.rs` | `mcp_server` | `tests/mcp.rs`, `tests/features.rs` | 確認済み |
| sanitize-check | `src/sanitize_check.rs` | `sanitize_check` | `tests/sanitize_check.rs` | 確認済み |
| features（一覧・状態・トグル・プロファイル・機械判定） | `src/features.rs`, `config/features.example.json`, `docs/FEATURES.md` | 常時利用可 | `tests/features.rs`（12 テスト） | 確認済み |
| plugin install / rollback スクリプト | `scripts/install-t3-thread-watch-plugin.sh` | `thread_watch_auto` 等 | shell syntax / 内容確認 | 確認済み |
| systemd メモリデーモン例 | `systemd/t3-memory-daemon.service.example` | トグル対象外（参考 unit） | 実物確認 | 確認済み |
| skills | `skills/autonomous-ai-agents/t3-code-delegation/`, `skills/creative/live2d-avatar-production/` | トグル対象外（文書資産） | 実物確認 | 確認済み |
| ドキュメント | `README.md`, `docs/architecture.md`, `docs/FEATURES.md`, `docs/RELEASE_CHECKLIST.md`, `config/.env.example` | — | 実物確認 | 確認済み |

## 2. live 環境と repo の差分確認（読み取りのみ、live 未変更）

- `~/.hermes/plugins/t3-thread-watch/` は旧版（v0.2.0）で、repo 版（v0.3.0）より古い。旧 live 版には個人 Discord ID のハードコードが残っているため公開対象外とし、repo 版（ID は settings / 環境変数、features トグル対応、`/todo`・承認待ち wake 含む）を正とする。
- `~/.hermes/scripts/muse-ops-thread-watch.sh` / `service-watch.sh` / `discord-profile*.sh` は変更前 repo 版と一致。repo 側で features 尊重のガードを追加した（live は未更新）。
- `~/.hermes/scripts/muse-ops-error-watch.sh` は live には未配置（repo には汎用ラッパーあり）。live の `t3_watch_*.sh` はスレッド固有の生成スクリプト/移行前ラッパーであり、スレッド ID や個人パスを含むため公開しない。
- `~/.hermes/scripts/t3_watch_auto_*.sh` は `thread-watch-ensure` が実行時に生成する成果物（スレッド ID・個人パス入り）なので公開しない。
- `~/.hermes/hooks/discord-profile-sync/` は変更前 repo 版と一致。repo 側で `discord_profile` 機能チェックを追加した。
- `~/.hermes/plugins/` 配下の他プラグイン（`rustcrawl`, `hermes-mobile-app-connector` 等）は本リポジトリの対象外。
- `~/.config/muse-ops/todo.json`、`~/.local/share/muse-ops/`、`~/.hermes/cache/`、`~/.hermes/cron/`、`~/.hermes/config.yaml`、`.env`、`docs/internal/` は実行時データ・ローカル設定・内部メモであり公開しない（`.gitignore` と `sanitize-check` で保護）。
- 作業開始時点で live に `~/.config/muse-ops/features.json` は無く、既存 15 機能は既定どおり有効（新規 `secret_drop` / `inmu_route` は既定無効）。

## 3. サニタイズ / 秘密情報チェック

- [x] 個人ホームパス（実ユーザー名を含むホームディレクトリ表記）が repo に無い
- [x] Discord snowflake ID が repo に無い（`<DISCORD_CHAT_ID>` / `<DISCORD_USER_ID>` 等のプレースホルダのみ）
- [x] Tailscale CGNAT / private LAN IP の実値が repo に無い
- [x] トークン・API キー・Webhook URL・秘密鍵 PEM が repo に無い
- [x] `docs/internal/` が追跡されていない（`.gitignore` 済み）
- [x] `features.json` のサンプル（`config/features.example.json`）には真偽値のみで秘密情報が無い
- [x] `muse-ops sanitize-check --root . --include-untracked --json` が `ok: true` / `findings: []`

実測結果（実装・テスト・commit 前の作業ツリー、54 files scanned）:

```json
{
  "ok": true,
  "checkedAt": "2026-12-25T13:38:51.838484+00:00",
  "root": ".",
  "scannedFiles": 54,
  "findings": []
}
```

## 4. 機能トグル実動作の確認

- [x] `features list --json`: 全 18 機能、ID / 名前 / 説明 / カテゴリ / default / enabled / 依存 / 有効化・無効化コマンドを出力
- [x] `features status [ID] [--json]`: 全体サマリ・個別詳細を出力
- [x] `features enable/disable`: `~/.config/muse-ops/features.json`（`--features-file` 上書き可）へ原子的書き込み（0700/0600）、冪等、不明 ID は exit 2、依存違反は exit 2
- [x] `features apply-profile minimal|core|full`: プロファイル別の機能セット（`full` は全 18 機能）を適用、不正プロファイルは exit 2
- [x] `features is-enabled <ID>`: exit 0=enabled / 1=disabled / 2=unknown
- [x] 無効な CLI コマンドは exit 3 + 有効化案内（`--features-file` / 環境変数 / 既定パスすべて対応）
- [x] plugin（Python）が features 設定を読み、無効な `post_tool_call` / inbox wake ポーラー・`pre_gateway_dispatch` / `/todo` を登録せず実行時も skip
- [x] `hooks/discord-profile-sync` が `discord_profile` 無効時に起動を skip
- [x] cron ラッパー（thread-watch / service-watch / error-watch / discord-profile / usage）が無効時に無出力・exit 0
- [x] 設定ファイルなし = 既定 16 機能有効（`mcp_server` 含む）・`secret_drop` / `inmu_route` は無効（opt-in）
- 2026-12-31 追記: `muse-ops mcp`（機能 ID `mcp_server`、`src/mcp.rs` / `tests/mcp.rs`）を追加し、カタログは全 18 機能（既定有効 16 機能）に更新。
- [x] 壊れた features ファイル: Rust CLI は exit 1 で明示エラー、plugin / hook は警告して全機能有効へフォールバック

## 5. テスト・ビルド実出力

### 2026-12-28 (JST) master 統合後（secret-drop / inmu-route / CHANGELOG 取り込み）

- `cargo test`（単一構成で全テスト）: **140 passed, 0 failed**
  - 内訳: unit 52 / cli 13 / concurrency 2 / discord_profile 11 / error_watch 8 / features 12 / inmu_route 10 / p0_watch_and_gc 3 / p1_features 3 / p2_features 2 / sanitize_check 2 / secret_drop 5 / task_store 10 / todo 7
- `muse-ops sanitize-check --root . --include-untracked --json`: `ok: true`, `findings: []`（62 files scanned）
- `cargo clippy --all-targets --all-features -- -D warnings`: 新規ファイルの警告なし。既存ファイルの master 時点からの既存警告により非ゼロ終了。
- `cargo fmt --check`: 既存ファイルが現行 rustfmt 1.11.0 と不一致のため非ゼロ終了（無関係ファイルは未整形）。

### 2026-12-25 (JST) 公開リリース時点（履歴）

環境: Linux, Rust toolchain (`cargo`), Python 3。すべてこの worktree で実行。

- `cargo test`: **107 passed, 0 failed**
  - unittests: 34 passed
  - `tests/cli.rs`: 13 passed
  - `tests/concurrency.rs`: 2 passed
  - `tests/discord_profile.rs`: 11 passed
  - `tests/error_watch.rs`: 8 passed
  - `tests/features.rs`: 12 passed（新規）
  - `tests/p0_watch_and_gc.rs`: 3 passed
  - `tests/p1_features.rs`: 3 passed
  - `tests/p2_features.rs`: 2 passed
  - `tests/sanitize_check.rs`: 2 passed
  - `tests/task_store.rs`: 10 passed
  - `tests/todo.rs`: 7 passed
- `cargo build --release`: 成功（`target/release/muse-ops`, 7,700,504 bytes）
- `python3 -m unittest discover -s tests/plugin`: **25 tests OK**
  - `test_t3_thread_watch.py`: 20 tests（既存 10 + 機能トグル 10）
  - `test_discord_profile_hook.py`: 5 tests（新規）
- `muse-ops sanitize-check --root . --include-untracked --json`: `ok: true`, `findings: []`
- 追加テスト: `tests/features.rs` が list / status / enable / disable / profile / 不正 ID / 依存 / 不正 JSON / env・CLI 上書き / クロス機能ガード / cron ラッパー skip を網羅

## 6. 公開前の最終チェック（親がマージ・push 前に実施）

- [ ] `git status --short` がクリーン（意図した変更のみ commit 済み）
- [ ] `git log -1 --oneline` が `release/public-all-features` の成果物を指す
- [ ] `cargo test` / `cargo build --release` / Python テスト / `sanitize-check` を再実行して全パス
- [ ] `git diff master..release/public-all-features --stat` で全機能・docs・tests が含まれることを確認
- [ ] live 環境（`~/.local/bin/muse-ops`, plugin, config, cron, 実データ）が未変更であることを確認
- [ ] `master` へマージ後、公開 repo 側で `sanitize-check` と README / docs のリンク切れを確認
- [ ] 必要に応じて live へは別手順（バックアップ + `features apply-profile` で選択したプロファイル）で適用する

## 7. ロールバック（公開/適用後）

- 公開 repo: マージコミットを revert すれば master は公開済み `f5583d3` 相当の内容へ戻る。
- 機能トグル: `muse-ops features apply-profile full` または `features.json` 削除で従来の全機能有効動作へ戻る（後方互換）。
- plugin/hook: `scripts/install-t3-thread-watch-plugin.sh rollback <backup-dir>` と hook ディレクトリのバックアップ復元。
