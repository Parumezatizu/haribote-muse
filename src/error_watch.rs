use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Args as ClapArgs;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::util::{atomic_write_0600, expand_tilde, nonempty_env, now_iso8601, with_file_lock};

const DEFAULT_PATTERNS: [&str; 2] = ["503", "Service Unavailable"];
const DEFAULT_ACTIVE_PATTERNS: [&str; 5] = [
    "503",
    "Service Unavailable",
    "502",
    "429",
    "UND_ERR_SOCKET",
];
const MAX_MESSAGE_CHARS: usize = 600;

#[derive(ClapArgs, Debug, Default, Clone)]
pub struct Args {
    /// T3 Code thread ID to watch (repeatable; optional when --active is set)
    #[arg(long = "thread-id", action = clap::ArgAction::Append)]
    pub thread_id: Vec<String>,
    /// Automatically scan all active (running/waiting) threads in T3 SQLite
    #[arg(long)]
    pub active: bool,
    /// Record detected errors into events.jsonl (source=error-watch) and linked task log.jsonl
    #[arg(long)]
    pub to_inbox: bool,
    /// Path to events.jsonl when --to-inbox is set (overrides MUSE_OPS_EVENTS_FILE)
    #[arg(long)]
    pub events_file: Option<String>,
    /// Task store root when --to-inbox is set (overrides MUSE_OPS_TASKS_DIR)
    #[arg(long)]
    pub tasks_dir: Option<String>,
    /// Error message pattern to match, case-insensitive (repeatable; defaults: 503, "Service Unavailable", plus 502/429/UND_ERR_SOCKET with --active)
    #[arg(long = "pattern", action = clap::ArgAction::Append)]
    pub pattern: Vec<String>,
    /// Only inspect error items updated at or after this RFC3339 timestamp (default: last seen in state)
    #[arg(long)]
    pub since: Option<String>,
    /// Path to the watch state JSON file
    #[arg(long)]
    pub state_file: Option<String>,
    /// Run a single scan and exit (cron mode; single-scan is also the default)
    #[arg(long)]
    pub once: bool,
    /// Machine-readable JSON output
    #[arg(long)]
    pub json: bool,
    /// Path to T3 Code state sqlite (default ~/.t3/userdata/statev2.sqlite)
    #[arg(long)]
    pub t3_db: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
#[serde(rename_all = "camelCase")]
struct ThreadWatchState {
    #[serde(default)]
    last_key: String,
    #[serde(default)]
    last_seen_at: String,
    #[serde(default)]
    last_notified_at: String,
    #[serde(default)]
    last_kind: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct WatchState {
    #[serde(default = "default_state_version")]
    version: u32,
    #[serde(default)]
    entries: BTreeMap<String, ThreadWatchState>,
}

fn default_state_version() -> u32 {
    1
}

impl Default for WatchState {
    fn default() -> Self {
        Self {
            version: default_state_version(),
            entries: BTreeMap::new(),
        }
    }
}

#[derive(Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct Detection {
    thread_id: String,
    title: String,
    ordinal: i64,
    updated_at: String,
    kind: String,
    matched_patterns: Vec<String>,
    message: String,
    link: Option<String>,
}

struct Candidate {
    ordinal: i64,
    updated_at: String,
    message: String,
    matched_patterns: Vec<String>,
    title: Option<String>,
    link: Option<String>,
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn short_hash(input: &str, bytes: usize) -> String {
    let digest = Sha256::digest(input.as_bytes());
    hex::encode(&digest[..bytes])
}

#[allow(dead_code)]
fn resolve_patterns(cli: &[String]) -> Vec<String> {
    resolve_patterns_with_mode(cli, false)
}

fn resolve_patterns_with_mode(cli: &[String], active_mode: bool) -> Vec<String> {
    let defaults: &[&str] = if active_mode {
        &DEFAULT_ACTIVE_PATTERNS
    } else {
        &DEFAULT_PATTERNS
    };
    let source: Vec<String> = if cli.is_empty() {
        defaults.iter().map(|s| (*s).to_string()).collect()
    } else {
        cli.to_vec()
    };
    let mut out: Vec<String> = Vec::new();
    for raw in source {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.iter().any(|p| p.eq_ignore_ascii_case(trimmed)) {
            out.push(trimmed.to_string());
        }
    }
    if out.is_empty() {
        defaults.iter().map(|s| (*s).to_string()).collect()
    } else {
        out
    }
}

fn patterns_signature(patterns: &[String]) -> String {
    let mut normalized: Vec<String> = patterns
        .iter()
        .map(|p| p.trim().to_lowercase())
        .filter(|p| !p.is_empty())
        .collect();
    normalized.sort();
    normalized.dedup();
    short_hash(&normalized.join("\n"), 8)
}

fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        [name],
        |_| Ok(()),
    )
    .is_ok()
}

