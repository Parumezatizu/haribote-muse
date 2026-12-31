use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use clap::{Args as ClapArgs, Subcommand};
use serde::{Deserialize, Serialize};

use crate::util::{atomic_write_locked, expand_tilde, nonempty_env};

/// Exit code returned when an explicitly invoked command belongs to a disabled feature.
pub const FEATURE_DISABLED_EXIT: i32 = 3;
/// Exit code for usage errors in the `features` subcommand (unknown ID/profile, dependency conflicts).
pub const FEATURES_USAGE_EXIT: i32 = 2;
/// Exit code for I/O or JSON parse errors in the features config file.
pub const FEATURES_IO_EXIT: i32 = 1;

pub const FEATURES_FILE_ENV: &str = "MUSE_OPS_FEATURES_FILE";
pub const DEFAULT_FEATURES_FILE: &str = "~/.config/muse-ops/features.json";

static CLI_FEATURES_FILE: OnceLock<Option<String>> = OnceLock::new();

#[derive(Debug)]
pub struct FeatureDef {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub category: &'static str,
    pub default_enabled: bool,
    pub dependencies: &'static [&'static str],
    pub commands: &'static [&'static str],
    pub hooks: &'static [&'static str],
    pub assets: &'static [&'static str],
    pub notes: &'static str,
}

