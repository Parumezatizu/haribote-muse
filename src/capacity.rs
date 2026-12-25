use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Args as ClapArgs;
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::Value;

use crate::util::{expand_tilde, json_count, json_truthy, nonempty_env, now_iso8601};

const DEFAULT_MAX_PARALLEL: u64 = 2;
const DEFAULT_LOW_QUOTA_PERCENT: f64 = 15.0;
const FALLBACK_MODEL: &str = "opencode-go/deepseek-v4.1-flash";

#[derive(ClapArgs, Debug, Clone)]
pub struct Args {
    /// Path to T3 Code state sqlite (default ~/.t3/userdata/statev2.sqlite; overrides T3_DB_PATH)
    #[arg(long)]
    pub t3_db: Option<String>,
    /// Path to quota snapshot JSON (default ~/.t3/quota-plugin/snapshot.json)
    #[arg(long)]
    pub quota_snapshot: Option<String>,
    /// Optional HTTP URL returning the quota snapshot JSON (overrides snapshot file)
    #[arg(long)]
    pub quota_url: Option<String>,
    /// Maximum concurrent Gemini/parallel task slots allowed (default: 2)
    #[arg(long, default_value_t = DEFAULT_MAX_PARALLEL)]
    pub max_parallel: u64,
    /// Gemini quota remaining percentage below which parallel execution is discouraged (default: 15)
    #[arg(long, default_value_t = DEFAULT_LOW_QUOTA_PERCENT)]
    pub low_quota_percent: f64,
    /// Machine-readable JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct WindowQuota {
    pub id: String,
    pub label: String,
    pub remaining_percent: Option<f64>,
    pub used_percent: Option<f64>,
    pub reset_at: Option<Value>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ProviderQuota {
    pub status: String,
    pub min_remaining_percent: Option<f64>,
    pub windows: Vec<WindowQuota>,
}

#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct QuotaInfo {
    pub available: bool,
    pub source: String,
    pub snapshot_path: Option<String>,
    pub fetched_at: Option<Value>,
    pub providers: BTreeMap<String, ProviderQuota>,
    pub warnings: Vec<String>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ActiveThreadInfo {
    pub thread_id: String,
    pub title: String,
    pub model: String,
    pub provider: String,
    pub reason: String,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Recommendation {
    pub action: String,
    pub fallback_model: Option<String>,
    pub message: String,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CapacityReport {
    pub generated_at: String,
    pub t3_db: String,
    pub active_threads: u64,
    pub active_gemini_threads: u64,
    pub active_subagents: u64,
    pub active_subagent_threads: u64,
    pub max_parallel: u64,
    pub low_quota_percent: f64,
    pub active_thread_details: Vec<ActiveThreadInfo>,
    pub quota: QuotaInfo,
    pub gemini_min_remaining_percent: Option<f64>,
    pub allow_parallel: bool,
    pub reasons: Vec<String>,
    pub recommended: Recommendation,
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn resolve_t3_db(args: &Args) -> PathBuf {
    if let Some(v) = args.t3_db.as_deref().filter(|s| !s.trim().is_empty()) {
        return expand_tilde(v);
    }
    if let Some(v) = nonempty_env("T3_DB_PATH") {
        return expand_tilde(&v);
    }
    home_dir().join(".t3/userdata/statev2.sqlite")
}

fn resolve_snapshot(args: &Args) -> PathBuf {
    if let Some(v) = args.quota_snapshot.as_deref().filter(|s| !s.trim().is_empty()) {
        return expand_tilde(v);
    }
    if let Some(v) = nonempty_env("T3_QUOTA_SNAPSHOT") {
        return expand_tilde(&v);
    }
    home_dir().join(".t3/quota-plugin/snapshot.json")
}

fn open_db(path: &Path) -> Result<Connection, String> {
    if !path.is_file() {
        return Err(format!("T3 state DB not found: {}", path.display()));
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("failed to open T3 state DB {}: {e}", path.display()))?;
    let _ = conn.busy_timeout(Duration::from_secs(5));
    Ok(conn)
}

fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        [name],
        |_| Ok(()),
    )
    .is_ok()
}

fn model_value_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.trim().to_string(),
        Value::Array(items) => items
            .iter()
            .filter_map(|x| x.as_str().map(str::trim).filter(|s| !s.is_empty()))
            .collect::<Vec<_>>()
            .join("/"),
        _ => String::new(),
    }
}