fn discover_active_thread_ids(conn: &Connection) -> Result<Vec<String>, String> {
    let mut active_set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    if !table_exists(conn, "orchestration_v2_projection_threads") {
        return Ok(Vec::new());
    }
    let mut latest_run_status: BTreeMap<String, String> = BTreeMap::new();
    if table_exists(conn, "orchestration_v2_projection_runs") {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT thread_id, status FROM orchestration_v2_projection_runs ORDER BY ordinal ASC, rowid ASC",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) {
                for (tid, st) in rows.flatten() {
                    latest_run_status.insert(tid, st);
                }
            }
        }
    }
    let mut waiting_requests: std::collections::HashSet<String> = std::collections::HashSet::new();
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
    let mut active_subagent_parents: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    if table_exists(conn, "orchestration_v2_projection_subagents") {
        let stmt_res = conn
            .prepare(
                "SELECT DISTINCT thread_id FROM orchestration_v2_projection_subagents
                 WHERE completed_at IS NULL
                   AND lower(status) NOT IN ('completed', 'failed', 'cancelled', 'canceled', 'interrupted', 'rolled_back', 'idle')",
            )
            .or_else(|_| {
                conn.prepare(
                    "SELECT DISTINCT thread_id FROM orchestration_v2_projection_subagents
                     WHERE lower(status) NOT IN ('completed', 'failed', 'cancelled', 'canceled', 'interrupted', 'rolled_back', 'idle')",
                )
            });
        if let Ok(mut stmt) = stmt_res {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for tid in rows.flatten() {
                    active_subagent_parents.insert(tid);
                }
            }
        }
    }

    let stmt_res = conn
        .prepare(
            "SELECT thread_id, archived_at, deleted_at, payload_json FROM orchestration_v2_projection_threads",
        )
        .or_else(|_| {
            conn.prepare("SELECT thread_id, NULL, NULL, payload_json FROM orchestration_v2_projection_threads")
        });
    if let Ok(mut stmt) = stmt_res {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        }) {
            for (tid, archived_at, deleted_at, payload_json) in rows.flatten() {
                if deleted_at.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
                    continue;
                }
                if archived_at.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
                    continue;
                }
                let settled = payload_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .and_then(|v| {
                        v.get("settledAt")
                            .and_then(Value::as_str)
                            .map(|s| !s.trim().is_empty())
                    })
                    .unwrap_or(false);
                if settled {
                    continue;
                }
                let run_active = latest_run_status
                    .get(&tid)
                    .map(|s| {
                        matches!(
                            s.trim().to_ascii_lowercase().as_str(),
                            "running" | "waiting" | "preparing" | "queued" | "starting"
                        )
                    })
                    .unwrap_or(false);
                if run_active
                    || waiting_requests.contains(&tid)
                    || active_subagent_parents.contains(&tid)
                {
                    active_set.insert(tid);
                }
            }
        }
    }
    Ok(active_set.into_iter().collect())
}