pub const FEATURES: &[FeatureDef] = &[
    FeatureDef {
        id: "task_store",
        name: "タスク永続ストア (task)",
        description: "タスクごとの task.json / brief.md / log.jsonl / artifacts.json を SSOT として保存し、T3 メインスレッドを自動同期する。",
        category: "core",
        default_enabled: true,
        dependencies: &[],
        commands: &["task"],
        hooks: &[],
        assets: &["src/task_store.rs"],
        notes: "todo の基盤。--tasks-dir / MUSE_OPS_TASKS_DIR で保存先を変更できる。",
    },
    FeatureDef {
        id: "todo",
        name: "TODO/案件ダッシュボード (todo)",
        description: "手動タスク・T3 スレッド・完了受信箱を横断して表示する CLI と Discord /todo コマンド。",
        category: "core",
        default_enabled: true,
        dependencies: &["task_store"],
        commands: &["todo"],
        hooks: &["discord slash command: /todo"],
        assets: &["plugins/t3-thread-watch/__init__.py (/todo command)"],
        notes: "event_inbox が有効な場合のみ受信箱イベントも表示する。",
    },
    FeatureDef {
        id: "event_inbox",
        name: "完了イベント受信箱 (event / inbox)",
        description: "events.jsonl に完了・承認待ち・provider エラーイベントを記録し、検証/却下/mark-injected を管理する。",
        category: "core",
        default_enabled: true,
        dependencies: &[],
        commands: &["event", "inbox"],
        hooks: &[],
        assets: &["src/events.rs"],
        notes: "thread_watch と inbox_wake の共有ストア。MUSE_OPS_EVENTS_FILE でパス上書き可。",
    },
    FeatureDef {
        id: "thread_watch",
        name: "T3 スレッド監視 (thread-watch)",
        description: "T3 Code スレッドの終了・承認待ちを検知して events.jsonl に記録し、cron watcher を pause する。",
        category: "watcher",
        default_enabled: true,
        dependencies: &["event_inbox"],
        commands: &["thread-watch"],
        hooks: &[],
        assets: &["scripts/muse-ops-thread-watch.sh"],
        notes: "stdout には通知本文を出さない検知専用。event_inbox への記録が必須。",
    },
    FeatureDef {
        id: "thread_watch_auto",
        name: "ウォッチャー自動登録 (thread-watch-ensure + plugin hook)",
        description: "T3 スレッド起動/送信直後に 1 分毎の Hermes cron watcher を冪等に登録・再アームする。",
        category: "watcher",
        default_enabled: true,
        dependencies: &["thread_watch"],
        commands: &["thread-watch-ensure"],
        hooks: &["plugin:post_tool_call"],
        assets: &[
            "plugins/t3-thread-watch",
            "scripts/install-t3-thread-watch-plugin.sh",
        ],
        notes: "無効時は plugin が post_tool_call フックを登録しない。",
    },
    FeatureDef {
        id: "thread_watch_gc",
        name: "終了済み watcher の GC (thread-watch-gc)",
        description: "古い paused t3-watch-* cron、t3_watch_auto_*.sh、完了/待機マーカーを安全に掃除する。",
        category: "watcher",
        default_enabled: true,
        dependencies: &["thread_watch"],
        commands: &["thread-watch-gc"],
        hooks: &[],
        assets: &["src/thread_watch_gc.rs"],
        notes: "--dry-run で削除予定のみ確認できる。",
    },
    FeatureDef {
        id: "inbox_wake",
        name: "受信箱 wake 注入 (gateway plugin)",
        description: "未処理イベントを Discord DM セッションへ注入し、完了・承認待ち・provider エラーの対談役 wake を行う。",
        category: "watcher",
        default_enabled: true,
        dependencies: &["event_inbox"],
        commands: &[],
        hooks: &["plugin:pre_gateway_dispatch", "plugin:background inbox poller"],
        assets: &["plugins/t3-thread-watch"],
        notes: "Discord ID は plugin settings または環境変数で指定する（repo に書かない）。",
    },
    FeatureDef {
        id: "error_watch",
        name: "T3 provider エラー監視 (error-watch)",
        description: "T3 state DB の error / terminal_failure を走査し、新規の 503/502/429 等だけを通知する。",
        category: "watcher",
        default_enabled: true,
        dependencies: &[],
        commands: &["error-watch"],
        hooks: &[],
        assets: &["scripts/muse-ops-error-watch.sh"],
        notes: "--to-inbox 使用時は event_inbox が必要。",
    },
    FeatureDef {
        id: "service_watch",
        name: "サービス死活監視 (service-watch)",
        description: "systemd --user ユニットと HTTP ヘルスを監視し、down/recovery 遷移時のみ通知する。",
        category: "watcher",
        default_enabled: true,
        dependencies: &[],
        commands: &["service-watch"],
        hooks: &[],
        assets: &["scripts/muse-ops-service-watch.sh"],
        notes: "単体モードに加え --config / --target で複数ターゲット監視が可能。",
    },
    FeatureDef {
        id: "verify_thread",
        name: "親検証 CLI (verify-thread)",
        description: "T3 スレッドの file_change / command_execution / 成果物 / commit / Linux 制約を決定論的に検証する。",
        category: "verification",
        default_enabled: true,
        dependencies: &[],
        commands: &["verify-thread"],
        hooks: &[],
        assets: &["src/verify_thread.rs"],
        notes: "--record で task_store に証跡を記録する場合は task_store が必要。",
    },
    FeatureDef {
        id: "capacity",
        name: "並列実行・クォータ保護ゲート (capacity)",
        description: "T3 のアクティブスレッド/サブエージェント数とクォータから並列実行可否を返す。",
        category: "operations",
        default_enabled: true,
        dependencies: &[],
        commands: &["capacity"],
        hooks: &[],
        assets: &["src/capacity.rs"],
        notes: "クォータスナップショットが無い場合は警告付きで判定をスキップする。",
    },
    FeatureDef {
        id: "stats",
        name: "運用テレメトリ集計 (stats)",
        description: "events/task_store/T3 SQLite から完了率・エラー率・滞留時間・受入進捗を集計する。",
        category: "operations",
        default_enabled: true,
        dependencies: &[],
        commands: &["stats"],
        hooks: &[],
        assets: &["src/stats.rs"],
        notes: "読み取り専用のローカル集計。--days / --now で期間を指定できる。",
    },
    FeatureDef {
        id: "discord_profile",
        name: "Discord Bot プロフィール同期 (discord-profile)",
        description: "最新セッションと usage から Discord application description を生成し、変化時のみ PATCH する。",
        category: "integration",
        default_enabled: true,
        dependencies: &[],
        commands: &["discord-profile"],
        hooks: &["hook:discord-profile-sync"],
        assets: &[
            "scripts/muse-ops-discord-profile.sh",
            "scripts/muse-ops-discord-profile-usage.sh",
            "hooks/discord-profile-sync",
        ],
        notes: "トークンと Discord 実 ID は環境変数 / .env / Hermes config 側に置く。無効時は hook からの起動が exit 3 で抑止される。",
    },
    FeatureDef {
        id: "tailnet_forward",
        name: "Tailnet 限定 TCP 中継 (tailnet-forward)",
        description: "指定した閉域網 listen IP のみに bind し、loopback のポートへ TCP 中継する。",
        category: "integration",
        default_enabled: true,
        dependencies: &[],
        commands: &["tailnet-forward"],
        hooks: &[],
        assets: &["systemd/t3-tailnet-forward.service.example"],
        notes: "FORWARD_LISTEN_HOSTS は必須。LAN には bind しない。",
    },
    FeatureDef {
        id: "mcp_server",
        name: "MCP stdio サーバー (mcp)",
        description: "muse_ops の運用ツール（TODO/タスク/受信箱/cron）を MCP stdio サーバーとして公開する。",
        category: "integration",
        default_enabled: true,
        dependencies: &["task_store"],
        commands: &["mcp"],
        hooks: &[],
        assets: &["src/mcp.rs"],
        notes: "--read-only で書き込み系ツールを非公開にできる。--allow-tools / --enable-tool で公開ツールを絞り込める。stdout は JSON-RPC 専用。",
    },
    FeatureDef {
        id: "secret_drop",
        name: "ワンタイムVault投入フォーム (secret-drop)",
        description: "tailnet 限定の単回URLフォームからログインID/パスワードを入力し、Hermes Vault の login アイテムとして直接保存する。",
        category: "integration",
        default_enabled: false,
        dependencies: &[],
        commands: &["secret-drop"],
        hooks: &[],
        assets: &["src/secret_drop.rs"],
        notes: "HTTP は tailnet 内の WireGuard 暗号化前提。公開インターネットや LAN に晒さない。--bind は loopback/tailnet のみ許可。既定では無効（opt-in）。",
    },
    FeatureDef {
        id: "inmu_route",
        name: "inmu ルーター (inmu-route)",
        description: "日本語プロンプトを Engramer メモリ（純Rustトークン化・最長suffix検索・貪欲生成）で解決し、未ヒット時は llama.cpp OpenAI互換 server へフォールバックする。",
        category: "integration",
        default_enabled: false,
        dependencies: &[],
        commands: &["inmu-route"],
        hooks: &[],
        assets: &["src/inmu_route.rs", "docs/INMU_ROUTE.md"],
        notes: "メモリJSONと tokenizer.json を ~/.local/share/muse-ops/inmu-route/ に置く。既定では無効（opt-in）。無効時は inmu-route が exit 3。",
    },
    FeatureDef {
        id: "sanitize_check",
        name: "公開前サニタイズ検査 (sanitize-check)",
        description: "個人ホームパス・Discord snowflake ID・tailnet/private IP・秘密情報の混入を走査する。",
        category: "verification",
        default_enabled: true,
        dependencies: &[],
        commands: &["sanitize-check"],
        hooks: &[],
        assets: &["src/sanitize_check.rs"],
        notes: "公開リポジトリでは常に有効を推奨。",
    },
];

