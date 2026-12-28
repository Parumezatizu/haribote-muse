# 設計判断（DECISIONS）

## secret-drop: Hermes Vault 連携を Rust ネイティブ実装にした理由

- 既存の `hermes vault add` は対話式（`input` / `getpass`）のみで、非対話の保存 API は Python の `agent.vault_store.VaultStore.add_item` である。
- `muse-ops` は公開リポジトリであり、実行時に Hermes の Python 環境や `cryptography` を要求したくない。また秘密を Python 子プロセスへ stdin で渡す経路も増やしたくない。
- そこで Vault の保存形式を Rust で直接実装した:
  - 暗号化: Fernet（`cryptography.fernet.Fernet` 互換）。鍵は `vault.key` の 32 バイト（base64url）を前半 16 バイト HMAC-SHA256、後半 16 バイト AES-128-CBC に分割。トークンは `0x80 || timestamp(u64 BE) || IV(16) || PKCS7 ciphertext || HMAC-SHA256(32)` を base64url エンコード。
  - ストレージ: `<HERMES_HOME>/vault/vault.json.enc`（`{"version":1,"items":[...]}` の JSON を Fernet 暗号化）。既存アイテムは `serde_json::Value` としてそのまま保持し、新規 `login` レコードだけを追記する。
  - ロック: Python 実装と同じ `<HERMES_HOME>/vault/.vault.lock` に対して `flock(LOCK_EX)` を取得してから read-modify-write する。既存の `atomic_write_*` 用 `.locks/<hash>.lock` は Python 実装と共有されないため使わない。
  - 書き込み: 一時ファイル（モード 0600）へ書いて `fsync` → `rename` → ディレクトリ `fsync`。一時ファイルに載るのは暗号文と鍵ファイルのみで、平文秘密は書かない。Vault ディレクトリは 0700、ファイルは 0600。
  - origin: `url::Url::parse` で正規化し `scheme://host[:port]` のみ保存（`http`/`https` に限定、ユーザー情報付き URL は拒否、デフォルトポート除去、IPv6 はブラウザ表記と同様に正規化）。
  - login の `identifier` は Hermes Vault の仕様上メタデータ（暗号化ペイロード外ではなくレコード内だが `list` で表示される）として保存する。`identifier_type` は `browser_vault_save_login` と同じく `@` を含めば `email`、電話番号様式なら `phone`、それ以外は `username`。
  - `secret` は `{"password": "..."}` のみ。TOTP secret は MVP では扱わない。
- **鍵ストレージの制限**: `vault.key`（ファイル）のみ対応する。`vault.keyref`（OS keychain モード）だけが存在する場合は、鍵を読めないまま新規鍵で上書きしないよう明確なエラーで停止し、`hermes vault key migrate --to file` を案内する。`vault.key` が無いのに `vault.json.enc` がある場合も新規鍵を作らずエラーにする。
- 新規 Vault の鍵は常に `vault.key`（0600）として作る。Python 実装は `vault.key` を常に優先するため、後から `hermes` 側で開いてもそのまま復号できる。

## secret-drop: token と単回使用の扱い

- token は CSPRNG 32 バイトを base64url no-pad（43 文字）で生成。起動情報として stdout に URL を一度だけ出し、プロセス内には SHA-256 ハッシュのみ保持する。照合は `subtle::ConstantTimeEq`。
- 形式が正しく `identifier` / `password` が揃った POST は、Vault 書き込み前に `AtomicBool::compare_exchange` で token を消費する。並行 POST は片方だけが通り、もう片方は 409。Vault 書き込み自体が失敗しても token は再使用できない（環境を直して再実行する）。
- 不正 token・不正 Host・不正 Content-Type・サイズ超過・空フィールド等の拒否リクエストは token を消費しないため、ユーザーは入力をやり直せる。
- 成功時はレスポンスを書き切ってから handle を stdout に 1 行で出して終了する。したがって成功後の token 再利用は接続拒否になる。TTL 超過時は exit 1 で終了する。

## secret-drop: ネットワーク / HTTP の前提

- 平文 HTTP は tailnet 内の WireGuard 暗号化を前提とする。公開インターネット・LAN へ晒す構成は対象外。`--bind` は loopback と Tailscale/tailnet アドレス（Tailscale CGNAT 帯 `100.64/10`, ULA `fd7a:115c:a1e0::/48`）のみ許可し、`0.0.0.0` や LAN/公開 IP は exit 2 で拒否する。
- TLS（`--tls-cert` / `--tls-key`）は MVP では実装しない。
- HTTP パーサは外部フレームワークを追加せず、必要な範囲（HTTP/1.1、GET/POST、`Content-Length` のみ、`Transfer-Encoding` 拒否）に限定して実装した。Host 完全一致、ヘッダ 16 KiB / ボディ 64 KiB 上限、接続タイムアウト 10 秒、`Connection: close`。
- 403/409/500 等のレスポンスに token・ID・パスワード・リクエスト本文を含めない。アクセスログは出力しない。panic フックは固定文言のみを stderr に出し、ペイロードやバックトレースを出さない。
- フォームは `action=""` で現在 URL に POST するため HTML 内に token を埋め込まない。外部 CDN・スクリプトは使わず `style-src 'unsafe-inline'` のみ許可する。
- `--site` の例や README では、公開リポジトリの `sanitize-check` 方針に従い実 tailnet IP を書かず `<tailnet-ipv4>` プレースホルダを使う。