fn resolve_thread_ids(args: &Args, conn: &Connection) -> Result<Vec<String>, String> {
    let mut ids = Vec::new();
    for raw in &args.thread_id {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !ids.iter().any(|id: &String| id == trimmed) {
            ids.push(trimmed.to_string());
        }
    }
    if args.active {
        for tid in discover_active_thread_ids(conn)? {
            if !ids.iter().any(|id| id == &tid) {
                ids.push(tid);
            }
        }
        return Ok(ids);
    }
    if ids.is_empty() {
        return Err("at least one non-empty --thread-id (or --active) is required".to_string());
    }
    Ok(ids)
}

fn default_state_path(active_mode: bool, thread_ids: &[String], patterns_sig: &str) -> PathBuf {
    let xdg = nonempty_env("XDG_DATA_HOME")
        .map(|v| PathBuf::from(expand_tilde(&v)))
        .unwrap_or_else(|| home_dir().join(".local/share"));
    if active_mode {
        return xdg
            .join("muse-ops/error-watch")
            .join(format!("watch-active-{patterns_sig}.json"));
    }
    let mut ids = thread_ids.to_vec();
    ids.sort();
    ids.dedup();
    let thread_hash = short_hash(&ids.join("\n"), 6);
    xdg.join("muse-ops/error-watch")
        .join(format!("watch-{thread_hash}-{patterns_sig}.json"))
}

fn state_file_path(args: &Args, thread_ids: &[String], patterns_sig: &str) -> PathBuf {
    if let Some(v) = args.state_file.as_deref().filter(|s| !s.trim().is_empty()) {
        return expand_tilde(v);
    }
    if let Some(v) = nonempty_env("MUSE_OPS_ERROR_WATCH_STATE") {
        return expand_tilde(&v);
    }
    default_state_path(args.active, thread_ids, patterns_sig)
}

fn t3_db_path(args: &Args) -> PathBuf {
    if let Some(v) = args.t3_db.as_deref().filter(|s| !s.trim().is_empty()) {
        return expand_tilde(v);
    }
    if let Some(v) = nonempty_env("T3_DB_PATH") {
        return expand_tilde(&v);
    }
    home_dir().join(".t3/userdata/statev2.sqlite")
}

fn state_entry_key(thread_id: &str, patterns_sig: &str) -> String {
    format!("{thread_id}|{patterns_sig}")
}

fn load_state(path: &Path) -> Result<WatchState, String> {
    if !path.exists() {
        return Ok(WatchState::default());
    }
    let text = fs::read_to_string(path)
        .map_err(|e| format!("failed to read state {}: {e}", path.display()))?;
    if text.trim().is_empty() {
        return Ok(WatchState::default());
    }
    let mut state: WatchState = serde_json::from_str(&text)
        .map_err(|e| format!("invalid JSON in state {}: {e}", path.display()))?;
    if state.version == 0 {
        state.version = default_state_version();
    }
    Ok(state)
}