pub const PROFILE_NAMES: &[&str] = &["minimal", "core", "full"];

pub fn feature_def(id: &str) -> Option<&'static FeatureDef> {
    FEATURES.iter().find(|f| f.id == id)
}

pub fn profile_features(name: &str) -> Option<&'static [&'static str]> {
    const MINIMAL: &[&str] = &["sanitize_check", "task_store"];
    const CORE: &[&str] = &[
        "sanitize_check",
        "task_store",
        "todo",
        "event_inbox",
        "thread_watch",
        "thread_watch_auto",
        "thread_watch_gc",
        "inbox_wake",
        "error_watch",
        "service_watch",
        "verify_thread",
        "capacity",
        "stats",
        "mcp_server",
    ];
    const FULL: &[&str] = &[
        "task_store",
        "todo",
        "event_inbox",
        "thread_watch",
        "thread_watch_auto",
        "thread_watch_gc",
        "inbox_wake",
        "error_watch",
        "service_watch",
        "verify_thread",
        "capacity",
        "stats",
        "discord_profile",
        "tailnet_forward",
        "secret_drop",
        "inmu_route",
        "sanitize_check",
        "mcp_server",
    ];
    match name {
        "minimal" => Some(MINIMAL),
        "core" => Some(CORE),
        "full" => Some(FULL),
        _ => None,
    }
}

/// Map a CLI subcommand name to the feature ID that gates it.
pub fn feature_for_command(command: &str) -> Option<&'static str> {
    match command {
        "thread-watch" => Some("thread_watch"),
        "thread-watch-ensure" => Some("thread_watch_auto"),
        "thread-watch-gc" => Some("thread_watch_gc"),
        "service-watch" => Some("service_watch"),
        "tailnet-forward" => Some("tailnet_forward"),
        "secret-drop" => Some("secret_drop"),
        "discord-profile" => Some("discord_profile"),
        "todo" => Some("todo"),
        "event" | "inbox" => Some("event_inbox"),
        "task" => Some("task_store"),
        "error-watch" => Some("error_watch"),
        "sanitize-check" => Some("sanitize_check"),
        "verify-thread" => Some("verify_thread"),
        "capacity" => Some("capacity"),
        "stats" => Some("stats"),
        "inmu-route" => Some("inmu_route"),
        "mcp" => Some("mcp_server"),
        _ => None,
    }
}

pub fn set_cli_features_file(path: Option<&str>) {
    let normalized = path
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    let _ = CLI_FEATURES_FILE.set(normalized);
}

pub fn resolve_features_path(cli_override: Option<&str>) -> PathBuf {
    if let Some(v) = cli_override.map(str::trim).filter(|v| !v.is_empty()) {
        return expand_tilde(v);
    }
    if let Some(v) = nonempty_env(FEATURES_FILE_ENV) {
        return expand_tilde(&v);
    }
    expand_tilde(DEFAULT_FEATURES_FILE)
}

