# Haribote Muse アーキテクチャ

## スコープ

このリポジトリは、Hermes Agent と T3 Code を連携させて常駐運用するための運用補助層（オーケストレーション手順、スレッド/サービス監視、閉域網中継、Discord プロフィール同期、systemd テンプレート）を提供します。

## 層構造

```
                     ┌──────────────────────────────┐
  Discord DM ──────▶ │ Hermes Gateway（受付窓口）    │
                     │ 受付・即答・承認・振り分け    │
                     └─────────────┬────────────────┘
                                   │
              ┌────────────────────┼────────────────────┐
              ▼                    ▼                    ▼
      T3 Code threads      delegate_task        直接実行（承認系）
      （リポジトリ作業）     （調査・非開発）     （削除/設定変更など）
              │
              ▼
       完了 watcher / サービス監視（Hermes cron, no-agent）

  記憶（任意構成例: babelea-memory-consolidator）
    Tier 1 SSOT（合意済み決定・環境仕様）
    Tier 2 episodes（整理済み履歴）
    Tier 3 thread history（生ログ）
  エージェント固有の対話設定は Hermes 内蔵メモリ（MEMORY.md / USER.md）
```

## 担当分界

- **Hermes（窓口エージェント）**: 受け付け、即答、タスクの切り分け、T3 への委託、進捗監視、成果物の実物確認、承認仲介、最終報告。リポジトリの直接編集はしない。
- **T3 Code**: リポジトリの編集・ビルド・テスト・レビュー。委託時は自己完結したブリーフを渡す。
- **完了報告の検証**: T3 の完了メッセージは自己申告として扱い、主張されたパス・バイナリ・テスト件数・git 状態を実物で確認してからユーザーに報告する。

## セキュリティ / アクセス

- 認証情報は `.env` など権限 600 のローカルファイルにのみ置き、git には入れない。
- ローカル常駐サービスは `127.0.0.1` バインドを基本とする。
- 遠隔アクセスは Tailscale 等の閉域網経由のみ。LAN 公開はしない。
- ブラウザ側 UI が直接別ポートを見る構成（例: 記憶パネル）は、必要なポートだけ `muse-ops tailnet-forward` で閉域網 IP 限定中継する。
- Discord の許可ユーザーは表示名ではなく数値 ID で固定する。

## 監視と状態同期

- **機能トグル**: ここに挙げる監視・同期・検証機能は `muse-ops features` と `~/.config/muse-ops/features.json` で個別に有効/無効化できる（全 18 機能のうち既定 16 機能は有効、`secret_drop` / `inmu_route` は既定で無効の opt-in）。無効な CLI は exit 3、cron ラッパー・plugin フック・hook はスキップする。詳細は [`docs/FEATURES.md`](FEATURES.md)。
- **スレッド完了 watcher**: Rust バイナリ `muse-ops thread-watch`（Hermes cron からは `scripts/muse-ops-thread-watch.sh` 経由）を定期実行（既定: `every 1m`, `--repeat 1440`, no-agent）。`completed` / `failed` / `cancelled` / `interrupted` / `rolled_back` で終了通知を 1 回出し、`JOB_ID` 指定時は自分のジョブを pause する。`plugins/t3-thread-watch/` を有効化すると、`t3_thread_launch` / `t3_thread_send` の直後に `muse-ops thread-watch-ensure` が自動実行される。
- **サービス死活監視**: `muse-ops service-watch`（Hermes cron からは `scripts/muse-ops-service-watch.sh` 経由）。`T3_SERVICE_NAME`（既定 `t3code.service`）の `systemctl --user is-active` と `T3_HEALTH_URL`（既定 `http://127.0.0.1:3773/`）を確認し、ダウン/復旧時のみ通知。
- **T3 エラー監視**: `muse-ops error-watch`（Hermes cron からは `scripts/muse-ops-error-watch.sh` 経由）。T3 state DB の `error` / `terminal_failure` 項目からメッセージを抽出し、`--thread-id` ごとの 503 / Service Unavailable 等の新規一致だけを stdout に出力する（該当なしは無出力 exit 0、状態ファイルで重複抑止）。`thread-watch` の完了イベント/plugin wake とは独立して並行運用する。
- **Discord プロフィール同期**: `muse-ops discord-profile` が最新のアクティブセッション情報と任意の usage API をもとに Bot の application description を冪等更新する。`hooks/discord-profile-sync/` で応答完了・モデル変更時に即時更新し、`scripts/muse-ops-discord-profile-usage.sh` で usage を定期更新する。
- **注意**: スレッドが `waiting` でも `waitingForInput` / `pendingRequestCount > 0` の場合は承認待ちであり完了ではない。watcher はこの状態では通知しない。

## 記憶の責務分界（運用例）

- 共有したい確定事項（環境・設計決定・再発防止策）は外部の長期記憶（Tier 1 SSOT 等）に 1 本化する。
- エージェント固有の対話設定や個別メモリは Hermes 内蔵メモリに留める。
- 作業中の一時メモは永続化しない。
- 内蔵メモリから外部長期記憶への一括エクスポートはしない。

## モデル運用ガイドライン（一般則）

- T3 Code 作業はタスクの重さ・コスト・クォータに応じてモデルを明示指定する（`orchestrator_capabilities` で利用可能な provider/model を確認）。
- 推論モデルや thinking/effort オプションはモデル特性に合わせて指定し、過剰な思考コストを避ける。
- 設計・調査タスクでは、メインエージェントはオーケストレーションに専念し、ワーカーへ明示的にモデルと完了条件を指定して委任する。
- クォータ共有のあるプロバイダ群を使う場合は、長時間オーケストレーションとワーカーで別枠モデルを使い分ける。
