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
- **監視**: T3 Code スレッド完了 watcher、T3 Code サービス死活監視（Hermes cron, no-agent）
- **外部公開なし**: daemon は loopback、遠隔アクセスは Tailscale 限定（詳細は `docs/architecture.md`）

## ディレクトリ

```
docs/architecture.md                 全体アーキテクチャ
docs/publication-inventory.md        公開化に向けた棚卸し（作業用）
scripts/t3_thread_watch.py           T3 Code スレッド完了通知（汎用版）
scripts/t3_service_watch.py          T3 Code サービス死活監視
scripts/t3_tailnet_forward.py        Tailscale限定 TCP forwarder テンプレート
systemd/*.service.example            systemd user unit 例
config/.env.example                  環境変数の名前だけのサンプル
skills/                              Muse で使っている自作/改変スキル
```

## スクリプトの使い方（概要）

### T3 Code スレッド完了 watcher（Hermes cron）

```bash
THREAD_ID=<thread-id> JOB_ID=<cron-job-id> \
STATE_DIR=~/.hermes/cache \
python3 scripts/t3_thread_watch.py
```

Hermes cron の `--no-agent --script` で5分毎に実行し、実行中は無出力、終了時のみ最終応答とリンクを出力して自分をpauseします。詳細は `scripts/t3_thread_watch.py` の先頭コメントを参照。

### T3 Code サービス監視

`scripts/t3_service_watch.py` を5分毎の Hermes cron（`--no-agent`）で実行。平常時は無出力、ダウン/復旧時のみ通知します。

### Tailnet限定 forwarder

`FORWARD_LISTEN_HOSTS`（カンマ区切りのTailscale IP/アドレス）、`FORWARD_PORTS`（既定 `3773,18796`）、`FORWARD_TARGET_HOST`（既定 `127.0.0.1`）を環境変数で指定。`systemd/t3-tailnet-forward.service.example` を参照。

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