/// Path resolved from the process-wide CLI override (set in `main`), then env, then default.
pub fn current_features_path() -> PathBuf {
    let cli = CLI_FEATURES_FILE.get().and_then(|v| v.as_deref());
    resolve_features_path(cli)
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FeaturesFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    profile: String,
    #[serde(default)]
    features: BTreeMap<String, bool>,
}

fn default_version() -> u32 {
    1
}

impl Default for FeaturesFile {
    fn default() -> Self {
        Self {
            version: default_version(),
            profile: String::new(),
            features: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Resolved {
    pub path: PathBuf,
    pub file_exists: bool,
    pub config: FeaturesFile,
}

impl Resolved {
    fn raw_enabled(&self, id: &str) -> bool {
        if let Some(v) = self.config.features.get(id) {
            return *v;
        }
        feature_def(id).map(|d| d.default_enabled).unwrap_or(false)
    }

    fn source(&self, id: &str) -> &'static str {
        if self.config.features.contains_key(id) {
            "config"
        } else {
            "default"
        }
    }

    fn configured_enabled(&self, id: &str) -> bool {
        self.raw_enabled(id)
    }

    pub fn is_enabled(&self, id: &str) -> bool {
        let Some(def) = feature_def(id) else {
            return false;
        };
        if !self.raw_enabled(id) {
            return false;
        }
        def.dependencies.iter().all(|dep| self.is_enabled(dep))
    }

    fn missing_dependencies(&self, id: &str) -> Vec<&'static str> {
        feature_def(id)
            .map(|def| {
                def.dependencies
                    .iter()
                    .copied()
                    .filter(|dep| !self.is_enabled(dep))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn effective_profile(&self) -> String {
        if !self.config.profile.trim().is_empty() {
            return self.config.profile.trim().to_string();
        }
        detect_profile(&self.raw_values())
    }

    fn raw_values(&self) -> BTreeMap<String, bool> {
        FEATURES
            .iter()
            .map(|f| (f.id.to_string(), self.raw_enabled(f.id)))
            .collect()
    }
}

fn detect_profile(values: &BTreeMap<String, bool>) -> String {
    let enabled: BTreeSet<&str> = values
        .iter()
        .filter(|(_, v)| **v)
        .map(|(k, _)| k.as_str())
        .collect();
    for name in ["full", "core", "minimal"] {
        if let Some(ids) = profile_features(name) {
            let profile_set: BTreeSet<&str> = ids.iter().copied().collect();
            if enabled == profile_set {
                return name.to_string();
            }
        }
    }
    "custom".to_string()
}

fn load_from_path(path: &Path) -> Result<Resolved, String> {
    let (file_exists, raw) = match fs::read_to_string(path) {
        Ok(text) => (true, Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (false, None),
        Err(err) => return Err(format!("failed to read {}: {err}", path.display())),
    };
    let mut config = if let Some(text) = raw {
        if text.trim().is_empty() {
            FeaturesFile::default()
        } else {
            serde_json::from_str::<FeaturesFile>(&text)
                .map_err(|e| format!("invalid features file {}: {e}", path.display()))?
        }
    } else {
        FeaturesFile::default()
    };
    // Support profile-only files such as {"profile":"core"}.
    if config.features.is_empty() && !config.profile.trim().is_empty() {
        if let Some(ids) = profile_features(config.profile.trim()) {
            let set: BTreeSet<&str> = ids.iter().copied().collect();
            for def in FEATURES {
                config
                    .features
                    .insert(def.id.to_string(), set.contains(def.id));
            }
        }
    }
    Ok(Resolved {
        path: path.to_path_buf(),
        file_exists,
        config,
    })
}

pub fn load_resolved(cli_override: Option<&str>) -> Result<Resolved, String> {
    let path = resolve_features_path(cli_override);
    load_from_path(&path)
}

pub fn load_current() -> Result<Resolved, String> {
    load_from_path(&current_features_path())
}

/// True when `id` is effectively enabled under the current features file.
/// Missing files default to all features enabled; malformed files return false
/// (callers that already gated their own command will have surfaced the parse error).
pub fn is_enabled_current(id: &str) -> bool {
    load_current().map(|r| r.is_enabled(id)).unwrap_or(true)
}

pub fn ensure_enabled(cli_override: Option<&str>, id: &str) -> Result<(), (i32, String)> {
    let resolved = load_resolved(cli_override)
        .map_err(|e| (FEATURES_IO_EXIT, e))?;
    if resolved.is_enabled(id) {
        return Ok(());
    }
    let mut msg = format!("feature '{id}' is disabled");
    if resolved.configured_enabled(id) {
        let missing = resolved.missing_dependencies(id);
        if !missing.is_empty() {
            msg.push_str(&format!(
                " (required dependency disabled: {})",
                missing.join(", ")
            ));
        }
    }
    msg.push_str(&format!(
        "; enable with: muse-ops features enable {id} (or edit {})",
        resolved.path.display()
    ));
    Err((FEATURE_DISABLED_EXIT, msg))
}

fn serializable_config(resolved: &Resolved, values: BTreeMap<String, bool>, profile: String) -> FeaturesFile {
    let mut features = resolved.config.features.clone();
    for def in FEATURES {
        if let Some(v) = values.get(def.id) {
            features.insert(def.id.to_string(), *v);
        }
    }
    FeaturesFile {
        version: default_version(),
        profile,
        features,
    }
}

fn write_config(path: &Path, config: &FeaturesFile) -> Result<(), String> {
    let mut json = serde_json::to_string_pretty(config)
        .map_err(|e| format!("failed to serialize features config: {e}"))?;
    json.push('\n');
    atomic_write_locked(path, json.as_bytes())
}

fn enabled_ids(map: &BTreeMap<String, bool>) -> Vec<&'static str> {
    FEATURES
        .iter()
        .filter(|f| map.get(f.id).copied().unwrap_or(f.default_enabled))
        .map(|f| f.id)
        .collect()
}

fn transitive_dependents(id: &str) -> Vec<&'static str> {
    let mut result = Vec::new();
    for def in FEATURES {
        if def.dependencies.contains(&id) {
            result.push(def.id);
            for child in transitive_dependents(def.id) {
                if !result.contains(&child) {
                    result.push(child);
                }
            }
        }
    }
    result
}

fn transitive_dependencies(id: &str) -> Vec<&'static str> {
    let mut result = Vec::new();
    if let Some(def) = feature_def(id) {
        for dep in def.dependencies {
            if !result.contains(dep) {
                result.push(dep);
                for child in transitive_dependencies(dep) {
                    if !result.contains(&child) {
                        result.push(child);
                    }
                }
            }
        }
    }
    result
}

#[derive(Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct FeatureEntry {
    pub id: String,
    pub name: String,
    pub description: String,
    pub category: String,
    pub default: bool,
    pub enabled: bool,
    pub configured_enabled: bool,
    pub source: String,
    pub dependencies: Vec<String>,
    pub commands: Vec<String>,
    pub hooks: Vec<String>,
    pub assets: Vec<String>,
    pub notes: String,
    pub profiles: Vec<String>,
    pub enable_command: String,
    pub disable_command: String,
}

fn build_entry(resolved: &Resolved, def: &FeatureDef) -> FeatureEntry {
    let profiles = PROFILE_NAMES
        .iter()
        .filter(|p| {
            profile_features(p)
                .map(|ids| ids.contains(&def.id))
                .unwrap_or(false)
        })
        .map(|p| p.to_string())
        .collect();
    FeatureEntry {
        id: def.id.to_string(),
        name: def.name.to_string(),
        description: def.description.to_string(),
        category: def.category.to_string(),
        default: def.default_enabled,
        enabled: resolved.is_enabled(def.id),
        configured_enabled: resolved.configured_enabled(def.id),
        source: resolved.source(def.id).to_string(),
        dependencies: def.dependencies.iter().map(|s| s.to_string()).collect(),
        commands: def.commands.iter().map(|s| s.to_string()).collect(),
        hooks: def.hooks.iter().map(|s| s.to_string()).collect(),
        assets: def.assets.iter().map(|s| s.to_string()).collect(),
        notes: def.notes.to_string(),
        profiles,
        enable_command: format!("muse-ops features enable {}", def.id),
        disable_command: format!("muse-ops features disable {}", def.id),
    }
}

#[derive(ClapArgs, Debug, Clone)]
pub struct Args {
    #[command(subcommand)]
    pub command: FeatureCommand,

