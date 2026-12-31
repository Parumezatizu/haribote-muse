# Changelog

このファイルは Haribote Muse のリリース用変更履歴です。[Keep a Changelog](https://keepachangelog.com/ja/1.1.0/) の形式を参考に、実際のコミット（短縮 hash）と実装済み機能だけを日付別に記録しています。日付はすべて JST (UTC+9) 基準です。

機能の詳細は [`docs/FEATURES.md`](docs/FEATURES.md)、公開前の検証項目と実測結果は [`docs/RELEASE_CHECKLIST.md`](docs/RELEASE_CHECKLIST.md) を参照してください。

## 2026-12-31 (JST) — `muse-ops mcp` 追加・公開準備

### Added

- `muse-ops mcp` — MCP stdio サーバー（機能 ID `mcp_server`）
  - TODO・タスク永続ストア・完了受信箱・Hermes cron 状態を MCP ツールとして公開し、JSON-RPC over stdio で応答（`src/mcp.rs`, `tests/mcp.rs`）。
  - `--read-only`（読み取り専用モード）、`--allow-tools`（`--enable-tool` エイリアス）で公開ツールを制限可能。
  - 機能トグル `mcp_server` は既定有効（`task_store` に依存）。`config/features.example.json` は全 18 機能を有効化する構成に更新。

### Changed

- 機能カタログを全 18 機能に更新（`mcp_server` 追加に伴う `README.md` / `docs/FEATURES.md` / `config/features.example.json` の整合）。
- `inmu-route` 関連ドキュメント・ヘルプ文言の表現を公開向けに中立化（CLI 識別子 `inmu-route` / `inmu_route` / `--mode gay` と JSON フィールド値は後方互換のため維持）。
- MIT `LICENSE` を追加し、GitHub Actions CI（`cargo test` / Python plugin unittest / `sanitize-check`）を `.github/workflows/ci.yml` に追加。

## 2026-12-28 (JST) — `a6a9c40`, `ff69e17`, `324527c`, `7145c5c`（master 統合）

### Added

- リリース用 CHANGELOG と README からの参照リンク (`a6a9c40`)
  - `CHANGELOG.md` を追加し、日付別・実コミット基準の変更履歴を記録。
- `muse-ops secret-drop` — tailnet 限定ワンタイム Vault 投入フォーム (`ff69e17`, `324527c`)
  - loopback / Tailscale CGNAT / tailnet ULA にだけ bind し、1 回限りの URL フォームから Hermes Vault の `login` アイテムを直接保存（`secret_drop`）。
  - Fernet 互換暗号化、`.vault.lock` flock、atomic write、token の SHA-256 constant-time 照合、zeroize バッファ、HTTP 制限・CSP・no-store を実装。
  - 実シークレット・認証情報・実 tailnet IP は含めず、機能とテストのみを公開。
  - 機能トグル `secret_drop` は**既定無効（opt-in）**。`muse-ops features enable secret_drop` または `apply-profile full` で有効化。
- `muse-ops inmu-route` — Engramer メモリ + llama.cpp フォールバックのルーター (`7145c5c`)
  - 純 Rust のトークン化・最長 suffix lookup・貪欲生成でメモリヒットを即答し、未ヒット時は OpenAI 互換 `/v1/chat/completions` へフォールバック（`inmu_route`）。
  - メモリ JSON / tokenizer パス、base URL、model、mode（`auto` / `engramer` / `gay`）、timeout、`--json` を CLI 引数・環境変数で設定可能。
  - 詳細仕様を [`docs/INMU_ROUTE.md`](docs/INMU_ROUTE.md) に追加。
  - 機能トグル `inmu_route` は**既定無効（opt-in）**。`muse-ops features enable inmu_route` または `apply-profile full` で有効化。

### Changed

- 機能カタログを全 17 機能に拡張し、既存 15 機能は既定有効を維持したまま、新規 2 機能（`secret_drop`, `inmu_route`）は既定無効・`full` プロファイル/`config/features.example.json` で有効化する安全側の既定に統一。
- `docs/FEATURES.md` / `docs/RELEASE_CHECKLIST.md` / `docs/architecture.md` / `README.md` を新機能・既定値・プロファイルに合わせて更新。

### Verification

- `cargo test`（既定機能・全機能とも feature フラグなしの単一構成）: **140 passed, 0 failed**
- `muse-ops sanitize-check --root . --include-untracked --json`: `ok: true`, `findings: []`（62 files scanned）
- `cargo clippy --all-targets --all-features -- -D warnings`: 新規ファイルに警告なし。既存ファイル（`src/*.rs`, `tests/todo.rs`）に master 時点からの既存警告 21 件があり、無関係ファイルは変更していない。
- `cargo fmt --check`: 新規ファイルを含め master 時点の既存ファイルが現行 rustfmt（1.11.0）と不一致。無関係ファイルの一括整形は行っていない。

## 2026-12-25 (JST) — `e31e4a3`, `f5583d3`, `1cd6be1`, `a95460d`, `33f8f05`, `b559245`, `4da2daf`, `5a7d9ae`, `825756b`

### Added

- 環境設定の汎用化、Discord プロフィール同期、スレッドウォッチャー自動登録 (`e31e4a3`)
  - 全サブコマンド共通の設定解決順序（CLI 引数 > 環境変数 > `$HERMES_HOME/.env` > 組み込み既定値）と `HERMES_HOME` 基準のパス展開を導入。
  - `muse-ops thread-watch-ensure` と Hermes gateway plugin `plugins/t3-thread-watch/` を追加し、T3 スレッド起動・送信直後の cron watcher 自動登録・再アームを実装（`thread_watch_auto`、`thread_watch`）。
  - `hooks/discord-profile-sync/` と `scripts/muse-ops-discord-profile-usage.sh` を追加し、Discord Bot プロフィールの ctx/model 即時同期と usage 定期更新に対応（`discord_profile`）。
- 公開ドキュメントの整備とホスト固有参照の除去 (`f5583d3`)
- `todo` / `inbox` ダッシュボードと T3 完了 wake 配線 (`1cd6be1`)
  - `muse-ops todo` の TODO/案件ダッシュボードと Discord `/todo` コマンドを追加（`todo`）。
  - `muse-ops event` / `muse-ops inbox` の完了・承認待ち・エラーイベント受信箱（`event_inbox`）と、Hermes gateway plugin が未処理イベントを Discord DM セッションへ wake 注入する配線（`inbox_wake`）を追加。
  - `scripts/install-t3-thread-watch-plugin.sh` の install / rollback ヘルパーを追加。
- `error-watch`（stateful dedup 付き）(`a95460d`)
  - T3 state DB の error / terminal_failure から 503 / 502 / 429 等の新規エラーを検出し、状態ファイルで重複通知を抑止する `muse-ops error-watch` と cron ラッパーを追加（`error_watch`）。
- per-task 永続ストアと T3 メインスレッド同期 (`33f8f05`, `b559245`)
  - `muse-ops task` のタスク専用永続ストア（`task.json` / `brief.md` / `log.jsonl` / `artifacts.json`）を追加し、`todo` / `inbox` と統合（`task_store`）。
  - T3 state DB からトップレベルのメインエージェントスレッドを読み取り専用で永続ストアへ冪等同期する機能を追加 (`b559245`)。
- P0/P1 統合 (`5a7d9ae`)
  - `muse-ops sanitize-check`: 公開前サニタイズ検査（個人パス・Discord snowflake ID・private IP・秘密情報）（`sanitize_check`）。
  - `muse-ops thread-watch-gc`: 古い paused watcher cron / 自動スクリプト / マーカーの GC（`thread_watch_gc`）。
  - `muse-ops verify-thread`: 親検証 CLI（file_change / command_execution 件数、成果物、commit、Linux 制約）（`verify_thread`）。
  - `muse-ops capacity`: 並列実行・クォータ保護ゲート（`capacity`）。
  - `muse-ops stats`: 運用テレメトリ集計（`stats`）。
  - 承認待ち・質問待ちの検知（`needs_approval` イベント）、`error-watch --active` / `--to-inbox`、`service-watch` のマルチターゲット設定（`service_watch`）を追加。
  - 状態ファイルの排他制御（`flock`）と `0700` / `0600`・原子的書き込み、同時実行テスト（`tests/concurrency.rs`）を追加。
- 全 15 機能の opt-in トグルとプロファイル公開 (`825756b`)
  - `muse-ops features list/status/enable/disable/apply-profile/is-enabled` と `~/.config/muse-ops/features.json` による機能選択を追加。設定なしでは全機能有効（後方互換）。
  - プロファイル `minimal`（2 機能）/ `core`（13 機能）/ `full`（全 15 機能）を追加。
  - 無効な機能の直接 CLI は exit 3、cron ラッパーは無出力・exit 0、plugin / hook は登録・実行をスキップ。依存関係の自動有効化と無効化拒否を実装。
  - `config/features.example.json`、[`docs/FEATURES.md`](docs/FEATURES.md)、[`docs/RELEASE_CHECKLIST.md`](docs/RELEASE_CHECKLIST.md) を追加。
  - 全 15 機能 ID: `task_store`, `todo`, `event_inbox`, `thread_watch`, `thread_watch_auto`, `thread_watch_gc`, `inbox_wake`, `error_watch`, `service_watch`, `verify_thread`, `capacity`, `stats`, `discord_profile`, `tailnet_forward`, `sanitize_check`。

### Changed

- `4da2daf` で `feat/error-watch` を `feat/p0-p1-integration` へマージ。
- 既存のデータ形式（`events.jsonl` / `todo.json` / `service-watch` state / `error-watch` state / `task_store`）を維持したまま、書き込み時の権限と原子的書き込みを統一 (`5a7d9ae`)。

### Verification（[docs/RELEASE_CHECKLIST.md](docs/RELEASE_CHECKLIST.md) の実測記録）

- `cargo test`: **107 passed, 0 failed**
- `python3 -m unittest discover -s tests/plugin`: **25 tests OK**
- `muse-ops sanitize-check --root . --include-untracked --json`: `ok: true`, `findings: []`
- `cargo build --release`: 成功

※ 上記は `docs/RELEASE_CHECKLIST.md` に記録された 2026-12-25 時点の実測値の転記です。この CHANGELOG 追加時に再テストを実施した記録ではありません。

## 2026-12-24 (JST) — `7bc5317`, `e8df0a0`, `be12786`

### Added

- 初期スナップショット (`7bc5317`)
  - Haribote Muse 運用スタックの初期構成（Python 製の thread-watch / service-watch / tailnet-forward スクリプト、Hermes 用スキル、systemd unit 例、`docs/architecture.md`、`config/.env.example`）を登録。
- Python ops スクリプトから Rust `muse-ops` バイナリへの置き換え (`e8df0a0`)
  - `thread_watch` / `service_watch` / `tailnet_forward` を Rust 実装へ移行し、`Cargo.toml` / `Cargo.lock` と結合テスト `tests/cli.rs` を追加。
  - cron 用ラッパー `scripts/muse-ops-thread-watch.sh` / `scripts/muse-ops-service-watch.sh` を追加。
- `discord-profile` updater サブコマンド (`be12786`)
  - Discord Bot プロフィール（ctx / model / usage）を更新する `muse-ops discord-profile`、`scripts/muse-ops-discord-profile.sh`、`tests/discord_profile.rs` を追加（`discord_profile`）。

## Unreleased

- なし（現時点で未リリースの変更はありません。変更を追加したらこの節へ記載してください）。

---

- 日付は JST (UTC+9) 基準です。
- 機能の詳細（全 17 機能 ID・依存・無効化時の挙動・プロファイル）: [`docs/FEATURES.md`](docs/FEATURES.md)
- 検証詳細（テスト実出力・サニタイズ確認・公開前チェックリスト）: [`docs/RELEASE_CHECKLIST.md`](docs/RELEASE_CHECKLIST.md)
