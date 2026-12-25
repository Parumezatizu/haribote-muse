use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::Args as ClapArgs;
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::Value;

use crate::events;
use crate::task_store;
use crate::todo::parse_rfc3339_epoch;
use crate::util::{expand_tilde, nonempty_env, now_iso8601};

#[derive(ClapArgs, Debug, Clone)]
pub struct Args {
    /// Window size in days (default: 7)
    #[arg(long, default_value_t = 7)]
    pub days: u64,
    /// Machine-readable JSON output
    #[arg(long)]
    pub json: bool,
    /// Path to events.jsonl (overrides MUSE_OPS_EVENTS_FILE)
    #[arg(long)]
    pub events_file: Option<String>,
    /// Task store root (default ~/.local/share/muse-ops/tasks; overrides MUSE_OPS_TASKS_DIR)
    #[arg(long)]
    pub tasks_dir: Option<String>,
    /// Path to T3 Code state sqlite (default ~/.t3/userdata/statev2.sqlite; overrides T3_DB_PATH)
    #[arg(long)]
    pub t3_db: Option<String>,
    /// Override current timestamp (RFC3339; primarily for deterministic tests)
    #[arg(long)]
    pub now: Option<String>,
}

#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct EventStats {
    pub path: String,
    pub total: u64,
    pub verified: u64,
    pub dismissed: u64,
    pub unprocessed: u64,
    pub verified_rate_pct: f64,
    pub dismiss_rate_pct: f64,
    pub needs_approval: u64,
    pub provider_error: u64,
    pub by_status: BTreeMap<String, u64>,
    pub avg_time_to_verify_seconds: Option<f64>,
    pub oldest_unprocessed_age_seconds: Option<i64>,
}

#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct TaskStats {
    pub tasks_dir: String,
    pub available: bool,
    pub total: u64,
    pub by_status: BTreeMap<String, u64>,
    pub blocked: u64,
    pub stale: u64,
    pub archive_candidates: u64,
    pub acceptance_total: u64,
    pub acceptance_passed: u64,
    pub acceptance_pass_rate_pct: f64,
    pub artifacts_total: u64,
}

#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct ModelStats {
    pub total_runs: u64,
    pub completed: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub other: u64,
    pub completion_rate_pct: f64,
    pub error_503_429: u64,
    pub error_503_429_rate_pct: f64,
    pub avg_duration_seconds: Option<f64>,
}

#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct T3Stats {
    pub db_path: String,
    pub available: bool,
    pub warnings: Vec<String>,
    pub total_runs: u64,
    pub completed: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub overall_completion_rate_pct: f64,
    pub error_503_429: u64,
    pub overall_503429_rate_pct: f64,
    pub avg_duration_seconds: Option<f64>,
    pub models: BTreeMap<String, ModelStats>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct StatsReport {
    pub generated_at: String,
    pub days: u64,
    pub now: String,
    pub window_start: String,
    pub events: EventStats,
    pub tasks: TaskStats,
    pub t3: T3Stats,
}

#[derive(Default)]
struct ModelAcc {
    total: u64,
    completed: u64,
    failed: u64,
    cancelled: u64,
    other: u64,
    errors: u64,
    duration_sum: f64,
    duration_count: u64,
}

impl ModelAcc {
    fn add_run(&mut self, status: &str, is_error: bool, duration: Option<f64>) {
        self.total += 1;
        match status {
            "completed" => self.completed += 1,
            "failed" => self.failed += 1,
            "cancelled" => self.cancelled += 1,
            _ => self.other += 1,
        }
        if is_error {
            self.errors += 1;
        }
        if let Some(d) = duration {
            self.duration_sum += d;
            self.duration_count += 1;
        }
    }