    /// Override the features JSON file path (also available as a global option)
    #[arg(long, global = true)]
    pub features_file: Option<String>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum FeatureCommand {
    /// List all features with status, dependencies and toggle commands
    List(ListArgs),
    /// Show overall feature status or details for one feature ID
    Status(StatusArgs),
    /// Enable a feature (idempotent; required dependencies are enabled automatically)
    Enable(ToggleArgs),
    /// Disable a feature (idempotent; refuses while enabled features depend on it)
    Disable(ToggleArgs),
    /// Apply a built-in profile: minimal | core | full
    ApplyProfile(ApplyProfileArgs),
    /// Machine-readable check: exit 0 if enabled, 1 if disabled, 2 if unknown
    IsEnabled(IsEnabledArgs),
}

#[derive(ClapArgs, Debug, Clone)]
pub struct ListArgs {
    /// Machine-readable JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(ClapArgs, Debug, Clone)]
pub struct StatusArgs {
    /// Feature ID (omit for summary)
    pub id: Option<String>,
    /// Machine-readable JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(ClapArgs, Debug, Clone)]
pub struct ToggleArgs {
    /// Feature ID
    pub id: String,
    /// Machine-readable JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(ClapArgs, Debug, Clone)]
pub struct ApplyProfileArgs {
    /// Profile name: minimal | core | full
    pub profile: String,
    /// Machine-readable JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(ClapArgs, Debug, Clone)]
pub struct IsEnabledArgs {
    /// Feature ID
    pub id: String,
    /// Machine-readable JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ListOutput {
    features_file: String,
    file_exists: bool,
    profile: String,
    enabled_count: usize,
    disabled_count: usize,
    total: usize,
    profiles: BTreeMap<String, Vec<String>>,
    features: Vec<FeatureEntry>,
}

fn profiles_map() -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for name in PROFILE_NAMES {
        let ids = profile_features(name)
            .map(|ids| ids.iter().map(|s| s.to_string()).collect())
            .unwrap_or_default();
        out.insert(name.to_string(), ids);
    }
    out
}

fn list_output(resolved: &Resolved) -> ListOutput {
    let features: Vec<FeatureEntry> = FEATURES.iter().map(|def| build_entry(resolved, def)).collect();
    let enabled_count = features.iter().filter(|f| f.enabled).count();
    ListOutput {
        features_file: resolved.path.display().to_string(),
        file_exists: resolved.file_exists,
        profile: resolved.effective_profile(),
        enabled_count,
        disabled_count: features.len() - enabled_count,
        total: features.len(),
        profiles: profiles_map(),
        features,
    }
}

fn print_list_human(resolved: &Resolved) {
    let out = list_output(resolved);
    println!("Features file: {} ({})", out.features_file, if out.file_exists { "exists" } else { "defaults" });
    println!(
        "Profile: {} | enabled {}/{} | disabled {}",
        out.profile, out.enabled_count, out.total, out.disabled_count
    );
    println!();
    println!(
        "{:<18} {:<8} {:<12} {:<8} {:<22} {}",
        "ID", "STATUS", "CATEGORY", "DEFAULT", "DEPENDS ON", "COMMANDS"
    );
    for entry in &out.features {
        let status = if entry.enabled {
            "enabled"
        } else if entry.configured_enabled {
            "blocked"
        } else {
            "disabled"
        };
        let deps = if entry.dependencies.is_empty() {
            "-".to_string()
        } else {
            entry.dependencies.join(",")
        };
        let cmds = if entry.commands.is_empty() {
            "-".to_string()
        } else {
            entry.commands.join(",")
        };
        println!(
            "{:<18} {:<8} {:<12} {:<8} {:<22} {}",
            entry.id,
            status,
            entry.category,
            if entry.default { "yes" } else { "no" },
            deps,
            cmds
        );
    }
    println!();
    println!("Toggle:  muse-ops features enable <ID> | muse-ops features disable <ID>");
    println!("Profile: muse-ops features apply-profile minimal|core|full");
    println!("Details: muse-ops features status <ID>  (see docs/FEATURES.md)");
}

fn print_entry_human(entry: &FeatureEntry) {
    println!("ID:          {}", entry.id);
    println!("Name:        {}", entry.name);
    println!("Status:      {}", if entry.enabled { "enabled" } else { "disabled" });
    if entry.configured_enabled && !entry.enabled {
        println!("Note:        enabled in config but a required dependency is disabled");
    }
    println!("Source:      {}", entry.source);
    println!("Category:    {}", entry.category);
    println!("Default:     {}", if entry.default { "enabled" } else { "disabled" });
    println!(
        "Profiles:    {}",
        if entry.profiles.is_empty() {
            "-".to_string()
        } else {
            entry.profiles.join(", ")
        }
    );
    println!(
        "Depends on:  {}",
        if entry.dependencies.is_empty() {
            "-".to_string()
        } else {
            entry.dependencies.join(", ")
        }
    );
    println!(
        "Commands:    {}",
        if entry.commands.is_empty() {
            "-".to_string()
        } else {
            entry.commands.join(", ")
        }
    );
    println!(
        "Hooks:       {}",
        if entry.hooks.is_empty() {
            "-".to_string()
        } else {
            entry.hooks.join(", ")
        }
    );
    println!(
        "Assets:      {}",
        if entry.assets.is_empty() {
            "-".to_string()
        } else {
            entry.assets.join(", ")
        }
    );
    println!("Description: {}", entry.description);
    println!("Notes:       {}", entry.notes);
    println!("Enable:      {}", entry.enable_command);
    println!("Disable:     {}", entry.disable_command);
}

fn unknown_feature_error(id: &str) -> i32 {
    eprintln!(
        "error: unknown feature id '{id}'; run 'muse-ops features list' to see valid IDs"
    );
    FEATURES_USAGE_EXIT
}

pub fn run(args: &Args) -> i32 {
    let cli_override = args.features_file.as_deref();
    match &args.command {
        FeatureCommand::List(list) => {
            let resolved = match load_resolved(cli_override) {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("error: {err}");
                    return FEATURES_IO_EXIT;
                }
            };
            if list.json {
                match serde_json::to_string_pretty(&list_output(&resolved)) {
                    Ok(s) => println!("{s}"),
                    Err(err) => {
                        eprintln!("error: failed to serialize features: {err}");
                        return FEATURES_IO_EXIT;
                    }
                }
            } else {
                print_list_human(&resolved);
            }
            0
        }
        FeatureCommand::Status(status) => {
            let resolved = match load_resolved(cli_override) {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("error: {err}");
                    return FEATURES_IO_EXIT;
                }
            };
            if let Some(id) = status.id.as_deref() {
                let Some(def) = feature_def(id) else {
                    return unknown_feature_error(id);
                };
                let entry = build_entry(&resolved, def);
                if status.json {
                    let payload = serde_json::json!({
                        "featuresFile": resolved.path.display().to_string(),
                        "fileExists": resolved.file_exists,
                        "profile": resolved.effective_profile(),
                        "feature": entry,
                    });
                    println!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
                } else {
                    print_entry_human(&entry);
                }
            } else {
                let out = list_output(&resolved);
                let disabled: Vec<&str> = out
                    .features
                    .iter()
                    .filter(|f| !f.enabled)
                    .map(|f| f.id.as_str())
                    .collect();
                if status.json {
                    let payload = serde_json::json!({
                        "featuresFile": out.features_file,
                        "fileExists": out.file_exists,
                        "profile": out.profile,
                        "total": out.total,
                        "enabledCount": out.enabled_count,
                        "disabledCount": out.disabled_count,
                        "disabled": disabled,
                    });
                    println!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
                } else {
                    println!("Features file: {} ({})", out.features_file, if out.file_exists { "exists" } else { "defaults" });
                    println!("Profile: {}", out.profile);
                    println!("Enabled: {}/{}", out.enabled_count, out.total);
                    println!("Disabled: {}", if disabled.is_empty() { "-".to_string() } else { disabled.join(", ") });
                }
            }
            0
        }
        FeatureCommand::Enable(toggle) => {
            let id = toggle.id.as_str();
            let Some(def) = feature_def(id) else {
                return unknown_feature_error(id);
            };
            let resolved = match load_resolved(cli_override) {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("error: {err}");
                    return FEATURES_IO_EXIT;
                }
            };
            let mut values = resolved.raw_values();
            let mut newly_enabled: Vec<&'static str> = Vec::new();
            for dep in transitive_dependencies(def.id).into_iter().rev() {
                if !values.get(dep).copied().unwrap_or(false) {
                    values.insert(dep.to_string(), true);
                    newly_enabled.push(dep);
                }
            }
            let already = values.get(def.id).copied().unwrap_or(false);
            if !already {
                values.insert(def.id.to_string(), true);
                newly_enabled.push(def.id);
            }
            let profile = detect_profile(&values);
            let changed = !newly_enabled.is_empty() || !resolved.file_exists;
            let new_config = serializable_config(&resolved, values, profile.clone());
            if changed {
                if let Err(err) = write_config(&resolved.path, &new_config) {
                    eprintln!("error: {err}");
                    return FEATURES_IO_EXIT;
                }
            }
            if toggle.json {
                let updated = Resolved {
                    path: resolved.path.clone(),
                    file_exists: true,
                    config: new_config,
                };
                let entry = build_entry(&updated, def);
                let payload = serde_json::json!({
                    "changed": changed,
                    "enabledNow": newly_enabled,
                    "featuresFile": resolved.path.display().to_string(),
                    "profile": profile,
                    "feature": entry,
                });
                println!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
            } else if newly_enabled.is_empty() {
                println!("already enabled: {id}");
            } else {
                println!("enabled: {}", newly_enabled.join(", "));
                println!("features file: {}", resolved.path.display());
            }
            0
        }
        FeatureCommand::Disable(toggle) => {
            let id = toggle.id.as_str();
            if feature_def(id).is_none() {
                return unknown_feature_error(id);
            }
            let resolved = match load_resolved(cli_override) {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("error: {err}");
                    return FEATURES_IO_EXIT;
                }
            };
            let mut values = resolved.raw_values();
            if !values.get(id).copied().unwrap_or(false) {
                if toggle.json {
                    let payload = serde_json::json!({
                        "changed": false,
                        "featuresFile": resolved.path.display().to_string(),
                        "id": id,
                        "enabled": resolved.is_enabled(id),
                    });
                    println!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
                } else {
                    println!("already disabled: {id}");
                }
                return 0;
            }
            let blockers: Vec<&'static str> = transitive_dependents(id)
                .into_iter()
                .filter(|dep| resolved.is_enabled(dep))
                .collect();
            if !blockers.is_empty() {
                eprintln!(
                    "error: cannot disable '{id}' while dependent feature(s) are enabled: {}",
                    blockers.join(", ")
                );
                eprintln!("disable them first, e.g. muse-ops features disable {}", blockers[0]);
                return FEATURES_USAGE_EXIT;
            }
            values.insert(id.to_string(), false);
            let profile = detect_profile(&values);
            let config = serializable_config(&resolved, values, profile.clone());
            if let Err(err) = write_config(&resolved.path, &config) {
                eprintln!("error: {err}");
                return FEATURES_IO_EXIT;
            }
            if toggle.json {
                let updated = Resolved {
                    path: resolved.path.clone(),
                    file_exists: true,
                    config,
                };
                let entry = feature_def(id).map(|d| build_entry(&updated, d));
                let payload = serde_json::json!({
                    "changed": true,
                    "featuresFile": resolved.path.display().to_string(),
                    "profile": profile,
                    "feature": entry,
                });
                println!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
            } else {
                println!("disabled: {id}");
                println!("features file: {}", resolved.path.display());
            }
            0
        }
        FeatureCommand::ApplyProfile(apply) => {
            let Some(ids) = profile_features(&apply.profile) else {
                eprintln!(
                    "error: unknown profile '{}'; valid profiles: {}",
                    apply.profile,
                    PROFILE_NAMES.join(", ")
                );
                return FEATURES_USAGE_EXIT;
            };
            let resolved = match load_resolved(cli_override) {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("error: {err}");
                    return FEATURES_IO_EXIT;
                }
            };
            let allowed: BTreeSet<&str> = ids.iter().copied().collect();
            let mut values = BTreeMap::new();
            for def in FEATURES {
                values.insert(def.id.to_string(), allowed.contains(def.id));
            }
            let config = serializable_config(&resolved, values, apply.profile.clone());
            if let Err(err) = write_config(&resolved.path, &config) {
                eprintln!("error: {err}");
                return FEATURES_IO_EXIT;
            }
            let updated = Resolved {
                path: resolved.path.clone(),
                file_exists: true,
                config,
            };
            let out = list_output(&updated);
            if apply.json {
                let payload = serde_json::json!({
                    "changed": true,
                    "featuresFile": updated.path.display().to_string(),
                    "profile": apply.profile,
                    "enabled": enabled_ids(&updated.raw_values()),
                    "features": out.features,
                });
                println!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
            } else {
                println!("applied profile: {} -> {}", apply.profile, updated.path.display());
                println!("enabled features: {}", enabled_ids(&updated.raw_values()).join(", "));
            }
            0
        }
        FeatureCommand::IsEnabled(check) => {
            let id = check.id.as_str();
            let Some(def) = feature_def(id) else {
                return unknown_feature_error(id);
            };
            let resolved = match load_resolved(cli_override) {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("error: {err}");
                    return FEATURES_IO_EXIT;
                }
            };
            let enabled = resolved.is_enabled(id);
            if check.json {
                let payload = serde_json::json!({
                    "id": id,
                    "enabled": enabled,
                    "configuredEnabled": resolved.configured_enabled(id),
                    "source": resolved.source(id),
                    "featuresFile": resolved.path.display().to_string(),
                });
                println!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
            } else {
                println!("{}", if enabled { "enabled" } else { "disabled" });
            }
            if enabled {
                let _ = def;
                0
            } else {
                1
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_ids_are_unique_and_dependencies_known() {
        let mut seen = BTreeSet::new();
        for def in FEATURES {
            assert!(seen.insert(def.id), "duplicate feature id {}", def.id);
            for dep in def.dependencies {
                assert!(feature_def(dep).is_some(), "unknown dependency {dep} for {}", def.id);
            }
        }
    }

    #[test]
    fn profiles_reference_known_ids_and_respect_dependencies() {
        for name in PROFILE_NAMES {
            let ids = profile_features(name).expect("profile defined");
            let set: BTreeSet<&str> = ids.iter().copied().collect();
            for id in ids {
                let def = feature_def(id).expect("profile id known");
                for dep in def.dependencies {
                    assert!(
                        set.contains(dep),
                        "profile {name} includes {id} but not dependency {dep}"
                    );
                }
            }
        }
    }

    #[test]
    fn command_mapping_targets_known_features() {
        for cmd in [
            "thread-watch",
            "thread-watch-ensure",
            "thread-watch-gc",
            "service-watch",
            "tailnet-forward",
            "discord-profile",
            "todo",
            "event",
            "inbox",
            "task",
            "error-watch",
            "sanitize-check",
            "verify-thread",
            "capacity",
            "stats",
            "inmu-route",
        ] {
            let feature = feature_for_command(cmd).expect("command mapped");
            assert!(feature_def(feature).is_some(), "{cmd} -> {feature}");
        }
    }
}