fn save_state_unlocked(path: &Path, state: &WatchState) -> Result<(), String> {
    let mut json = serde_json::to_string_pretty(state)
        .map_err(|e| format!("failed to serialize state: {e}"))?;
    json.push('\n');
    atomic_write_0600(path, json.as_bytes())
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

/// Parse an RFC3339 timestamp (with `Z` or `±HH:MM` offset, optional fractional seconds)
/// into Unix milliseconds.
pub fn parse_rfc3339_millis(input: &str) -> Option<i64> {
    let s = input.trim();
    let sep = s
        .find('T')
        .or_else(|| s.find('t'))
        .or_else(|| s.find(' '))?;
    let date = &s[..sep];
    let rest = &s[sep + 1..];
    let mut dp = date.split('-');
    let year: i64 = dp.next()?.parse().ok()?;
    let month: u32 = dp.next()?.parse().ok()?;
    let day: u32 = dp.next()?.parse().ok()?;
    if dp.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (time_part, offset_secs) = if let Some(stripped) = rest.strip_suffix('Z') {
        (stripped, 0i64)
    } else if let Some(stripped) = rest.strip_suffix('z') {
        (stripped, 0i64)
    } else {
        let sign_pos = rest.rfind(|c| c == '+' || c == '-')?;
        let (time_part, off) = rest.split_at(sign_pos);
        let sign = if off.starts_with('-') { -1i64 } else { 1i64 };
        let off = &off[1..];
        let (oh, om) = off.split_once(':')?;
        let oh: i64 = oh.parse().ok()?;
        let om: i64 = om.parse().ok()?;
        if !(0..=23).contains(&oh) || !(0..=59).contains(&om) {
            return None;
        }
        (time_part, sign * (oh * 3600 + om * 60))
    };
    let mut tp = time_part.split(':');
    let hour: i64 = tp.next()?.parse().ok()?;
    let minute: i64 = tp.next()?.parse().ok()?;
    let sec_raw = tp.next()?;
    if tp.next().is_some() || !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
        return None;
    }
    let (sec_str, frac_str) = match sec_raw.split_once('.') {
        Some((sec, frac)) => (sec, frac),
        None => (sec_raw, ""),
    };
    let second: i64 = sec_str.parse().ok()?;
    if !(0..=59).contains(&second) {
        return None;
    }
    let millis = if frac_str.is_empty() {
        0i64
    } else {
        let mut digits: String = frac_str.chars().take(3).collect();
        if !digits.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        while digits.len() < 3 {
            digits.push('0');
        }
        digits.parse().ok()?
    };
    let days = days_from_civil(year, month, day);
    let local_secs = days * 86_400 + hour * 3_600 + minute * 60 + second;
    Some((local_secs - offset_secs) * 1000 + millis)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp: i64 = if m > 2 {
        (m - 3) as i64
    } else {
        (m + 9) as i64
    };
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn extract_message_from_value(value: &Value) -> Option<String> {
    if let Some(obj) = value.as_object() {
        if let Some(failure) = obj.get("failure") {
            if let Some(msg) = extract_message_from_value(failure) {
                return Some(msg);
            }
        }
        for key in ["message", "error", "text", "detail", "reason", "summary"] {
            if let Some(field) = obj.get(key) {
                if let Some(s) = field
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(s.to_string());
                }
                if field.is_object() {
                    if let Some(msg) = extract_message_from_value(field) {
                        return Some(msg);
                    }
                }
            }
        }
        if let Some(title) = obj
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(title.to_string());
        }
        None
    } else {
        value
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }
}

fn extract_message(payload_json: &str) -> String {
    let raw = payload_json.trim();
    match serde_json::from_str::<Value>(raw) {
        Ok(value) => extract_message_from_value(&value).unwrap_or_else(|| raw.to_string()),
        Err(_) => raw.to_string(),
    }
}

fn normalize_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn matched_patterns(message: &str, patterns: &[String]) -> Vec<String> {
    let normalized_message = message.to_lowercase();
    let collapsed_message = normalize_whitespace(&normalized_message);
    patterns
        .iter()
        .filter(|pattern| {
            let p = pattern.trim().to_lowercase();
            if p.is_empty() {
                return false;
            }
            let collapsed_pattern = normalize_whitespace(&p);
            normalized_message.contains(&p) || collapsed_message.contains(&collapsed_pattern)
        })
        .cloned()
        .collect()
}

fn error_kind(matched: &[String]) -> String {
    for pattern in matched {
        let lower = pattern.to_lowercase();
        if lower.contains("503") || lower.contains("service unavailable") {
            return "HTTP 503".to_string();
        }
    }
    for pattern in matched {
        let lower = pattern.to_lowercase();
        if lower.contains("429") || lower.contains("rate limit") {
            return "HTTP 429".to_string();
        }
    }
    for pattern in matched {
        let lower = pattern.to_lowercase();
        if lower.contains("502") || lower.contains("bad gateway") {
            return "HTTP 502".to_string();
        }
    }
    for pattern in matched {
        let lower = pattern.to_lowercase();
        if lower.contains("und_err_socket") {
            return "UND_ERR_SOCKET".to_string();
        }
    }
    matched
        .first()
        .cloned()
        .unwrap_or_else(|| "error".to_string())
}

fn summarize_message(message: &str) -> String {
    let collapsed = normalize_whitespace(message);
    if collapsed.chars().count() <= MAX_MESSAGE_CHARS {
        collapsed
    } else {
        let mut out: String = collapsed.chars().take(MAX_MESSAGE_CHARS).collect();
        out.push('…');
        out
    }
}

