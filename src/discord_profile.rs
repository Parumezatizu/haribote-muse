use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{Args as ClapArgs, ValueEnum};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::util::{create_parent_dir, expand_tilde, hermes_home, nonempty_env, now_iso8601};

const MAX_DESCRIPTION_CHARS: usize = 400;
const DEFAULT_DISCORD_API_BASE: &str = "https://discord.com/api/v10";
const DEFAULT_DISCORD_USER_AGENT: &str =
    "DiscordBot (https://github.com/Parumezatizu/haribote-muse, 0.1)";
const DEFAULT_OPENCODE_USAGE_URL: &str = "https://opencode.ai/zen/go/v1/usage";
const DEFAULT_CONTEXT_LENGTH_FALLBACK: u64 = 256_000;

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshMode {
    Usage,
    Ctx,
    Model,
    All,
}

impl RefreshMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Usage => "usage",
            Self::Ctx => "ctx",
            Self::Model => "model",
            Self::All => "all",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "usage" => Some(Self::Usage),
            "ctx" => Some(Self::Ctx),
            "model" => Some(Self::Model),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

#[derive(ClapArgs, Debug, Default, Clone)]
pub struct Args {
    /// Print the generated description and data sources without PATCHing Discord
    #[arg(long)]
    pub dry_run: bool,
    /// Which fields to refresh (overrides DISCORD_PROFILE_REFRESH; default: all)
    #[arg(long, value_enum)]
    pub refresh: Option<RefreshMode>,
    /// Hermes home directory (overrides HERMES_HOME)
    #[arg(long)]
    pub hermes_home: Option<String>,
    /// Path to Hermes SQLite state DB (overrides HERMES_STATE_DB)
    #[arg(long)]
    pub state_db: Option<String>,
    /// Path to Hermes config.yaml (overrides HERMES_CONFIG_PATH)
    #[arg(long)]
    pub config_path: Option<String>,
    /// Path to Hermes sessions.json (overrides HERMES_SESSIONS_JSON)
    #[arg(long)]
    pub sessions_json: Option<String>,
    /// Path to Hermes .env file for secrets fallback (overrides HERMES_ENV_PATH)
    #[arg(long)]
    pub env_path: Option<String>,
    /// Path to discord-profile state cache JSON (overrides DISCORD_PROFILE_STATE_PATH)
    #[arg(long)]
    pub state_path: Option<String>,
    /// Discord API base URL (overrides DISCORD_API_BASE)
    #[arg(long)]
    pub discord_api_base: Option<String>,
    /// Discord API User-Agent header (overrides DISCORD_USER_AGENT)
    #[arg(long)]
    pub discord_user_agent: Option<String>,
    /// OpenCode Go usage endpoint URL (overrides OPENCODE_USAGE_URL)
    #[arg(long)]
    pub opencode_usage_url: Option<String>,
    /// Override model context length in tokens (overrides MUSE_OPS_CONTEXT_LENGTH)
    #[arg(long)]
    pub context_length: Option<u64>,
}

#[derive(Debug, Default, Clone)]
struct HermesPaths {
    home: PathBuf,
    state_db: PathBuf,
    config_path: PathBuf,
    sessions_json: PathBuf,
    env_path: PathBuf,
    state_path: PathBuf,
}

impl HermesPaths {
    fn from_args_and_env(args: &Args) -> Self {
        let home = hermes_home(args.hermes_home.as_deref());
        let resolve_path = |cli: Option<&str>, env_name: &str, default: PathBuf| -> PathBuf {
            cli.filter(|v| !v.is_empty())
                .map(expand_tilde)
                .or_else(|| nonempty_env(env_name).map(|v| expand_tilde(&v)))
                .unwrap_or(default)
        };
        let state_db = resolve_path(args.state_db.as_deref(), "HERMES_STATE_DB", home.join("state.db"));
        let config_path = resolve_path(
            args.config_path.as_deref(),
            "HERMES_CONFIG_PATH",
            home.join("config.yaml"),
        );
        let sessions_json = resolve_path(
            args.sessions_json.as_deref(),
            "HERMES_SESSIONS_JSON",
            home.join("sessions/sessions.json"),
        );
        let env_path = resolve_path(args.env_path.as_deref(), "HERMES_ENV_PATH", home.join(".env"));
        let state_path = resolve_path(
            args.state_path.as_deref(),
            "DISCORD_PROFILE_STATE_PATH",
            home.join("cache/discord_profile_state.json"),
        );
        Self {
            home,
            state_db,
            config_path,
            sessions_json,
            env_path,
            state_path,
        }
    }
}

fn resolve_refresh_mode(args: &Args) -> Result<RefreshMode, String> {
    if let Some(mode) = args.refresh {
        return Ok(mode);
    }
    if let Some(raw) = nonempty_env("DISCORD_PROFILE_REFRESH") {
        return RefreshMode::parse(&raw).ok_or_else(|| {
            format!("invalid DISCORD_PROFILE_REFRESH value '{raw}' (expected usage|ctx|model|all)")
        });
    }
    Ok(RefreshMode::All)
}

