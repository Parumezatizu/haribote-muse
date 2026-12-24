# ハリボテMuse アーキテクチャ（作業メモ）

## 概念の境界

- **ハリボテMuse（このリポジトリ）**: 常駐エージェントを運用するためのオーケストレーション・監視・記憶連携・アクセス制御の層。
- **OpenRig**: 立ち絵からアバターを生成・編集する別プロダクト。別リポジトリで管理する。

## 層構造

```
                     ┌──────────────────────────────┐
  Discord DM ──────▶ │ Hermes Gateway（Muse 窓口）  │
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

  記憶: babelea-consolidated
    Tier 1 SSOT（合意済み決定・環境仕様）
    Tier 2 episodes（整理済み履歴）
    Tier 3 thread history（生ログ）
  個人の好み・口調のみ Hermes 内蔵メモリ（MEMORY.md / USER.md）
```

## 担当分界

- **Hermes/Muse**: 受け付け、即答、タスクの切り分け、T3 への委託、進捗監視、成果物の実物確認、承認仲介、最終報告。リポジトリの直接編集はしない。
- **T3 Code**: リポジトリの編集・ビルド・テスト・レビュー。委託時は自己完結したブリーフを渡す。
- **完了報告の検証**: T3 の完了メッセージは自己申告として扱い、主張されたパス・バイナリ・テスト件数・git状態を実物で確認してからユーザーに報告する。

## セキュリティ / アクセス

- 認証情報は `.env` など権限600のローカルファイルにのみ置き、gitには入れない。
- ローカル常駐サービスは 127.0.0.1 バインドを基本とする。
- 遠隔アクセスは Tailscale 経由のみ。LAN 公開はしない。
- ブラウザ側UIが直接別ポートを見る構成（例: 記憶パネル）は、必要なポートだけ Tailscale 限定 forwarder で中継する。
- Discord の許可ユーザーは表示名ではなく数値IDで固定する。

## 監視

- **スレッド完了 watcher**: Rust バイナリ `muse-ops thread-watch`（Hermes cron からは `scripts/muse-ops-thread-watch.sh` 経由）を Hermes cron（no-agent, 5分毎）で実行。`completed` / `failed` / `cancelled` / `interrupted` / `rolled_back` で終了通知を1回出し、自分のジョブを pause する。
- **サービス死活監視**: `muse-ops service-watch`（Hermes cron からは `scripts/muse-ops-service-watch.sh` 経由）。`t3code.service` の active と `http://127.0.0.1:3773/` を確認し、ダウン/復旧時のみ通知。
- **注意**: スレッドが `waiting` でも `waitingForInput` / `pendingRequestCount > 0` の場合は承認待ちであり完了ではない。watcher はこの状態では通知しない。

## 記憶の責務分界（合意済み）

- 共有したい確定事項（環境・設計決定・再発防止策）は babelea Tier 1 SSOT に1本化する。
- Muse 個人の好み・口調・立ち回りは Hermes 内蔵メモリのみ。
- 作業中の一時メモは永続化しない。
- 内蔵メモリから babelea への一括エクスポートはしない。

## モデル運用メモ

- T3 Code 作業はタスクに応じてモデルを明示指定する（DeepSeek 指定時は thinking/effort を上げない）。
- Gemini task 系（pi 経由）と Antigravity は別枠クォータ。Carbon は消費が速く、Helium/Neon と同じ枠を共有するため、長時間のオーケストレーションには注意する。
- 設計・調査タスクでは、メインエージェントはオーケストレーションに専念し、ワーカーへ明示的にモデルを指定して委任する。