fn link_from_thread_payload(payload: Option<&str>) -> Option<String> {
    let value: Value = serde_json::from_str(payload?).ok()?;
    for key in ["link", "url"] {
        if let Some(link) = value
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(link.to_string());
        }
    }
    None
}

fn timestamp_before_threshold(updated_at: &str, threshold_ms: Option<i64>) -> bool {
    let Some(threshold) = threshold_ms else {
        return false;
    };
    match parse_rfc3339_millis(updated_at) {
        Some(ms) => ms < threshold,
        // If the row timestamp is unparseable, include it rather than silently dropping it.
        None => false,
    }
}

fn find_latest_match(
    conn: &Connection,
    thread_id: &str,
    patterns: &[String],
    threshold_ms: Option<i64>,
) -> Result<Option<Candidate>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT ti.ordinal, ti.updated_at, ti.payload_json, t.title, t.payload_json \
             FROM orchestration_v2_projection_turn_items ti \
             LEFT JOIN orchestration_v2_projection_threads t ON t.thread_id = ti.thread_id \
             WHERE ti.thread_id = ?1 AND ti.type IN ('error', 'terminal_failure') \
             ORDER BY ti.updated_at DESC, ti.ordinal DESC",
        )
        .map_err(|e| format!("failed to query T3 state DB: {e}"))?;
    let rows = stmt
        .query_map([thread_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .map_err(|e| format!("failed to query T3 state DB: {e}"))?;
    for row in rows {
        let (ordinal, updated_at, payload_json, title, thread_payload) =
            row.map_err(|e| format!("failed to read turn item row: {e}"))?;
        if timestamp_before_threshold(&updated_at, threshold_ms) {
            continue;
        }
        let message = extract_message(&payload_json);
        let matched = matched_patterns(&message, patterns);
        if matched.is_empty() {
            continue;
        }
        return Ok(Some(Candidate {
            ordinal,
            updated_at,
            message: summarize_message(&message),
            matched_patterns: matched,
            title,
            link: link_from_thread_payload(thread_payload.as_deref()),
        }));
    }
    Ok(None)
}

fn render_human(detection: &Detection) -> String {
    let mut out = format!(
        "⚠️ T3 Code エラー検知（自動通知・未検証）: {}\n",
        detection.kind
    );
    out.push_str(&format!(
        "スレッド: {} ({})\n",
        detection.title, detection.thread_id
    ));
    out.push_str(&format!("時刻: {}\n", detection.updated_at));
    out.push_str(&format!("概要: {}\n", detection.message));
    if let Some(link) = detection.link.as_deref().filter(|s| !s.is_empty()) {
        out.push_str(&format!("URL: {link}\n"));
    }
    out
}

fn record_detections_to_inbox(args: &Args, detections: &[Detection]) {
    if !args.to_inbox || detections.is_empty() {
        return;
    }
    let events_path = crate::events::resolve_events_path(args.events_file.as_deref());
    let tasks_dir = crate::task_store::resolve_tasks_dir(args.tasks_dir.as_deref());
    for d in detections {
        let summary = format!("{}: {}", d.kind, d.message);
        let event = crate::events::CompletionEvent::new_record(
            &d.thread_id,
            &d.title,
            "provider_error",
            d.link.as_deref().unwrap_or(""),
            "",
            "",
            "",
            false,
            Some(summary),
            Some(d.updated_at.clone()),
            None,
            "error-watch",
        );
        match crate::events::upsert_event(&events_path, event) {
            Ok(saved_event) => {
                if let Err(err) =
                    crate::task_store::record_completion_event(&tasks_dir, &saved_event)
                {
                    eprintln!("warning: failed to update linked task for {}: {err}", d.thread_id);
                }
            }
            Err(err) => {
                eprintln!("warning: failed to record error-watch event: {err}");
            }
        }
    }
}

fn scan_once(args: &Args) -> Result<Vec<Detection>, String> {
    let patterns = resolve_patterns_with_mode(&args.pattern, args.active);
    let pattern_sig = patterns_signature(&patterns);

    let since_ms = match args.since.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(raw) => Some(
            parse_rfc3339_millis(raw)
                .ok_or_else(|| format!("invalid --since timestamp (expected RFC3339): {raw}"))?,
        ),
        None => None,
    };

    let db_path = t3_db_path(args);
    let conn = open_db(&db_path)?;
    let thread_ids = resolve_thread_ids(args, &conn)?;
    if thread_ids.is_empty() {
        return Ok(Vec::new());
    }
    let state_path = state_file_path(args, &thread_ids, &pattern_sig);

    let mut detections = Vec::new();
    let now = now_iso8601();
    if state_path.exists() {
        with_file_lock(&state_path, || {
            let mut state = load_state(&state_path)?;
            let mut changed = false;
            for thread_id in &thread_ids {
                let entry_key = state_entry_key(thread_id, &pattern_sig);
                let entry = state.entries.get(&entry_key).cloned().unwrap_or_default();
                let threshold_ms = if let Some(ms) = since_ms {
                    Some(ms)
                } else {
                    parse_rfc3339_millis(&entry.last_seen_at)
                };
                let Some(candidate) = find_latest_match(&conn, thread_id, &patterns, threshold_ms)?
                else {
                    continue;
                };
                let key = format!("{}|{}", candidate.ordinal, candidate.updated_at);
                if entry.last_key == key {
                    continue;
                }
                let kind = error_kind(&candidate.matched_patterns);
                let detection = Detection {
                    thread_id: thread_id.clone(),
                    title: candidate
                        .title
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or_else(|| thread_id.clone()),
                    ordinal: candidate.ordinal,
                    updated_at: candidate.updated_at.clone(),
                    kind: kind.clone(),
                    matched_patterns: candidate.matched_patterns,
                    message: candidate.message,
                    link: candidate.link,
                };
                state.entries.insert(
                    entry_key,
                    ThreadWatchState {
                        last_key: key,
                        last_seen_at: candidate.updated_at,
                        last_notified_at: now.clone(),
                        last_kind: kind,
                    },
                );
                changed = true;
                detections.push(detection);
            }
            if changed {
                save_state_unlocked(&state_path, &state)?;
            }
            Ok(())
        })?;
    } else {
        // Check DB first before creating state dir/lock so silent non-matching scans
        // do not create empty state files or directories (preserving existing test expectations).
        let mut pending_candidates: Vec<(String, String, Candidate)> = Vec::new();
        for thread_id in &thread_ids {
            let entry_key = state_entry_key(thread_id, &pattern_sig);
            if let Some(candidate) = find_latest_match(&conn, thread_id, &patterns, since_ms)? {
                pending_candidates.push((thread_id.clone(), entry_key, candidate));
            }
        }
        if !pending_candidates.is_empty() {
            with_file_lock(&state_path, || {
                let mut state = load_state(&state_path)?;
                let mut changed = false;
                for (thread_id, entry_key, candidate) in pending_candidates {
                    let entry = state.entries.get(&entry_key).cloned().unwrap_or_default();
                    let key = format!("{}|{}", candidate.ordinal, candidate.updated_at);
                    if entry.last_key == key {
                        continue;
                    }
                    let kind = error_kind(&candidate.matched_patterns);
                    let detection = Detection {
                        thread_id: thread_id.clone(),
                        title: candidate
                            .title
                            .filter(|t| !t.trim().is_empty())
                            .unwrap_or_else(|| thread_id),
                        ordinal: candidate.ordinal,
                        updated_at: candidate.updated_at.clone(),
                        kind: kind.clone(),
                        matched_patterns: candidate.matched_patterns,
                        message: candidate.message,
                        link: candidate.link,
                    };
                    state.entries.insert(
                        entry_key,
                        ThreadWatchState {
                            last_key: key,
                            last_seen_at: candidate.updated_at,
                            last_notified_at: now.clone(),
                            last_kind: kind,
                        },
                    );
                    changed = true;
                    detections.push(detection);
                }
                if changed {
                    save_state_unlocked(&state_path, &state)?;
                }
                Ok(())
            })?;
        }
    }
    record_detections_to_inbox(args, &detections);
    Ok(detections)
}

