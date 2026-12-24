# Muse / OpenRig 公開化 棚卸しメモ（作業用・非公開）

作成日: 2026-12-24
対象: ハリボテMuse 運用スタック / OpenRig
前提: **ハリボテMuse と OpenRig は別概念・別repo**。混在させない。

---

## A. OpenRig（別repo・製品）

場所: `~/project/openrig`
状態: `git` はまだ初回コミット前（`No commits yet on master`、全ファイル untracked）。ソース+ビルド込み約373MB、`target`/`.git` 除くと76ファイル。

### 公開候補（別repoとして切り出し）
- `crates/` — openrig-core / openrig-mesh / openrig-wasm / openrig-convert
- `apps/` — studio / viewer（Tauri）
- `web/` — Webビューア
- `docs/` — `spec-v0.1.md`, `rigspec-v0.1.md`, `review-v0.1.md`, `editor-design-v0.1.md`（Carbon設計タスクの成果）
- `README.md`, `Cargo.toml`, `Cargo.lock`

### 公開前にやる事
- `target/`・ビルド生成物・`__pycache__` を除外
- git初回コミット作成、ライセンス選定（現状ライセンス未確認）
- サンプル `.rig` や `sample-fuwarig.rig` の権利・由来確認（外部成果物由来なら外す/自前デモに差し替え）
- ローカル絶対パス・ユーザー名・ホスト名が docs/コメントに残っていないかsanitize
- OpenRig は Muse運用repoに含めず、この repo 単独で完結させる

### privateに残す
- 個人用作業メモ、ローカル環境固有の設定、キャッシュ

---

## B. ハリボテMuse 運用スタック（別repo: 例 `muse-ops`）

**既に公開済みの関連repo（再利用/リンクでよいもの）**
| repo | 公開状態 | 扱い |
|---|---|---|
| `Parumezatizu/babelea-memory-consolidator` | PUBLIC | 既存公開。新repoではリンク参照のみ |
| `Parumezatizu/t3code-memory-plugin` | PUBLIC | 同上 |
| `Parumezatizu/t3code-quota-plugin` | PUBLIC | 同上 |
| `Parumezatizu/t3code-subagent-roster` | PUBLIC | 同上 |
| `Parumezatizu/t3code-unbound` | PUBLIC | 同上 |
| `Parumezatizu/t3code-ux-pack` | PRIVATE | 公開化するなら別途sanitize・review |

### 新repo候補（公開可にするもの / 要sanitize）
- `~/.hermes/scripts/` の運用スクリプトを**汎用テンプレート化**したもの
  - T3完了通知 watcher（`muse-ops thread-watch`）
  - T3サービス監視（systemd/HTTP死活、ダウン/復旧のみ通知）
  - LAN/Tailscale限定のforwarder（ポート/IPは設定値・環境変数化）
  - 記憶デーモン連携手順
- 自作スキル（47本のうち自作/改変分のみ抽出。例: `t3-code-delegation`, `live2d-avatar-production`）
  - ただし内部パス・個人名・環境固有値は除去。汎用/コミュニティ由来スキルは混ぜない
- 設定テンプレート（`config.example.yaml`、`.env.example`）とセットアップ手順
- 構成図・アーキテクチャ説明（Hermes Gateway / T3 Code / DeepSeek / babelea 記憶 / Discord の役割分界）
- systemdユニットのテンプレート（`t3-memory-daemon.service`, `t3-tailnet-forward.service`, `t3code.service` など）

### 絶対に公開しない（private）
- `~/.hermes/.env`（APIキー、OAuthトークン、パスワード、Discordトークン等）
- `~/.hermes/config.yaml`（個人設定・allowlist・プロバイダ設定）
- `~/.hermes/memories/{MEMORY.md,USER.md}`
- `~/.hermes/cache/`（会話ログ、tool出力、スクショ、一時ファイル、pruned結果）
- `~/.hermes/` のセッションDB・履歴・監査ログ
- `~/.t3/userdata`（認証情報、pairing、セッション、設定）
- `~/.local/share/babelea-consolidated/default/`（個人の長期記憶SSOT・エピソード・backups）
- `~/.local/share/babelea/history/`（T3会話履歴SQLite）
- `~/.local/share/babelea-consolidated/app/` は既存公開repo由来なので、必要ならリンクのみ
- Discordチャンネル/ユーザーID、Tailscale IP/ホスト名、マシン名、Windowsユーザー名、個人パス、メールアドレス
- 生成アバター画像・個人情報を含むスクリーンショット・音声等
- 既存private repo（`t3code-ux-pack`等）の内容をそのまま同梱

### 実行手順（次）
1. この棚卸しを元に公開repo構成を確定（`muse-ops` のREADME目次）
2. 汎用スクリプト・スキルのsanitize版を作成
3. secret scan（gitleaks等）＋個人情報grep
4. private repo作成→レビュー→public化

---

## C. T3 Code 監視

- 進行中タスクの完了監視:
  - `fuwarig nwe`（旧スレッド）: 完了通知済み・job `8d62eb359660` はpaused
  - `OpenRig 編集機能一覧・AI/人間操作分担設計`（Carbon, running）: watcher job `c4d4c87bfc9d` が5分毎に監視、完了時にDiscordへ1回通知して自動pause
- サービス死活の常時監視:
  - 新規に `muse-ops service-watch` + Hermes cron（5分毎・no-agent）を追加
  - `t3code.service` の active と `http://127.0.0.1:3773/` を確認し、**ダウン/復旧時のみ通知**（平常は無通知）
  - 監視スクリプトは公開用にはホスト名・ポートを環境変数化して再利用可能

## D. その他・判断保留
- ハリボテMuseという名称の公開可否（個人ネーミングなので公開名は `muse-ops` 等の中立名にしてもよい）
- `live2d-avatar-production` スキルは生成パイプライン確立後に切り出し検討
- OBSプラグイン等の配信系は生成ライン完成後に別repo/別タスク