    fn finish(self) -> ModelStats {
        let pct = |n: u64| -> f64 {
            if self.total == 0 {
                0.0
            } else {
                round2(n as f64 * 100.0 / self.total as f64)
            }
        };
        ModelStats {
            total_runs: self.total,
            completed: self.completed,
            failed: self.failed,
            cancelled: self.cancelled,
            other: self.other,
            completion_rate_pct: pct(self.completed),
            error_503_429: self.errors,
            error_503_429_rate_pct: pct(self.errors),
            avg_duration_seconds: if self.duration_count == 0 {
                None
            } else {
                Some(round2(self.duration_sum / self.duration_count as f64))
            },
        }
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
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

fn format_epoch_rfc3339(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    if m <= 2 {
        y += 1;
    }
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        rem / 3_600,
        (rem % 3_600) / 60,
        rem % 60
    )
}

fn in_window(ts: Option<&str>, cutoff: i64) -> bool {
    match ts.and_then(parse_rfc3339_epoch) {
        Some(epoch) => epoch >= cutoff,
        None => true,
    }
}

fn aggregate_events(path: &std::path::Path, cutoff: i64, now: i64) -> EventStats {
    let mut stats = EventStats {
        path: path.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let evs = match events::load_events(path) {
        Ok(e) => e,
        Err(err) => {
            stats.by_status.insert(format!("error:{err}"), 1);
            return stats;
        }
    };
    let mut verify_durations: Vec<f64> = Vec::new();
    let mut oldest_unprocessed: Option<i64> = None;
    for ev in evs {
        let ts = if !ev.completed_at.trim().is_empty() {
            Some(ev.completed_at.as_str())
        } else {
            Some(ev.updated_at.as_str())
        };
        if !in_window(ts, cutoff) {
            continue;
        }
        stats.total += 1;
        match ev.state.as_str() {
            "verified" => stats.verified += 1,
            "dismissed" => stats.dismissed += 1,
            _ => stats.unprocessed += 1,
        }
        *stats.by_status.entry(ev.status.clone()).or_insert(0) += 1;
        if ev.status == "needs_approval" {
            stats.needs_approval += 1;
        }
        if ev.status == "provider_error" || ev.source == "error-watch" {
            stats.provider_error += 1;
        }
        if ev.state == "verified" {
            if let (Some(start), Some(end)) = (
                parse_rfc3339_epoch(&ev.completed_at),
                parse_rfc3339_epoch(ev.verified_at.as_deref().unwrap_or(&ev.updated_at)),
            ) {
                if end >= start {
                    verify_durations.push((end - start) as f64);
                }
            }
        }
        if ev.state == "unprocessed" {
            if let Some(start) = parse_rfc3339_epoch(ts.unwrap_or("")) {
                let age = (now - start).max(0);
                oldest_unprocessed = Some(match oldest_unprocessed {
                    Some(cur) => cur.max(age),
                    None => age,
                });
            }
        }
    }
    if stats.total > 0 {
        stats.verified_rate_pct = round2(stats.verified as f64 * 100.0 / stats.total as f64);
        stats.dismiss_rate_pct = round2(stats.dismissed as f64 * 100.0 / stats.total as f64);
    }
    if !verify_durations.is_empty() {
        let sum: f64 = verify_durations.iter().sum();
        stats.avg_time_to_verify_seconds = Some(round2(sum / verify_durations.len() as f64));
    }
    stats.oldest_unprocessed_age_seconds = oldest_unprocessed;
    stats
}

fn aggregate_tasks(tasks_dir: &std::path::Path, now: i64) -> TaskStats {
    let mut stats = TaskStats {
        tasks_dir: tasks_dir.to_string_lossy().into_owned(),
        ..Default::default()
    };
    if !tasks_dir.exists() {
        return stats;
    }
    let tasks = match task_store::load_all(tasks_dir) {
        Ok(t) => t,
        Err(_) => return stats,
    };
    stats.available = true;
    for task in tasks {
        stats.total += 1;
        *stats.by_status.entry(task.status.clone()).or_insert(0) += 1;
        if task.status == "blocked" {
            stats.blocked += 1;
        }
        let computed = task_store::compute(&task, now, None);
        if computed.stale {
            stats.stale += 1;
        }
        if computed.archive_candidate {
            stats.archive_candidates += 1;
        }
        stats.acceptance_total += task.acceptance.len() as u64;
        stats.acceptance_passed += task
            .acceptance
            .iter()
            .filter(|a| a.status == "pass")
            .count() as u64;
        stats.artifacts_total += task_store::load_artifacts(tasks_dir, &task.id)
            .map(|a| a.len() as u64)
            .unwrap_or(0);
    }
    if stats.acceptance_total > 0 {
        stats.acceptance_pass_rate_pct =
            round2(stats.acceptance_passed as f64 * 100.0 / stats.acceptance_total as f64);
    }
    stats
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

fn payload_has_503_429(payload: &str) -> bool {
    let lower = payload.to_lowercase();
    lower.contains("503")
        || lower.contains("service unavailable")
        || lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("too many requests")
}

fn status_class(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "completed" | "complete" | "succeeded" | "success" => "completed",
        "failed" | "error" => "failed",
        "cancelled" | "canceled" | "interrupted" | "rolled_back" => "cancelled",
        _ => "other",
    }
}

fn aggregate_t3(db_path: &std::path::Path, cutoff: i64) -> T3Stats {
    let mut stats = T3Stats {
        db_path: db_path.to_string_lossy().into_owned(),
        ..Default::default()
    };
    if !db_path.is_file() {
        stats
            .warnings
            .push(format!("T3 state DB not found: {}", db_path.display()));
        return stats;
    }
    let conn = match Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(c) => c,
        Err(err) => {
            stats
                .warnings
                .push(format!("failed to open T3 state DB: {err}"));
            return stats;
        }
    };
    let _ = conn.busy_timeout(Duration::from_secs(5));
    stats.available = true;

    let mut error_run_ids: HashSet<String> = HashSet::new();
    let mut error_threads: HashSet<String> = HashSet::new();
    if table_exists(&conn, "orchestration_v2_projection_turn_items") {
        let has_updated = conn
            .prepare("PRAGMA table_info(orchestration_v2_projection_turn_items)")
            .and_then(|mut s| {
                s.query_map([], |r| r.get::<_, String>(1))
                    .map(|rows| rows.flatten().any(|c| c == "updated_at"))
            })
            .unwrap_or(false);
        let sql = if has_updated {
            "SELECT thread_id, run_id, payload_json, updated_at
             FROM orchestration_v2_projection_turn_items
             WHERE type IN ('error', 'terminal_failure')"
        } else {
            "SELECT thread_id, run_id, payload_json, NULL
             FROM orchestration_v2_projection_turn_items
             WHERE type IN ('error', 'terminal_failure')"
        };
        if let Ok(mut stmt) = conn.prepare(sql) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            }) {
                for (tid, run_id, payload, updated_at) in rows.flatten() {
                    if !in_window(updated_at.as_deref(), cutoff) {
                        continue;
                    }
                    if !payload_has_503_429(&payload) {
                        continue;
                    }
                    match run_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        Some(rid) => {
                            error_run_ids.insert(rid.to_string());
                        }
                        None => {
                            error_threads.insert(tid);
                        }
                    }
                }
            }
        }
    }

    if !table_exists(&conn, "orchestration_v2_projection_runs") {
        stats
            .warnings
            .push("orchestration_v2_projection_runs table not found".to_string());
        return stats;
    }
    let has_provider = conn
        .prepare("PRAGMA table_info(orchestration_v2_projection_runs)")
        .and_then(|mut s| {
            s.query_map([], |r| r.get::<_, String>(1))
                .map(|rows| rows.flatten().any(|c| c == "provider"))
        })
        .unwrap_or(false);
    let sql = if has_provider {
        "SELECT thread_id, COALESCE(run_id, ''), status, COALESCE(requested_at, ''), COALESCE(completed_at, ''), COALESCE(payload_json, ''), COALESCE(provider, '')
         FROM orchestration_v2_projection_runs
         ORDER BY ordinal ASC, rowid ASC"
            .to_string()
    } else {
        "SELECT thread_id, COALESCE(run_id, ''), status, COALESCE(requested_at, ''), COALESCE(completed_at, ''), COALESCE(payload_json, ''), ''
         FROM orchestration_v2_projection_runs
         ORDER BY ordinal ASC, rowid ASC"
            .to_string()
    };
    let mut runs = Vec::new();
    match conn.prepare(&sql) {
        Ok(mut stmt) => match stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        }) {
            Ok(rows) => {
                for row in rows.flatten() {
                    runs.push(row);
                }
            }
            Err(err) => stats
                .warnings
                .push(format!("failed to read runs: {err}")),
        },
        Err(err) => stats
            .warnings
            .push(format!("failed to query runs: {err}")),
    }

    let mut models: BTreeMap<String, ModelAcc> = BTreeMap::new();
    let mut overall = ModelAcc::default();
    for (thread_id, run_id, status, requested_at, completed_at, payload, provider) in runs {
        let ts_for_window = if !requested_at.trim().is_empty() {
            Some(requested_at.as_str())
        } else if !completed_at.trim().is_empty() {
            Some(completed_at.as_str())
        } else {
            None
        };
        if !in_window(ts_for_window, cutoff) {
            continue;
        }
        let mut model = extract_run_model(&payload);
        if model.is_empty() {
            let p = normalize_model_name(&provider);
            model = if p.is_empty() { "unknown".to_string() } else { p };
        }
        let cls = status_class(&status);
        let is_error = error_run_ids.contains(&run_id) || error_threads.contains(&thread_id);
        let duration = match (
            parse_rfc3339_epoch(&requested_at),
            parse_rfc3339_epoch(&completed_at),
        ) {
            (Some(a), Some(b)) if b >= a => Some((b - a) as f64),
            _ => None,
        };
        models
            .entry(model)
            .or_default()
            .add_run(cls, is_error, duration);
        overall.add_run(cls, is_error, duration);
    }

    let overall_done = overall.finish();
    stats.total_runs = overall_done.total_runs;
    stats.completed = overall_done.completed;
    stats.failed = overall_done.failed;
    stats.cancelled = overall_done.cancelled;
    stats.overall_completion_rate_pct = overall_done.completion_rate_pct;
    stats.error_503_429 = overall_done.error_503_429;
    stats.overall_503429_rate_pct = overall_done.error_503_429_rate_pct;
    stats.avg_duration_seconds = overall_done.avg_duration_seconds;
    stats.models = models
        .into_iter()
        .map(|(k, v)| (k, v.finish()))
        .collect();
    stats
}