fn normalize_model_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with('[') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            let joined = model_value_to_string(&v);
            if !joined.is_empty() {
                return joined;
            }
        }
    }
    trimmed.to_string()
}

fn extract_run_model(payload_json: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(payload_json) else {
        return String::new();
    };
    let from_selection = v
        .get("modelSelection")
        .and_then(|m| m.get("model"))
        .map(model_value_to_string)
        .unwrap_or_default();
    if !from_selection.is_empty() {
        return from_selection;
    }
    v.get("model")
        .map(model_value_to_string)
        .unwrap_or_default()
}

fn extract_thread_model(payload: &Value) -> String {
    let from_selection = payload
        .get("modelSelection")
        .and_then(|m| m.get("model"))
        .map(model_value_to_string)
        .unwrap_or_default();
    if !from_selection.is_empty() {
        return from_selection;
    }
    payload
        .get("model")
        .map(model_value_to_string)
        .unwrap_or_default()
}

struct RunInfo {
    status: String,
    model: String,
    provider: String,
}

fn load_activity(conn: &Connection) -> Result<(Vec<ActiveThreadInfo>, u64, u64), String> {
    let mut latest_runs: HashMap<String, RunInfo> = HashMap::new();
    if table_exists(conn, "orchestration_v2_projection_runs") {
        let sql = "SELECT thread_id, status, COALESCE(provider, ''), COALESCE(payload_json, '')
                   FROM orchestration_v2_projection_runs
                   ORDER BY ordinal ASC, rowid ASC";
        if let Ok(mut stmt) = conn.prepare(sql) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            }) {
                for (tid, status, provider, payload) in rows.flatten() {
                    let mut model = extract_run_model(&payload);
                    if model.is_empty() {
                        model = provider.clone();
                    }
                    latest_runs.insert(
                        tid,
                        RunInfo {
                            status,
                            model,
                            provider,
                        },
                    );
                }
            }
        }
    }

    let mut waiting_requests: HashSet<String> = HashSet::new();
    if table_exists(conn, "orchestration_v2_projection_runtime_requests") {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT DISTINCT thread_id FROM orchestration_v2_projection_runtime_requests
             WHERE resolved_at IS NULL
               AND lower(status) NOT IN ('resolved', 'cancelled', 'canceled', 'completed', 'dismissed')",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for tid in rows.flatten() {
                    waiting_requests.insert(tid);
                }
            }
        }
    }

    let mut active_subagents: u64 = 0;
    let mut active_subagent_threads: HashSet<String> = HashSet::new();
    if table_exists(conn, "orchestration_v2_projection_subagents") {
        let q_with_completed = "SELECT thread_id, status, completed_at FROM orchestration_v2_projection_subagents";
        let q_without_completed = "SELECT thread_id, status, NULL FROM orchestration_v2_projection_subagents";
        let stmt_res = conn
            .prepare(q_with_completed)
            .or_else(|_| conn.prepare(q_without_completed));
        if let Ok(mut stmt) = stmt_res {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            }) {
                for (tid, status, completed_at) in rows.flatten() {
                    let done_by_status = matches!(
                        status.trim().to_ascii_lowercase().as_str(),
                        "completed"
                            | "failed"
                            | "cancelled"
                            | "canceled"
                            | "interrupted"
                            | "rolled_back"
                            | "idle"
                    );
                    let done_by_ts = completed_at
                        .as_deref()
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false);
                    if !done_by_status && !done_by_ts {
                        active_subagents += 1;
                        active_subagent_threads.insert(tid);
                    }
                }
            }
        }
    }

    let mut active: Vec<ActiveThreadInfo> = Vec::new();
    if table_exists(conn, "orchestration_v2_projection_threads") {
        let has_archived = conn
            .prepare("PRAGMA table_info(orchestration_v2_projection_threads)")
            .and_then(|mut s| {
                s.query_map([], |r| r.get::<_, String>(1))
                    .map(|rows| rows.flatten().any(|c| c == "archived_at"))
            })
            .unwrap_or(false);
        let has_deleted = conn
            .prepare("PRAGMA table_info(orchestration_v2_projection_threads)")
            .and_then(|mut s| {
                s.query_map([], |r| r.get::<_, String>(1))
                    .map(|rows| rows.flatten().any(|c| c == "deleted_at"))
            })
            .unwrap_or(false);
        let sql = format!(
            "SELECT thread_id, COALESCE(title, ''), COALESCE(payload_json, ''), {} , {} FROM orchestration_v2_projection_threads",
            if has_archived { "archived_at" } else { "NULL" },
            if has_deleted { "deleted_at" } else { "NULL" }
        );
        let stmt_res = conn.prepare(&sql).or_else(|_| {
            conn.prepare(
                "SELECT thread_id, COALESCE(title, ''), COALESCE(payload_json, ''), NULL, NULL FROM orchestration_v2_projection_threads",
            )
        });
        if let Ok(mut stmt) = stmt_res {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            }) {
                for (tid, title, payload_raw, archived, deleted) in rows.flatten() {
                    let payload: Value =
                        serde_json::from_str(&payload_raw).unwrap_or(Value::Null);
                    let is_deleted = deleted
                        .as_deref()
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false)
                        || payload
                            .get("deletedAt")
                            .and_then(Value::as_str)
                            .map(|s| !s.trim().is_empty())
                            .unwrap_or(false);
                    let is_archived = archived
                        .as_deref()
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false)
                        || payload
                            .get("archivedAt")
                            .and_then(Value::as_str)
                            .map(|s| !s.trim().is_empty())
                            .unwrap_or(false);
                    if is_deleted || is_archived {
                        continue;
                    }
                    let settled = payload.get("settled") == Some(&Value::Bool(true))
                        || payload
                            .get("settledAt")
                            .and_then(Value::as_str)
                            .map(|s| !s.trim().is_empty())
                            .unwrap_or(false);
                    if settled {
                        continue;
                    }
                    let run = latest_runs.get(&tid);
                    let status_lower = run
                        .map(|r| r.status.trim().to_ascii_lowercase())
                        .unwrap_or_default();
                    let run_active = matches!(
                        status_lower.as_str(),
                        "running" | "waiting" | "preparing" | "queued" | "starting"
                    );
                    let payload_waiting = json_truthy(payload.get("waitingForInput"))
                        || json_truthy(payload.get("pendingRequestCount"))
                        || json_count(payload.get("pendingBackgroundTasks")) > 0;
                    let waiting_req = waiting_requests.contains(&tid);
                    let subagent_active = active_subagent_threads.contains(&tid);
                    let active_reason = if run_active {
                        Some(format!("run:{}", status_lower))
                    } else if waiting_req {
                        Some("pending_request".to_string())
                    } else if subagent_active {
                        Some("active_subagent".to_string())
                    } else if payload_waiting {
                        Some("waiting_input".to_string())
                    } else {
                        None
                    };
                    let Some(reason) = active_reason else {
                        continue;
                    };
                    let mut model = extract_thread_model(&payload);
                    if model.is_empty() {
                        model = normalize_model_name(
                            run.map(|r| r.model.as_str()).unwrap_or(""),
                        );
                    }
                    let provider = payload
                        .get("providerInstanceId")
                        .and_then(Value::as_str)
                        .or_else(|| payload.get("provider").and_then(Value::as_str))
                        .or_else(|| run.map(|r| r.provider.as_str()))
                        .unwrap_or("")
                        .to_string();
                    active.push(ActiveThreadInfo {
                        thread_id: tid,
                        title: if title.trim().is_empty() {
                            "".to_string()
                        } else {
                            title
                        },
                        model,
                        provider,
                        reason,
                    });
                }
            }
        }
    }
    active.sort_by(|a, b| a.thread_id.cmp(&b.thread_id));
    Ok((active, active_subagents, active_subagent_threads.len() as u64))
}