/// Entry point for `muse-ops error-watch`.
pub fn run(args: &Args) -> i32 {
    // `--once` is accepted explicitly for cron wrappers; a single scan is always used.
    let _ = args.once;
    match scan_once(args) {
        Ok(detections) => {
            if detections.is_empty() {
                return 0;
            }
            if args.json {
                let payload = serde_json::json!({ "detections": detections });
                match serde_json::to_string_pretty(&payload) {
                    Ok(s) => {
                        println!("{s}");
                        0
                    }
                    Err(err) => {
                        eprintln!("error: failed to serialize detections: {err}");
                        1
                    }
                }
            } else {
                let output: String = detections
                    .iter()
                    .map(render_human)
                    .collect::<Vec<_>>()
                    .join("\n");
                print!("{output}");
                0
            }
        }
        Err(err) => {
            eprintln!("error: {err}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rfc3339_into_millis_with_fraction_and_offsets() {
        assert_eq!(parse_rfc3339_millis("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_millis("1970-01-01T00:00:00.123Z"),
            Some(123)
        );
        assert_eq!(
            parse_rfc3339_millis("1970-01-01T00:00:00.123456Z"),
            Some(123)
        );
        assert_eq!(
            parse_rfc3339_millis("1970-01-02T00:00:00+09:00"),
            Some((86_400 - 9 * 3600) * 1000)
        );
        assert_eq!(
            parse_rfc3339_millis("2024-01-01T00:00:00.050Z"),
            Some(1_704_067_200_050)
        );
        assert!(parse_rfc3339_millis("not a timestamp").is_none());
    }

    #[test]
    fn extracts_failure_message_with_fallbacks() {
        let payload = r#"{"failure":{"class":"provider_error","message":"HTTP 503 Service Unavailable"},"title":"Provider recovered"}"#;
        assert_eq!(
            extract_message(payload),
            "HTTP 503 Service Unavailable"
        );
        assert_eq!(
            extract_message(r#"{"error":{"message":"boom"}}"#),
            "boom"
        );
        assert_eq!(extract_message(r#"{"message":"plain"}"#), "plain");
        assert_eq!(extract_message("raw non-json 503"), "raw non-json 503");
    }

    #[test]
    fn pattern_matching_is_case_insensitive_and_whitespace_tolerant() {
        let patterns = resolve_patterns(&[]);
        assert_eq!(patterns, vec!["503", "Service Unavailable"]);
        assert_eq!(
            matched_patterns("http 503 service\nunavailable", &patterns),
            vec!["503", "Service Unavailable"]
        );
        let custom = resolve_patterns(&["502".to_string()]);
        assert_eq!(matched_patterns("HTTP 502 Bad Gateway", &custom), vec!["502"]);
        assert!(matched_patterns("HTTP 500", &patterns).is_empty());
        assert_eq!(
            error_kind(&matched_patterns("service unavailable", &patterns)),
            "HTTP 503"
        );
        assert_eq!(
            error_kind(&matched_patterns("HTTP 502 Bad Gateway", &custom)),
            "HTTP 502"
        );
    }

    #[test]
    fn truncates_long_messages() {
        let long = "あ".repeat(MAX_MESSAGE_CHARS + 10);
        let out = summarize_message(&long);
        assert_eq!(out.chars().count(), MAX_MESSAGE_CHARS + 1);
        assert!(out.ends_with('…'));
        assert_eq!(summarize_message("a\n  b"), "a b");
    }

    #[test]
    fn patterns_signature_is_order_insensitive() {
        let a = patterns_signature(&["503".into(), "Service Unavailable".into()]);
        let b = patterns_signature(&["service unavailable".into(), "503".into()]);
        assert_eq!(a, b);
        let c = patterns_signature(&["502".into()]);
        assert_ne!(a, c);
    }
}