pub fn build_report(args: &Args) -> Result<StatsReport, String> {
    let now = match args.now.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(raw) => parse_rfc3339_epoch(raw)
            .ok_or_else(|| format!("invalid --now timestamp (expected RFC3339): {raw}"))?,
        None => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
    };
    let days = args.days as i64;
    let cutoff = now.saturating_sub(days.saturating_mul(86_400));
    let events_path = events::resolve_events_path(args.events_file.as_deref());
    let tasks_dir = task_store::resolve_tasks_dir(args.tasks_dir.as_deref());
    let db_path = resolve_t3_db(args);

    Ok(StatsReport {
        generated_at: now_iso8601(),
        days: args.days,
        now: format_epoch_rfc3339(now),
        window_start: format_epoch_rfc3339(cutoff),
        events: aggregate_events(&events_path, cutoff, now),
        tasks: aggregate_tasks(&tasks_dir, now),
        t3: aggregate_t3(&db_path, cutoff),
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
        println!("=== Muse Ops stats (last {} days) ===", report.days);
        println!("window: {} .. {}", report.window_start, report.now);
        println!(
            "events: total={} verified={} dismissed={} unprocessed={} dismissRate={:.2}%",
            report.events.total,
            report.events.verified,
            report.events.dismissed,
            report.events.unprocessed,
            report.events.dismiss_rate_pct
        );
        if let Some(avg) = report.events.avg_time_to_verify_seconds {
            println!("events avgTimeToVerify={avg:.1}s");
        }
        if let Some(age) = report.events.oldest_unprocessed_age_seconds {
            println!("events oldestUnprocessedAge={age}s");
        }
        println!(
            "tasks: total={} blocked={} stale={} acceptance={}/{}",
            report.tasks.total,
            report.tasks.blocked,
            report.tasks.stale,
            report.tasks.acceptance_passed,
            report.tasks.acceptance_total
        );
        println!(
            "t3: runs={} completionRate={:.2}% error503_429Rate={:.2}%",
            report.t3.total_runs,
            report.t3.overall_completion_rate_pct,
            report.t3.overall_503429_rate_pct
        );
        for (model, ms) in &report.t3.models {
            println!(
                "  - {model}: runs={} completion={:.2}% error503_429={:.2}% avgDuration={:?}",
                ms.total_runs,
                ms.completion_rate_pct,
                ms.error_503_429_rate_pct,
                ms.avg_duration_seconds
            );
        }
        for w in &report.t3.warnings {
            eprintln!("warning: {w}");
        }
    }
    0
}