fn parse_quota_value(v: &Value) -> BTreeMap<String, ProviderQuota> {
    let mut out = BTreeMap::new();
    let Some(providers) = v.get("providers").and_then(Value::as_object) else {
        return out;
    };
    for (key, pv) in providers {
        let status = pv
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let mut windows = Vec::new();
        let mut min_remaining: Option<f64> = None;
        if let Some(arr) = pv.get("windows").and_then(Value::as_array) {
            for w in arr {
                let remaining = w.get("remainingPercent").and_then(Value::as_f64);
                let used = w.get("usedPercent").and_then(Value::as_f64);
                if let Some(r) = remaining {
                    min_remaining = Some(match min_remaining {
                        Some(cur) => cur.min(r),
                        None => r,
                    });
                }
                windows.push(WindowQuota {
                    id: w
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    label: w
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    remaining_percent: remaining,
                    used_percent: used,
                    reset_at: w.get("resetAt").cloned(),
                });
            }
        }
        out.insert(
            key.clone(),
            ProviderQuota {
                status,
                min_remaining_percent: min_remaining,
                windows,
            },
        );
    }
    out
}

fn load_quota(args: &Args) -> QuotaInfo {
    let mut info = QuotaInfo {
        available: false,
        source: "none".to_string(),
        snapshot_path: None,
        fetched_at: None,
        providers: BTreeMap::new(),
        warnings: Vec::new(),
    };
    let url = args
        .quota_url
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .or_else(|| nonempty_env("T3_QUOTA_URL"));
    if let Some(url) = url {
        info.source = "url".to_string();
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(5))
            .build();
        match agent.get(&url).set("User-Agent", "muse-ops").call() {
            Ok(resp) => match resp.into_json::<Value>() {
                Ok(v) => {
                    info.providers = parse_quota_value(&v);
                    info.fetched_at = v.get("fetchedAt").cloned();
                    info.available = !info.providers.is_empty();
                    if info.providers.is_empty() {
                        info.warnings
                            .push("quota payload has no providers".to_string());
                    }
                    return info;
                }
                Err(err) => info
                    .warnings
                    .push(format!("failed to parse quota response: {err}")),
            },
            Err(err) => info.warnings.push(format!("quota URL request failed: {err}")),
        }
    }
    let path = resolve_snapshot(args);
    info.snapshot_path = Some(path.to_string_lossy().into_owned());
    if !path.is_file() {
        info.source = "snapshot-missing".to_string();
        info.warnings
            .push(format!("quota snapshot not found: {}", path.display()));
        return info;
    }
    info.source = "snapshot".to_string();
    match fs::read_to_string(&path)
        .map_err(|e| e.to_string())
        .and_then(|text| serde_json::from_str::<Value>(&text).map_err(|e| e.to_string()))
    {
        Ok(v) => {
            info.providers = parse_quota_value(&v);
            info.fetched_at = v.get("fetchedAt").cloned();
            info.available = !info.providers.is_empty();
            if info.providers.is_empty() {
                info.warnings
                    .push("quota snapshot has no providers".to_string());
            }
        }
        Err(err) => info
            .warnings
            .push(format!("failed to read quota snapshot: {err}")),
    }
    info
}