#[derive(Debug, Default, Clone)]
struct ParsedConfig {
    model_default: Option<String>,
    model_context_length: Option<u64>,
    reasoning_effort: Option<String>,
    reasoning_overrides: HashMap<String, String>,
}

#[derive(Debug, Clone)]
struct SessionSnapshot {
    session_id: String,
    model: String,
    provider: Option<String>,
    context_used: u64,
    context_max: u64,
    effort: String,
    effort_source: String,
    model_source: String,
    session_source: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SessionModelOverride {
    model: String,
    provider: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SessionCache {
    #[serde(default, rename = "sessionId")]
    session_id: String,
    #[serde(default)]
    model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    #[serde(default)]
    effort: String,
    #[serde(default, rename = "effortSource")]
    effort_source: String,
    #[serde(default, rename = "contextUsed")]
    context_used: u64,
    #[serde(default, rename = "contextMax")]
    context_max: u64,
    #[serde(default, rename = "updatedAt")]
    updated_at: u64,
}

impl SessionCache {
    fn is_usable(&self) -> bool {
        !self.model.trim().is_empty() && self.context_max > 0
    }

    fn from_snapshot(snapshot: &SessionSnapshot, updated_at: u64) -> Self {
        Self {
            session_id: snapshot.session_id.clone(),
            model: snapshot.model.clone(),
            provider: snapshot.provider.clone(),
            effort: snapshot.effort.clone(),
            effort_source: snapshot.effort_source.clone(),
            context_used: snapshot.context_used,
            context_max: snapshot.context_max,
            updated_at,
        }
    }

    fn to_snapshot(&self) -> SessionSnapshot {
        SessionSnapshot {
            session_id: self.session_id.clone(),
            model: self.model.clone(),
            provider: self.provider.clone(),
            context_used: self.context_used,
            context_max: self.context_max,
            effort: self.effort.clone(),
            effort_source: if self.effort_source.is_empty() {
                "sessionCache".to_string()
            } else {
                self.effort_source.clone()
            },
            model_source: "sessionCache".to_string(),
            session_source: format!("sessionCache (updatedAt={})", self.updated_at),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct UsageSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "fiveHour")]
    five_hour: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    weekly: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    monthly: Option<f64>,
}

impl UsageSnapshot {
    fn is_empty(&self) -> bool {
        self.five_hour.is_none() && self.weekly.is_none() && self.monthly.is_none()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UsageCache {
    #[serde(rename = "fetchedAt")]
    fetched_at: u64,
    #[serde(flatten)]
    usage: UsageSnapshot,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ProfileState {
    #[serde(default)]
    description: String,
    #[serde(default)]
    hash: String,
    #[serde(default, rename = "usageCache", skip_serializing_if = "Option::is_none")]
    usage_cache: Option<UsageCache>,
    #[serde(default, rename = "sessionCache", skip_serializing_if = "Option::is_none")]
    session_cache: Option<SessionCache>,
    #[serde(default, rename = "updatedAt")]
    updated_at: String,
}

#[derive(Debug, Clone)]
struct UsageResult {
    usage: Option<UsageSnapshot>,
    source: String,
    fetched_at: Option<u64>,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn dotenv_value(path: &Path, key: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let trimmed = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
        let Some((k, raw_value)) = trimmed.split_once('=') else {
            continue;
        };
        if k.trim() != key {
            continue;
        }
        let mut value = raw_value.trim().to_string();
        if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            value = value[1..value.len() - 1].to_string();
        }
        if !value.is_empty() {
            return Some(value);
        }
    }
    None
}

fn resolve_secret(paths: &HermesPaths, name: &str) -> Option<String> {
    if let Ok(value) = std::env::var(name) {
        let value = value.trim().to_string();
        if !value.is_empty() {
            return Some(value);
        }
    }
    dotenv_value(&paths.env_path, name)
}

fn strip_yaml_comment(raw: &str) -> &str {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    for i in 0..bytes.len() {
        match bytes[i] {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'#' if !in_single && !in_double && (i == 0 || bytes[i - 1].is_ascii_whitespace()) => {
                return trimmed[..i].trim();
            }
            _ => {}
        }
    }
    trimmed
}

fn unquote_yaml(value: &str) -> String {
    let v = value.trim();
    if v.len() >= 2
        && ((v.starts_with('"') && v.ends_with('"'))
            || (v.starts_with('\'') && v.ends_with('\'')))
    {
        return v[1..v.len() - 1].to_string();
    }
    v.to_string()
}

fn normalize_effort_value(raw: &str) -> Option<String> {
    let value = unquote_yaml(&strip_yaml_comment(raw));
    if value.is_empty() {
        return None;
    }
    if value.starts_with('{') && value.ends_with('}') {
        // Inline YAML dict: {enabled: false, effort: low}
        let inner = &value[1..value.len() - 1];
        let mut enabled: Option<bool> = None;
        let mut effort: Option<String> = None;
        for part in inner.split(',') {
            let Some((k, v)) = part.split_once(':') else {
                continue;
            };
            let k = k.trim();
            let v = unquote_yaml(v.trim());
            if k == "enabled" {
                enabled = Some(!matches!(v.to_ascii_lowercase().as_str(), "false" | "no" | "off"));
            } else if k == "effort" && !v.is_empty() {
                effort = Some(v);
            }
        }
        if enabled == Some(false) {
            return Some("off".to_string());
        }
        return effort;
    }
    let lower = value.to_ascii_lowercase();
    if matches!(lower.as_str(), "none" | "false" | "disabled" | "off") {
        return Some("off".to_string());
    }
    Some(lower)
}

fn parse_hermes_config(path: &Path) -> ParsedConfig {
    let mut parsed = ParsedConfig::default();
    let Ok(text) = fs::read_to_string(path) else {
        return parsed;
    };
    let mut top_section = String::new();
    let mut in_overrides = false;
    let mut overrides_indent = 0usize;
    let mut agent_indent = 0usize;

    for raw_line in text.lines() {
        if raw_line.trim().is_empty() || raw_line.trim_start().starts_with('#') {
            continue;
        }
        let indent = raw_line.len() - raw_line.trim_start().len();
        let content = raw_line.trim_start();
        let Some((key_part, value_part)) = content.split_once(':') else {
            continue;
        };
        let key = unquote_yaml(key_part);

        if in_overrides {
            if indent > overrides_indent {
                let overrides_value = strip_yaml_comment(value_part);
                if let Some(effort) = normalize_effort_value(overrides_value) {
                    parsed.reasoning_overrides.insert(key, effort);
                }
                continue;
            }
            in_overrides = false;
        }

        if indent == 0 {
            top_section = key.clone();
            if top_section == "agent" {
                agent_indent = usize::MAX;
            }
            continue;
        }

        match top_section.as_str() {
            "model" if indent > 0 => match key.as_str() {
                "default" | "model" => {
                    let v = unquote_yaml(strip_yaml_comment(value_part));
                    if !v.is_empty() {
                        parsed.model_default = Some(v);
                    }
                }
                "context_length" => {
                    let v = unquote_yaml(strip_yaml_comment(value_part));
                    if let Ok(n) = v.parse::<u64>() {
                        if n > 0 {
                            parsed.model_context_length = Some(n);
                        }
                    }
                }
                _ => {}
            },
            "agent" => {
                if agent_indent == usize::MAX {
                    agent_indent = indent;
                }
                if indent == agent_indent {
                    if key == "reasoning_effort" {
                        if let Some(effort) = normalize_effort_value(value_part) {
                            parsed.reasoning_effort = Some(effort);
                        }
                    } else if key == "reasoning_overrides" {
                        in_overrides = true;
                        overrides_indent = indent;
                    }
                }
            }
            _ => {}
        }
    }
    parsed
}

fn model_variants(model: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut add = |s: &str| {
        if s.is_empty() {
            return;
        }
        let mut v = vec![
            s.to_string(),
            s.replace('.', "-"),
            s.replace('-', "."),
        ];
        if let Some((_, bare)) = s.rsplit_once('/') {
            v.push(bare.to_string());
            v.push(bare.replace('.', "-"));
            v.push(bare.replace('-', "."));
        }
        for item in v {
            if !item.is_empty() && !out.contains(&item) {
                out.push(item);
            }
        }
    };
    add(model);
    out
}

fn resolve_effort(model: &str, config: &ParsedConfig) -> (String, String) {
    let variants = model_variants(model);
    for variant in &variants {
        if let Some(effort) = config.reasoning_overrides.get(variant) {
            return (effort.clone(), format!("config.yaml agent.reasoning_overrides[{variant}]"));
        }
    }
    for (key, effort) in &config.reasoning_overrides {
        if let Some((_, bare)) = key.rsplit_once('/') {
            let bare_variants = model_variants(bare);
            if bare_variants.iter().any(|v| variants.contains(v)) {
                return (effort.clone(), format!("config.yaml agent.reasoning_overrides[{key}]"));
            }
        }
    }
    if let Some(effort) = &config.reasoning_effort {
        return (
            effort.clone(),
            "config.yaml agent.reasoning_effort".to_string(),
        );
    }
    ("?".to_string(), "unavailable (not persisted in session; no config value)".to_string())
}

fn builtin_context_length(model: &str) -> Option<u64> {
    let m = model.to_ascii_lowercase();
    if m.contains("deepseek-v4") || m.contains("deepseek-chat") || m.contains("deepseek-reasoner") || m.contains("deepseek-flash") {
        return Some(1_000_000);
    }
    if m.contains("deepseek") {
        return Some(128_000);
    }
    if m.contains("claude") {
        return Some(200_000);
    }
    if m.contains("gemini") {
        return Some(1_048_576);
    }
    if m.contains("gpt-4.1") {
        return Some(1_047_576);
    }
    if m.contains("gpt-4") {
        return Some(128_000);
    }
    if m.contains("llama") || m.contains("qwen") {
        return Some(131_072);
    }
    None
}

fn resolve_context_length(
    model: &str,
    config: &ParsedConfig,
    cli_override: Option<u64>,
) -> u64 {
    if let Some(n) = cli_override.filter(|&n| n > 0) {
        return n;
    }
    if let Ok(raw) = std::env::var("MUSE_OPS_CONTEXT_LENGTH") {
        if let Ok(n) = raw.trim().parse::<u64>() {
            if n > 0 {
                return n;
            }
        }
    }
    if let Some(n) = config.model_context_length {
        return n;
    }
    builtin_context_length(model).unwrap_or(DEFAULT_CONTEXT_LENGTH_FALLBACK)
}

fn is_cjk_dense(ch: char) -> bool {
    matches!(ch as u32,
        0x1100..=0x11ff | 0x2e80..=0x9fff | 0xa960..=0xa97f |
        0xac00..=0xd7af | 0xf900..=0xfaff | 0xff00..=0xffef)
}

fn estimate_tokens_rough(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    let mut dense = 0u64;
    let mut other = String::new();
    for ch in text.chars() {
        if is_cjk_dense(ch) {
            dense += 1;
        } else {
            other.push(ch);
        }
    }
    dense + ((other.len() as u64 + 3) / 4)
}

fn estimate_delta_tokens(messages: &[MessageRow], start_index: usize) -> u64 {
    if start_index >= messages.len() {
        return 0;
    }
    let mut slice = &messages[start_index..];
    if slice.first().map(|m| m.role.as_str()) == Some("assistant") {
        slice = &slice[1..];
    }
    slice
        .iter()
        .map(|m| {
            let mut total = 8;
            for text in [
                m.content.as_deref(),
                m.api_content.as_deref(),
                m.tool_calls.as_deref(),
                m.reasoning.as_deref(),
                m.reasoning_content.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                total += estimate_tokens_rough(text);
            }
            total
        })
        .sum()
}

struct MessageRow {
    role: String,
    content: Option<String>,
    api_content: Option<String>,
    tool_calls: Option<String>,
    reasoning: Option<String>,
    reasoning_content: Option<String>,
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

fn read_discord_model_override(
    sessions_json_path: &Path,
    session_id: &str,
) -> Option<SessionModelOverride> {
    let text = fs::read_to_string(sessions_json_path).ok()?;
    let root: Value = serde_json::from_str(&text).ok()?;
    let obj = root.as_object()?;

    let extract_override = |entry: &Value| -> Option<SessionModelOverride> {
        let ov = entry.get("model_override")?.as_object()?;
        let model = ov
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?
            .to_string();
        let provider = ov
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Some(SessionModelOverride { model, provider })
    };

    // 1. Exact session_id match (key or entry.session_id / entry.id)
    if !session_id.is_empty() {
        if let Some(entry) = obj.get(session_id) {
            if let Some(ov) = extract_override(entry) {
                return Some(ov);
            }
        }
        for entry in obj.values() {
            let entry_sid = entry
                .get("session_id")
                .or_else(|| entry.get("id"))
                .and_then(Value::as_str);
            if entry_sid == Some(session_id) {
                if let Some(ov) = extract_override(entry) {
                    return Some(ov);
                }
            }
        }
    }

    // 2. Fallback: latest Discord entry carrying model_override
    let mut best: Option<(String, SessionModelOverride)> = None;
    for (key, entry) in obj {
        let is_discord = key.to_ascii_lowercase().contains("discord")
            || entry
                .get("platform")
                .or_else(|| entry.get("source"))
                .and_then(Value::as_str)
                .map(|s| s.eq_ignore_ascii_case("discord"))
                .unwrap_or(false);
        if !is_discord {
            continue;
        }
        let Some(ov) = extract_override(entry) else {
            continue;
        };
        let updated = entry
            .get("updated_at")
            .or_else(|| entry.get("last_activity_at"))
            .map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => format!("{n}"),
                _ => String::new(),
            })
            .unwrap_or_default();
        if best
            .as_ref()
            .map(|(best_ts, _)| updated >= *best_ts)
            .unwrap_or(true)
        {
            best = Some((updated, ov));
        }
    }
    best.map(|(_, ov)| ov)
}

fn read_latest_discord_session(
    paths: &HermesPaths,
    config: &ParsedConfig,
    context_length_override: Option<u64>,
    refresh_mode: RefreshMode,
) -> Result<SessionSnapshot, String> {
    let state_db = &paths.state_db;
    let conn = Connection::open_with_flags(
        state_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("failed to open state.db read-only: {e}"))?;
    let _ = conn.busy_timeout(Duration::from_secs(2));

    let row: Option<(String, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT id, model, model_config FROM sessions \
             WHERE source = 'discord' AND archived = 0 \
             ORDER BY COALESCE(last_activity_at, started_at) DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .ok();
    let Some((session_id, session_model, model_config_raw)) = row else {
        return Err("no active Discord session found in state.db".to_string());
    };

    let model_config: Value = model_config_raw
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    let runtime = model_config.get("gateway_runtime");
    let runtime_provider = runtime
        .and_then(|r| r.get("provider"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let runtime_model = runtime
        .and_then(|r| r.get("model"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let db_model = session_model
        .filter(|s| !s.trim().is_empty())
        .or(runtime_model);
    let model_override = read_discord_model_override(&paths.sessions_json, &session_id);
    let config_is_newer_or_equal = match (file_mtime(&paths.config_path), file_mtime(state_db)) {
        (Some(cfg_t), Some(db_t)) => cfg_t >= db_t,
        _ => false,
    };

    let (model, provider, model_source) = if let Some(ov) = model_override {
        (
            ov.model,
            ov.provider.or(runtime_provider),
            "sessions.json model_override".to_string(),
        )
    } else if refresh_mode == RefreshMode::Model && config_is_newer_or_equal {
        if let Some(cfg_model) = config.model_default.clone() {
            (cfg_model, runtime_provider, "config.yaml model.default".to_string())
        } else {
            (
                db_model.unwrap_or_else(|| "unknown".to_string()),
                runtime_provider,
                "state.db sessions.model".to_string(),
            )
        }
    } else if let Some(m) = db_model {
        (m, runtime_provider, "state.db sessions.model".to_string())
    } else if let Some(cfg_model) = config.model_default.clone() {
        (cfg_model, runtime_provider, "config.yaml model.default".to_string())
    } else {
        ("unknown".to_string(), runtime_provider, "unknown".to_string())
    };

    let context_max = resolve_context_length(&model, config, context_length_override);
    let mut context_used: u64 = 0;
    let mut anchor_valid = false;
    if let Some(anchor) = model_config.get("_usage_anchor").and_then(Value::as_object) {
        let prompt_tokens = anchor
            .get("prompt_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let completion_tokens = anchor
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let base_count = anchor
            .get("base_count")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;

        if prompt_tokens > 0 {
            let mut messages: Vec<MessageRow> = Vec::new();
            if base_count > 0 {
                if let Ok(mut stmt) = conn.prepare(
                    "SELECT role, content, api_content, tool_calls, reasoning, reasoning_content \
                     FROM messages WHERE session_id = ?1 AND active = 1 AND compacted = 0 \
                     ORDER BY id ASC",
                ) {
                    if let Ok(iter) = stmt.query_map([&session_id], |row| {
                        Ok(MessageRow {
                            role: row.get::<_, String>(0)?,
                            content: row.get(1)?,
                            api_content: row.get(2)?,
                            tool_calls: row.get(3)?,
                            reasoning: row.get(4)?,
                            reasoning_content: row.get(5)?,
                        })
                    }) {
                        for m in iter.flatten() {
                            messages.push(m);
                        }
                    }
                }
            }
            let role_matches = messages.len() >= base_count
                && base_count > 0
                && messages
                    .get(base_count - 1)
                    .map(|m| {
                        anchor
                            .get("base_last_role")
                            .and_then(Value::as_str)
                            .map(|role| role == m.role)
                            .unwrap_or(true)
                    })
                    .unwrap_or(false);
            let delta = if role_matches {
                estimate_delta_tokens(&messages, base_count)
            } else {
                0
            };
            context_used = prompt_tokens
                .saturating_add(completion_tokens)
                .saturating_add(delta);
            anchor_valid = role_matches;
        }
    }
    if !anchor_valid {
        // Fall back to a rough estimate over active messages if the anchor is absent/stale.
        if context_used == 0 {
            if let Ok(mut stmt) = conn.prepare(
                "SELECT role, content, api_content, tool_calls, reasoning, reasoning_content \
                 FROM messages WHERE session_id = ?1 AND active = 1 AND compacted = 0 \
                 ORDER BY id ASC",
            ) {
                let mut msgs = Vec::new();
                if let Ok(iter) = stmt.query_map([&session_id], |row| {
                    Ok(MessageRow {
                        role: row.get::<_, String>(0)?,
                        content: row.get(1)?,
                        api_content: row.get(2)?,
                        tool_calls: row.get(3)?,
                        reasoning: row.get(4)?,
                        reasoning_content: row.get(5)?,
                    })
                }) {
                    for m in iter.flatten() {
                        msgs.push(m);
                    }
                }
                context_used = estimate_delta_tokens(&msgs, 0);
            }
        }
    }
    if context_max > 0 {
        context_used = context_used.min(context_max);
    }

    let (effort, effort_source) = resolve_effort(&model, config);

    Ok(SessionSnapshot {
        session_id,
        model,
        provider,
        context_used,
        context_max,
        effort,
        effort_source,
        model_source,
        session_source: "state.db".to_string(),
    })
}

fn format_token_count(tokens: u64) -> String {
    if tokens < 1_000 {
        return tokens.to_string();
    }
    if tokens < 1_000_000 {
        return format!("{}k", ((tokens as f64) / 1_000.0).round() as u64);
    }
    let millions = (tokens as f64) / 1_000_000.0;
    if (millions - millions.round()).abs() < 0.05 {
        format!("{}M", millions.round() as u64)
    } else {
        format!("{millions:.1}M")
    }
}

fn format_pct(percent: f64) -> String {
    let clamped = percent.clamp(0.0, 100.0);
    format!("{:.0}%", clamped.round())
}

fn format_usage_line(usage: &UsageSnapshot) -> Option<String> {
    if usage.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    if let Some(v) = usage.five_hour {
        parts.push(format!("5h {}", format_pct(v)));
    }
    if let Some(v) = usage.weekly {
        parts.push(format!("週 {}", format_pct(v)));
    }
    if let Some(v) = usage.monthly {
        parts.push(format!("月 {}", format_pct(v)));
    }
    Some(format!("📊 OpenCode Go: {}", parts.join(" / ")))
}

fn truncate_description(description: &str, max_chars: usize) -> String {
    if description.chars().count() <= max_chars {
        return description.to_string();
    }
    let mut out: String = description.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn build_description(snapshot: &SessionSnapshot, usage: &UsageSnapshot) -> String {
    let mut lines = Vec::new();
    lines.push(format!("🧠 {} · effort {}", snapshot.model, snapshot.effort));
    let pct = if snapshot.context_max > 0 {
        ((snapshot.context_used as f64) / (snapshot.context_max as f64) * 100.0).round() as u64
    } else {
        0
    };
    lines.push(format!(
        "🧩 ctx {}% ({}/{})",
        pct.min(100),
        format_token_count(snapshot.context_used),
        format_token_count(snapshot.context_max)
    ));
    if let Some(usage_line) = format_usage_line(usage) {
        lines.push(usage_line);
    }
    truncate_description(&lines.join("\n"), MAX_DESCRIPTION_CHARS)
}

fn parse_usage_response(body: &Value) -> Option<UsageSnapshot> {
    let usage = body.get("usage")?;
    let lane = |field: &str| -> Option<f64> {
        usage
            .get(field)
            .and_then(|v| v.get("percent"))
            .and_then(Value::as_f64)
            .map(|v| v.clamp(0.0, 100.0))
    };
    let snapshot = UsageSnapshot {
        five_hour: lane("rolling"),
        weekly: lane("weekly"),
        monthly: lane("monthly"),
    };
    if snapshot.is_empty() {
        None
    } else {
        Some(snapshot)
    }
}

fn fetch_usage_live(url: &str, api_key: &str) -> Result<UsageSnapshot, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(8))
        .build();
    let response = agent
        .get(url)
        .set("Authorization", &format!("Bearer {api_key}"))
        .set("Accept", "application/json")
        .set("User-Agent", "muse-ops/0.1")
        .call();
    match response {
        Ok(resp) => {
            let text = resp
                .into_string()
                .map_err(|_| "failed to read usage response body".to_string())?;
            let body: Value =
                serde_json::from_str(&text).map_err(|_| "invalid usage JSON".to_string())?;
            parse_usage_response(&body).ok_or_else(|| "usage response has no windows".to_string())
        }
        Err(ureq::Error::Status(code, _)) => Err(format!("HTTP {code}")),
        Err(ureq::Error::Transport(err)) => Err(format!("transport error: {err}")),
    }
}

fn resolve_usage(
    paths: &HermesPaths,
    prev_cache: Option<&UsageCache>,
    usage_url_override: Option<&str>,
    fetch_live: bool,
    refresh_mode: RefreshMode,
) -> UsageResult {
    if !fetch_live {
        if let Some(cache) = prev_cache {
            if !cache.usage.is_empty() {
                return UsageResult {
                    usage: Some(cache.usage.clone()),
                    source: format!(
                        "cache (fetchedAt={}, skipped live fetch for refresh={})",
                        cache.fetched_at,
                        refresh_mode.as_str()
                    ),
                    fetched_at: Some(cache.fetched_at),
                };
            }
        }
        return UsageResult {
            usage: None,
            source: format!(
                "unavailable (skipped live fetch for refresh={}, no cache)",
                refresh_mode.as_str()
            ),
            fetched_at: None,
        };
    }
    let usage_url = usage_url_override
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| nonempty_env("OPENCODE_USAGE_URL"))
        .unwrap_or_else(|| DEFAULT_OPENCODE_USAGE_URL.to_string());
    if let Some(api_key) = resolve_secret(paths, "OPENCODE_GO_API_KEY") {
        match fetch_usage_live(&usage_url, &api_key) {
            Ok(usage) => {
                return UsageResult {
                    usage: Some(usage),
                    source: "live".to_string(),
                    fetched_at: Some(unix_now()),
                }
            }
            Err(err) => {
                if let Some(cache) = prev_cache {
                    if !cache.usage.is_empty() {
                        return UsageResult {
                            usage: Some(cache.usage.clone()),
                            source: format!("cache (live failed: {err})"),
                            fetched_at: Some(cache.fetched_at),
                        };
                    }
                }
                return UsageResult {
                    usage: None,
                    source: format!("unavailable (live failed: {err})"),
                    fetched_at: None,
                };
            }
        }
    }
    if let Some(cache) = prev_cache {
        if !cache.usage.is_empty() {
            return UsageResult {
                usage: Some(cache.usage.clone()),
                source: format!("cache (fetchedAt={})", cache.fetched_at),
                fetched_at: Some(cache.fetched_at),
            };
        }
    }
    UsageResult {
        usage: None,
        source: "unavailable (no API key)".to_string(),
        fetched_at: None,
    }
}

fn read_state(path: &Path) -> Option<ProfileState> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_state(path: &Path, state: &ProfileState) -> Result<(), String> {
    create_parent_dir(path).map_err(|e| format!("failed to create state dir: {e}"))?;
    let json = serde_json::to_string_pretty(state)
        .map_err(|e| format!("failed to serialize state: {e}"))?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("discord_profile_state.json");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{nanos}", std::process::id()));
    if let Err(err) = fs::write(&tmp_path, format!("{json}\n")) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed to write temp state: {err}"));
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed to rename temp state: {err}"));
    }
    Ok(())
}

fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    hex::encode(digest)
}

fn patch_discord_description(
    api_base: &str,
    user_agent: &str,
    token: &str,
    description: &str,
) -> Result<(), String> {
    let url = format!("{}/applications/@me", api_base.trim_end_matches('/'));
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .build();
    let body = serde_json::json!({ "description": description });
    let response = agent
        .patch(&url)
        .set("Authorization", &format!("Bot {token}"))
        .set("Content-Type", "application/json")
        .set("User-Agent", user_agent)
        .send_json(body);
    match response {
        Ok(_) => Ok(()),
        Err(ureq::Error::Status(code, resp)) => {
            let retry_after = resp.header("retry-after").unwrap_or("");
            if code == 429 {
                if retry_after.is_empty() {
                    Err("Discord API returned HTTP 429 (rate limited)".to_string())
                } else {
                    Err(format!(
                        "Discord API returned HTTP 429 (retry-after: {retry_after}s)"
                    ))
                }
            } else {
                Err(format!("Discord API returned HTTP {code}"))
            }
        }
        Err(ureq::Error::Transport(err)) => Err(format!("Discord API transport error: {err}")),
    }
}

pub fn run(args: &Args) -> i32 {
    let refresh_mode = match resolve_refresh_mode(args) {
        Ok(mode) => mode,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };
    let paths = HermesPaths::from_args_and_env(args);
    let _ = &paths.home;
    let previous_state = read_state(&paths.state_path);
    let prev_session_cache = previous_state
        .as_ref()
        .and_then(|s| s.session_cache.as_ref())
        .filter(|c| c.is_usable());

    let (snapshot, session_cache_to_save) = if refresh_mode == RefreshMode::Usage {
        if let Some(cached) = prev_session_cache {
            (cached.to_snapshot(), cached.clone())
        } else {
            let config = parse_hermes_config(&paths.config_path);
            match read_latest_discord_session(&paths, &config, args.context_length, refresh_mode) {
                Ok(snap) => {
                    let cache = SessionCache::from_snapshot(&snap, unix_now());
                    (snap, cache)
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    return 1;
                }
            }
        }
    } else {
        let config = parse_hermes_config(&paths.config_path);
        match read_latest_discord_session(&paths, &config, args.context_length, refresh_mode) {
            Ok(snap) => {
                let cache = SessionCache::from_snapshot(&snap, unix_now());
                (snap, cache)
            }
            Err(err) => {
                eprintln!("error: {err}");
                return 1;
            }
        }
    };

    let prev_cache = previous_state
        .as_ref()
        .and_then(|s| s.usage_cache.as_ref());
    let fetch_usage_live_flag = matches!(refresh_mode, RefreshMode::All | RefreshMode::Usage);
    let usage_result = resolve_usage(
        &paths,
        prev_cache,
        args.opencode_usage_url.as_deref(),
        fetch_usage_live_flag,
        refresh_mode,
    );
    let usage = usage_result.usage.clone().unwrap_or(UsageSnapshot {
        five_hour: None,
        weekly: None,
        monthly: None,
    });
    let description = build_description(&snapshot, &usage);
    let hash = sha256_hex(&description);

    if args.dry_run {
        println!("{description}");
        println!();
        println!("--- sources ---");
        println!("refresh: {}", refresh_mode.as_str());
        println!("session: {} ({})", snapshot.session_id, snapshot.session_source);
        println!("model: {} ({})", snapshot.model, snapshot.model_source);
        if let Some(provider) = &snapshot.provider {
            println!("provider: {provider}");
        }
        println!("effort: {} ({})", snapshot.effort, snapshot.effort_source);
        let ctx_source = if snapshot.session_source.starts_with("sessionCache") {
            "sessionCache"
        } else {
            "state.db sessions.model_config._usage_anchor + messages delta"
        };
        println!(
            "context: {}/{} ({}%) from {ctx_source}",
            snapshot.context_used,
            snapshot.context_max,
            if snapshot.context_max > 0 {
                ((snapshot.context_used as f64) / (snapshot.context_max as f64) * 100.0).round()
                    as u64
            } else {
                0
            }
        );
        println!(
            "usage: {} ({})",
            usage_result.source,
            snapshot.provider.as_deref().unwrap_or("opencode-go")
        );
        println!("discord: dry-run (no PATCH sent)");
        return 0;
    }

    let new_state = ProfileState {
        description: description.clone(),
        hash: hash.clone(),
        usage_cache: usage_result.usage.clone().map(|u| UsageCache {
            fetched_at: usage_result.fetched_at.unwrap_or_else(unix_now),
            usage: u,
        }),
        session_cache: Some(session_cache_to_save),
        updated_at: String::new(),
    };

    let unchanged = previous_state
        .as_ref()
        .map(|s| s.description == description && s.hash == hash)
        .unwrap_or(false);

    if unchanged {
        let mut state = new_state;
        state.updated_at = previous_state
            .as_ref()
            .map(|s| s.updated_at.clone())
            .unwrap_or_default();
        if let Err(err) = write_state(&paths.state_path, &state) {
            eprintln!("warning: {err}");
        }
        return 0;
    }

    let Some(token) = resolve_secret(&paths, "DISCORD_BOT_TOKEN") else {
        eprintln!("error: DISCORD_BOT_TOKEN is not configured");
        return 1;
    };
    let api_base = args
        .discord_api_base
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| nonempty_env("DISCORD_API_BASE"))
        .unwrap_or_else(|| DEFAULT_DISCORD_API_BASE.to_string());
    let user_agent = args
        .discord_user_agent
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| nonempty_env("DISCORD_USER_AGENT"))
        .unwrap_or_else(|| DEFAULT_DISCORD_USER_AGENT.to_string());
    if let Err(err) = patch_discord_description(&api_base, &user_agent, &token, &description) {
        eprintln!("error: {err}");
        return 1;
    }
    let mut state = new_state;
    state.updated_at = now_iso8601();
    if let Err(err) = write_state(&paths.state_path, &state) {
        eprintln!("warning: {err}");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot() -> SessionSnapshot {
        SessionSnapshot {
            session_id: "s1".to_string(),
            model: "deepseek-v4.1-flash".to_string(),
            provider: Some("opencode-go".to_string()),
            context_used: 42_000,
            context_max: 100_000,
            effort: "low".to_string(),
            effort_source: "test".to_string(),
            model_source: "test".to_string(),
            session_source: "test".to_string(),
        }
    }

    #[test]
    fn description_matches_expected_format() {
        let usage = UsageSnapshot {
            five_hour: Some(12.0),
            weekly: Some(34.0),
            monthly: Some(41.0),
        };
        let desc = build_description(&sample_snapshot(), &usage);
        assert_eq!(
            desc,
            "🧠 deepseek-v4.1-flash · effort low\n🧩 ctx 42% (42k/100k)\n📊 OpenCode Go: 5h 12% / 週 34% / 月 41%"
        );
    }

    #[test]
    fn description_omits_usage_line_when_missing() {
        let usage = UsageSnapshot {
            five_hour: None,
            weekly: None,
            monthly: None,
        };
        let desc = build_description(&sample_snapshot(), &usage);
        assert!(!desc.contains("OpenCode Go"));
        assert!(desc.contains("effort low"));
    }

    #[test]
    fn description_truncates_to_400_chars() {
        let long = "x".repeat(500);
        let out = truncate_description(&long, MAX_DESCRIPTION_CHARS);
        assert_eq!(out.chars().count(), 400);
        assert!(out.ends_with('…'));

        let mut snap = sample_snapshot();
        snap.model = "あ".repeat(450);
        let desc = build_description(&snap, &UsageSnapshot {
            five_hour: Some(1.0),
            weekly: None,
            monthly: None,
        });
        assert!(desc.chars().count() <= 400);
    }

    #[test]
    fn usage_response_parses_percent_fields() {
        let body = serde_json::json!({
            "usage": {
                "rolling": {"percent": 12.4},
                "weekly": {"percent": 33.6},
                "monthly": {"percent": 40.5}
            }
        });
        let usage = parse_usage_response(&body).unwrap();
        assert_eq!(usage.five_hour, Some(12.4));
        assert_eq!(usage.weekly, Some(33.6));
        assert_eq!(usage.monthly, Some(40.5));
        assert_eq!(
            format_usage_line(&usage).unwrap(),
            "📊 OpenCode Go: 5h 12% / 週 34% / 月 41%"
        );
        assert!(parse_usage_response(&serde_json::json!({"usage": {}})).is_none());
    }

    #[test]
    fn token_formats_use_k_and_m() {
        assert_eq!(format_token_count(42_000), "42k");
        assert_eq!(format_token_count(200_000), "200k");
        assert_eq!(format_token_count(1_000_000), "1M");
        assert_eq!(format_token_count(334_971), "335k");
    }

    #[test]
    fn parses_config_reasoning_and_context() {
        let dir = std::env::temp_dir().join(format!(
            "muse-ops-config-test-{}-{}",
            std::process::id(),
            unix_now()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        fs::write(
            &path,
            "model:\n  default: \"deepseek-v4.1-flash\"\n  context_length: 123456\nagent:\n  reasoning_effort: \"medium\"\n  reasoning_overrides:\n    \"opencode-go/deepseek-v4.1-flash\": low\n  other: true\n",
        )
        .unwrap();
        let cfg = parse_hermes_config(&path);
        assert_eq!(cfg.model_default.as_deref(), Some("deepseek-v4.1-flash"));
        assert_eq!(cfg.model_context_length, Some(123_456));
        assert_eq!(cfg.reasoning_effort.as_deref(), Some("medium"));
        let (effort, source) = resolve_effort("deepseek-v4.1-flash", &cfg);
        assert_eq!(effort, "low");
        assert!(source.contains("reasoning_overrides"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn effort_dict_and_disabled_values() {
        assert_eq!(normalize_effort_value("\"low\""), Some("low".to_string()));
        assert_eq!(normalize_effort_value("none"), Some("off".to_string()));
        assert_eq!(
            normalize_effort_value("{enabled: false, effort: high}"),
            Some("off".to_string())
        );
        assert_eq!(
            normalize_effort_value("{enabled: true, effort: thinking}"),
            Some("thinking".to_string())
        );
    }
}