fn find_gemini_quota(quota: &QuotaInfo) -> Option<(&String, &ProviderQuota)> {
    if let Some((k, v)) = quota.providers.get_key_value("gemini-web") {
        return Some((k, v));
    }
    quota
        .providers
        .iter()
        .find(|(k, _)| k.to_lowercase().contains("gemini"))
}

pub fn build_report(args: &Args) -> Result<CapacityReport, String> {
    let db_path = resolve_t3_db(args);
    let conn = open_db(&db_path)?;
    let (active, active_subagents, active_subagent_threads) = load_activity(&conn)?;
    let quota = load_quota(args);

    let active_threads = active.len() as u64;
    let active_gemini_threads = active
        .iter()
        .filter(|t| {
            t.model.to_lowercase().contains("gemini")
                || t.provider.to_lowercase().contains("gemini")
        })
        .count() as u64;

    let (gemini_min_remaining, gemini_status) = match find_gemini_quota(&quota) {
        Some((_, p)) => (p.min_remaining_percent, Some(p.status.clone())),
        None => (None, None),
    };

    let mut reasons: Vec<String> = Vec::new();
    let parallel_limit_hit = active_gemini_threads >= args.max_parallel;
    if parallel_limit_hit {
        reasons.push(format!(
            "parallel_limit: activeGeminiThreads={} >= maxParallel={}",
            active_gemini_threads, args.max_parallel
        ));
    }
    let quota_low = gemini_min_remaining
        .map(|r| r <= args.low_quota_percent)
        .unwrap_or(false);
    if quota_low {
        reasons.push(format!(
            "gemini_quota_low: minRemainingPercent={:.1} <= {}",
            gemini_min_remaining.unwrap_or(0.0),
            args.low_quota_percent
        ));
    }
    if let Some(status) = gemini_status.as_deref() {
        if !status.eq_ignore_ascii_case("ok") && status != "unknown" {
            reasons.push(format!("gemini_provider_status: {status}"));
        }
    }

    let allow_parallel = reasons.is_empty();
    let recommended = if allow_parallel {
        Recommendation {
            action: "proceed".to_string(),
            fallback_model: None,
            message: "並列実行の上限・クォータに余裕があります".to_string(),
        }
    } else if parallel_limit_hit && quota_low {
        Recommendation {
            action: "serialize_or_fallback".to_string(),
            fallback_model: Some(FALLBACK_MODEL.to_string()),
            message: "Gemini並列上限到達かつ残量低下。直列化するかDeepSeek系へフォールバックしてください"
                .to_string(),
        }
    } else if parallel_limit_hit {
        Recommendation {
            action: "serialize".to_string(),
            fallback_model: Some(FALLBACK_MODEL.to_string()),
            message: "Gemini並列上限に到達。実行完了を待って直列化するかDeepSeek系へフォールバックしてください"
                .to_string(),
        }
    } else {
        Recommendation {
            action: "fallback_deepseek".to_string(),
            fallback_model: Some(FALLBACK_MODEL.to_string()),
            message: "Geminiクォータ残量が低下。DeepSeek系へフォールバックするかリセットを待ってください"
                .to_string(),
        }
    };

    Ok(CapacityReport {
        generated_at: now_iso8601(),
        t3_db: db_path.to_string_lossy().into_owned(),
        active_threads,
        active_gemini_threads,
        active_subagents,
        active_subagent_threads,
        max_parallel: args.max_parallel,
        low_quota_percent: args.low_quota_percent,
        active_thread_details: active,
        quota,
        gemini_min_remaining_percent: gemini_min_remaining,
        allow_parallel,
        reasons,
        recommended,
    })
}

pub fn run(args: &Args) -> i32 {
    let report = match build_report(args) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
    } else {
        println!("=== Muse Ops capacity ===");
        println!(
            "activeThreads={} activeGeminiThreads={} activeSubagents={} maxParallel={}",
            report.active_threads,
            report.active_gemini_threads,
            report.active_subagents,
            report.max_parallel
        );
        println!(
            "quota: source={} available={} geminiMinRemaining={:?}",
            report.quota.source, report.quota.available, report.gemini_min_remaining_percent
        );
        println!("allowParallel={}", report.allow_parallel);
        for r in &report.reasons {
            println!("- reason: {r}");
        }
        println!(
            "recommended: {} (fallback={}) {}",
            report.recommended.action,
            report.recommended.fallback_model.as_deref().unwrap_or("-"),
            report.recommended.message
        );
        for w in &report.quota.warnings {
            eprintln!("warning: {w}");
        }
    }
    0
}
