use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::Args as ClapArgs;
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::Value;

use crate::events;
use crate::thread_watch::resolve_bin;
use crate::thread_watch_ensure::auto_script_name;
use crate::todo::parse_rfc3339_epoch;
use crate::util::{expand_tilde, hermes_home, json_count, json_truthy, nonempty_env, now_iso8601, run_command_timeout};

const DEFAULT_OLDER_THAN_DAYS: u64 = 7;

#[derive(ClapArgs, Debug, Default, Clone)]
pub struct Args {
    /// Remove paused watcher artifacts older than this many days (default: 7)
    #[arg(long, default_value_t = DEFAULT_OLDER_THAN_DAYS)]
    pub older_than_days: u64,
    /// Preview planned removals without modifying cron jobs, scripts or markers
    #[arg(long)]
    pub dry_run: bool,
    /// Machine-readable JSON output
    #[arg(long)]
    pub json: bool,
    /// Hermes home directory (default ~/.hermes; overrides HERMES_HOME)
    #[arg(long)]
    pub hermes_home: Option<String>,
    /// Path or command name for the Hermes CLI (overrides HERMES_BIN)
    #[arg(long)]
    pub hermes_bin: Option<String>,
    /// Directory for completion/wait marker files (default $HERMES_HOME/cache; overrides STATE_DIR)
    #[arg(long)]
    pub state_dir: Option<String>,
    /// Path to events.jsonl for unprocessed-event protection (overrides MUSE_OPS_EVENTS_FILE)
    #[arg(long)]
    pub events_file: Option<String>,
    /// Path to T3 Code state sqlite for active-thread protection (overrides T3_DB_PATH)
    #[arg(long)]
    pub t3_db: Option<String>,
    /// Override current RFC3339 timestamp (primarily for deterministic testing)
    #[arg(long)]
    pub now: Option<String>,
}

#[derive(Debug, Clone)]
struct CronJobRow {
    id: String,
    name: String,
    script: String,
    enabled: bool,
    state: String,
    paused_at: Option<String>,
    last_run_at: Option<String>,
    created_at: Option<String>,
}

#[derive(Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ProtectedSkip {
    pub kind: String,
    pub target: String,
    pub thread_id: Option<String>,
    pub reason: String,
}

#[derive(Serialize, Debug, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct GcReport {
    pub generated_at: String,
    pub dry_run: bool,
    pub older_than_days: u64,
    pub hermes_home: String,
    pub state_dir: String,
    pub removed_cron_jobs: Vec<String>,
    pub removed_scripts: Vec<String>,
    pub removed_markers: Vec<String>,
    pub skipped_recent: Vec<String>,
    pub skipped_protected: Vec<ProtectedSkip>,
    pub errors: Vec<String>,
}

fn now_epoch(override_now: Option<&str>) -> Result<i64, String> {
    if let Some(raw) = override_now.filter(|s| !s.trim().is_empty()) {
        return parse_rfc3339_epoch(raw)
            .ok_or_else(|| format!("invalid --now timestamp (expected RFC3339): {raw}"));
    }
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0))
}

fn file_mtime_epoch(path: &Path) -> Option<i64> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
}

fn read_cron_jobs(jobs_path: &Path) -> Vec<CronJobRow> {
    let Ok(text) = fs::read_to_string(jobs_path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(jobs) = val.get("jobs").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for job in jobs {
        let Some(id) = job.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let name = job
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let script = job
            .get("script")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let enabled = job
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let state = job
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let get_ts = |key: &str| -> Option<String> {
            job.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        out.push(CronJobRow {
            id: id.to_string(),
            name,
            script,
            enabled,
            state,
            paused_at: get_ts("paused_at"),
            last_run_at: get_ts("last_run_at"),
            created_at: get_ts("created_at"),
        });
    }
    out
}

fn extract_thread_id_from_script(script_path: &Path) -> Option<String> {
    let text = fs::read_to_string(script_path).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed
            .strip_prefix("export THREAD_ID=")
            .or_else(|| trimmed.strip_prefix("THREAD_ID="))
        else {
            continue;
        };
        let rest = rest.trim();
        if rest.len() >= 2 && rest.starts_with('\'') && rest.ends_with('\'') {
            let unescaped = rest[1..rest.len() - 1].replace("'\\''", "'");
            if !unescaped.is_empty() {
                return Some(unescaped);
            }
        } else if rest.len() >= 2 && rest.starts_with('"') && rest.ends_with('"') {
            let val = &rest[1..rest.len() - 1];
            if !val.is_empty() {
                return Some(val.to_string());
            }
        } else {
            let tok = rest.split_whitespace().next().unwrap_or("");
            if !tok.is_empty() {
                return Some(tok.to_string());
            }
        }
    }
    None
}

fn is_auto_watcher_script(name: &str) -> bool {
    name.starts_with("t3_watch_auto_") && name.ends_with(".sh")
}

fn is_watcher_job(job: &CronJobRow) -> bool {
    job.name.starts_with("t3-watch-") || is_auto_watcher_script(&job.script)
}

fn load_active_t3_threads(db_path: &Path) -> HashSet<String> {
    let mut active = HashSet::new();
    if !db_path.is_file() {
        return active;
    }
    let Ok(conn) = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return active;
    };
    let _ = conn.busy_timeout(Duration::from_secs(3));

    let has_table = |name: &str| -> bool {
        conn.query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
            [name],
            |_| Ok(()),
        )
        .is_ok()
    };

    if has_table("orchestration_v2_projection_runs") {
        let mut latest_run_status: HashMap<String, String> = HashMap::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT thread_id, status FROM orchestration_v2_projection_runs
             ORDER BY ordinal ASC, requested_at ASC, rowid ASC",
        ) {
            if let Ok(rows) =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            {
                for (tid, status) in rows.flatten() {
                    latest_run_status.insert(tid, status);
                }
            }
        }
        for (tid, st) in latest_run_status {
            let lower = st.trim().to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "running" | "starting" | "queued" | "preparing" | "waiting" | "waiting_for_input" | "in_progress" | "active"
            ) {
                active.insert(tid);
            }
        }
    }

    if has_table("orchestration_v2_projection_runtime_requests") {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT DISTINCT thread_id FROM orchestration_v2_projection_runtime_requests
             WHERE resolved_at IS NULL
               AND lower(status) NOT IN ('resolved', 'cancelled', 'canceled', 'completed', 'dismissed')",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for tid in rows.flatten() {
                    active.insert(tid);
                }
            }
        }
    }

    if has_table("orchestration_v2_projection_subagents") {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT DISTINCT thread_id FROM orchestration_v2_projection_subagents
             WHERE completed_at IS NULL
               AND lower(status) NOT IN ('completed', 'failed', 'cancelled', 'canceled', 'interrupted', 'rolled_back', 'idle')",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for tid in rows.flatten() {
                    active.insert(tid);
                }
            }
        }
    }

    if has_table("orchestration_v2_projection_threads") {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT thread_id, deleted_at, archived_at, payload_json FROM orchestration_v2_projection_threads",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                ))
            }) {
                for (tid, deleted_at, archived_at, payload_raw) in rows.flatten() {
                    let payload: Value = serde_json::from_str(&payload_raw).unwrap_or(Value::Null);
                    let deleted = deleted_at
                        .as_deref()
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false)
                        || payload
                            .get("deletedAt")
                            .and_then(Value::as_str)
                            .map(|s| !s.trim().is_empty())
                            .unwrap_or(false);
                    let archived = archived_at
                        .as_deref()
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false);
                    if deleted || archived {
                        active.remove(&tid);
                        continue;
                    }
                    let status = payload
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    let waiting = payload.get("waitingForInput") == Some(&Value::Bool(true))
                        || json_truthy(payload.get("pendingRequestCount"))
                        || json_count(payload.get("pendingBackgroundTasks")) > 0;
                    if waiting
                        || matches!(
                            status.as_str(),
                            "running" | "starting" | "queued" | "preparing" | "waiting" | "waiting_for_input"
                        )
                    {
                        active.insert(tid);
                    }
                }
            }
        }
    }

    active
}

fn resolve_t3_db(args: &Args) -> Option<PathBuf> {
    if let Some(p) = args.t3_db.as_deref().filter(|s| !s.trim().is_empty()) {
        return Some(expand_tilde(p));
    }
    if let Some(p) = nonempty_env("T3_DB_PATH") {
        return Some(expand_tilde(&p));
    }
    // Avoid reading global ~/.t3 DB when --hermes-home is isolated in tests without --t3-db.
    if args.hermes_home.as_deref().filter(|s| !s.is_empty()).is_some()
        || nonempty_env("HERMES_HOME").is_some()
    {
        return None;
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|h| h.join(".t3/userdata/statev2.sqlite"))
}

fn resolve_events_path_for_gc(args: &Args) -> Option<PathBuf> {
    if let Some(p) = args.events_file.as_deref().filter(|s| !s.trim().is_empty()) {
        return Some(expand_tilde(p));
    }
    if let Some(p) = nonempty_env("MUSE_OPS_EVENTS_FILE") {
        return Some(expand_tilde(&p));
    }
    if args.hermes_home.as_deref().filter(|s| !s.is_empty()).is_some()
        || nonempty_env("HERMES_HOME").is_some()
    {
        return None;
    }
    Some(events::default_events_path())
}

pub fn run(args: &Args) -> i32 {
    let now = match now_epoch(args.now.as_deref()) {
        Ok(ts) => ts,
        Err(err) => {
            eprintln!("error: {err}");
            return 2;
        }
    };
    let older_than_secs = (args.older_than_days as i64).saturating_mul(86_400);
    let home = hermes_home(args.hermes_home.as_deref());
    let scripts_dir = home.join("scripts");
    let jobs_path = home.join("cron/jobs.json");
    let state_dir = args
        .state_dir
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(expand_tilde)
        .or_else(|| nonempty_env("STATE_DIR").map(|v| expand_tilde(&v)))
        .unwrap_or_else(|| home.join("cache"));
    let hermes_bin = resolve_bin(args.hermes_bin.as_deref(), "HERMES_BIN", "hermes");

    let mut report = GcReport {
        generated_at: now_iso8601(),
        dry_run: args.dry_run,
        older_than_days: args.older_than_days,
        hermes_home: home.to_string_lossy().into_owned(),
        state_dir: state_dir.to_string_lossy().into_owned(),
        ..Default::default()
    };

    // Map auto script name -> thread_id
    let mut script_to_thread: HashMap<String, String> = HashMap::new();
    if let Ok(entries) = fs::read_dir(&scripts_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".sh") {
                if let Some(tid) = extract_thread_id_from_script(&entry.path()) {
                    script_to_thread.insert(name, tid);
                }
            }
        }
    }

    // Build protected thread sets: unprocessed inbox events & active T3 threads.
    let mut unprocessed_threads: HashSet<String> = HashSet::new();
    if let Some(ev_path) = resolve_events_path_for_gc(args) {
        if let Ok(evs) = events::load_events(&ev_path) {
            for ev in evs {
                if ev.is_unprocessed() || !ev.injected {
                    // Only protect if state == "unprocessed" (verified/dismissed are processed even if injected=false).
                    if ev.is_unprocessed() {
                        unprocessed_threads.insert(ev.thread_id);
                    }
                }
            }
        }
    }

    let active_t3_threads: HashSet<String> = resolve_t3_db(args)
        .map(|p| load_active_t3_threads(&p))
        .unwrap_or_default();

    let jobs = read_cron_jobs(&jobs_path);

    // Track active/in-use scripts and threads from enabled or non-paused cron jobs.
    let mut active_job_scripts: HashSet<String> = HashSet::new();
    let mut active_job_threads: HashSet<String> = HashSet::new();
    for job in &jobs {
        let is_paused = !job.enabled && (job.state == "paused" || job.state.is_empty());
        if !is_paused {
            if !job.script.is_empty() {
                active_job_scripts.insert(job.script.clone());
                if let Some(tid) = script_to_thread.get(&job.script) {
                    active_job_threads.insert(tid.clone());
                }
            }
        }
    }

    let protected_reason = |tid: &str| -> Option<&'static str> {
        if active_job_threads.contains(tid) {
            Some("active_watcher_cron")
        } else if unprocessed_threads.contains(tid) {
            Some("unprocessed_inbox_event")
        } else if active_t3_threads.contains(tid) {
            Some("active_t3_thread")
        } else {
            None
        }
    };

    let mut removed_job_ids: HashSet<String> = HashSet::new();
    let mut removed_script_names: HashSet<String> = HashSet::new();
    let mut removed_marker_names: HashSet<String> = HashSet::new();

    // Phase A: Paused watcher cron jobs
    for job in &jobs {
        if !is_watcher_job(job) {
            continue;
        }
        let is_paused = !job.enabled && (job.state == "paused" || job.state.is_empty());
        if !is_paused {
            report.skipped_protected.push(ProtectedSkip {
                kind: "cron_job".to_string(),
                target: job.id.clone(),
                thread_id: script_to_thread.get(&job.script).cloned(),
                reason: "active_watcher_cron".to_string(),
            });
            continue;
        }

        let job_tid = script_to_thread.get(&job.script).cloned();
        if let Some(tid) = job_tid.as_deref() {
            if let Some(reason) = protected_reason(tid) {
                report.skipped_protected.push(ProtectedSkip {
                    kind: "cron_job".to_string(),
                    target: job.id.clone(),
                    thread_id: Some(tid.to_string()),
                    reason: reason.to_string(),
                });
                continue;
            }
        }
        if !job.script.is_empty() && active_job_scripts.contains(&job.script) {
            report.skipped_protected.push(ProtectedSkip {
                kind: "cron_job".to_string(),
                target: job.id.clone(),
                thread_id: job_tid,
                reason: "script_in_use_by_active_cron".to_string(),
            });
            continue;
        }

        let ts_epoch = job
            .paused_at
            .as_deref()
            .and_then(parse_rfc3339_epoch)
            .or_else(|| job.last_run_at.as_deref().and_then(parse_rfc3339_epoch))
            .or_else(|| job.created_at.as_deref().and_then(parse_rfc3339_epoch))
            .or_else(|| {
                if job.script.is_empty() {
                    None
                } else {
                    file_mtime_epoch(&scripts_dir.join(&job.script))
                }
            });

        let is_old_enough = ts_epoch
            .map(|ts| now.saturating_sub(ts) >= older_than_secs)
            .unwrap_or(false);
        if !is_old_enough {
            report.skipped_recent.push(format!("cron:{} ({})", job.id, job.name));
            continue;
        }

        if args.dry_run {
            removed_job_ids.insert(job.id.clone());
            report.removed_cron_jobs.push(job.id.clone());
        } else {
            match run_command_timeout(
                &hermes_bin,
                &["cron", "remove", &job.id],
                Duration::from_secs(20),
            ) {
                Ok(out) if out.success => {
                    removed_job_ids.insert(job.id.clone());
                    report.removed_cron_jobs.push(job.id.clone());
                }
                Ok(out) => {
                    let msg = out.stderr.trim();
                    report.errors.push(format!(
                        "failed to remove cron job {}: {}",
                        job.id,
                        if msg.is_empty() { "hermes cron remove exited non-zero" } else { msg }
                    ));
                    continue;
                }
                Err(err) => {
                    report
                        .errors
                        .push(format!("failed to remove cron job {}: {err}", job.id));
                    continue;
                }
            }
        }

        // Remove corresponding `t3_watch_auto_*.sh` if no remaining job references it.
        if is_auto_watcher_script(&job.script) {
            let still_referenced = jobs
                .iter()
                .any(|other| !removed_job_ids.contains(&other.id) && other.script == job.script);
            let script_path = scripts_dir.join(&job.script);
            if !still_referenced && script_path.is_file() && removed_script_names.insert(job.script.clone()) {
                if args.dry_run {
                    report.removed_scripts.push(job.script.clone());
                } else if let Err(err) = fs::remove_file(&script_path) {
                    report
                        .errors
                        .push(format!("failed to remove script {}: {err}", script_path.display()));
                } else {
                    report.removed_scripts.push(job.script.clone());
                }
            }
        }

        // Remove corresponding done/wait markers for this thread if no remaining job watches it.
        if let Some(tid) = job_tid.as_deref() {
            let still_watched = jobs.iter().any(|other| {
                !removed_job_ids.contains(&other.id)
                    && script_to_thread.get(&other.script).map(String::as_str) == Some(tid)
            });
            if !still_watched {
                for prefix in ["t3_watch_done_", "t3_watch_wait_"] {
                    let m_name = format!("{prefix}{tid}.marker");
                    let m_path = state_dir.join(&m_name);
                    if m_path.is_file() && removed_marker_names.insert(m_name.clone()) {
                        if args.dry_run {
                            report.removed_markers.push(m_name);
                        } else if let Err(err) = fs::remove_file(&m_path) {
                            report
                                .errors
                                .push(format!("failed to remove marker {}: {err}", m_path.display()));
                        } else {
                            report.removed_markers.push(m_name);
                        }
                    }
                }
            }
        }
    }

    // Remaining non-removed cron jobs and their threads/scripts
    let mut remaining_scripts: HashSet<String> = HashSet::new();
    let mut remaining_threads: HashSet<String> = HashSet::new();
    for job in &jobs {
        if removed_job_ids.contains(&job.id) {
            continue;
        }
        if !job.script.is_empty() {
            remaining_scripts.insert(job.script.clone());
            if let Some(tid) = script_to_thread.get(&job.script) {
                remaining_threads.insert(tid.clone());
            }
        }
    }

    // Phase B: Orphaned `t3_watch_auto_*.sh` scripts not referenced by any remaining cron job
    if let Ok(entries) = fs::read_dir(&scripts_dir) {
        let mut names: Vec<(String, PathBuf)> = entries
            .flatten()
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
            .filter(|(n, p)| is_auto_watcher_script(n) && p.is_file())
            .collect();
        names.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, path) in names {
            if removed_script_names.contains(&name) || remaining_scripts.contains(&name) {
                continue;
            }
            let tid = script_to_thread.get(&name).cloned();
            if let Some(t) = tid.as_deref() {
                if let Some(reason) = protected_reason(t) {
                    report.skipped_protected.push(ProtectedSkip {
                        kind: "script".to_string(),
                        target: name,
                        thread_id: Some(t.to_string()),
                        reason: reason.to_string(),
                    });
                    continue;
                }
                if remaining_threads.contains(t) {
                    continue;
                }
            }
            let is_old = file_mtime_epoch(&path)
                .map(|mt| now.saturating_sub(mt) >= older_than_secs)
                .unwrap_or(false);
            if !is_old {
                report.skipped_recent.push(format!("script:{name}"));
                continue;
            }
            removed_script_names.insert(name.clone());
            if args.dry_run {
                report.removed_scripts.push(name);
            } else if let Err(err) = fs::remove_file(&path) {
                report
                    .errors
                    .push(format!("failed to remove script {}: {err}", path.display()));
            } else {
                report.removed_scripts.push(name);
            }
        }
    }

    // Phase C: Old `t3_watch_done_*.marker` / `t3_watch_wait_*.marker` files not tied to any remaining cron job
    if let Ok(entries) = fs::read_dir(&state_dir) {
        let mut markers: Vec<(String, PathBuf)> = entries
            .flatten()
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
            .filter(|(n, p)| {
                (n.starts_with("t3_watch_done_") || n.starts_with("t3_watch_wait_"))
                    && n.ends_with(".marker")
                    && p.is_file()
            })
            .collect();
        markers.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, path) in markers {
            if removed_marker_names.contains(&name) {
                continue;
            }
            let tid = name
                .strip_prefix("t3_watch_done_")
                .or_else(|| name.strip_prefix("t3_watch_wait_"))
                .and_then(|s| s.strip_suffix(".marker"))
                .unwrap_or("");
            if tid.is_empty() {
                continue;
            }
            if let Some(reason) = protected_reason(tid) {
                let tid_owned = tid.to_string();
                report.skipped_protected.push(ProtectedSkip {
                    kind: "marker".to_string(),
                    target: name,
                    thread_id: Some(tid_owned),
                    reason: reason.to_string(),
                });
                continue;
            }
            let expected_auto = auto_script_name(tid);
            if remaining_threads.contains(tid) || remaining_scripts.contains(&expected_auto) {
                continue;
            }
            let is_old = file_mtime_epoch(&path)
                .map(|mt| now.saturating_sub(mt) >= older_than_secs)
                .unwrap_or(false);
            if !is_old {
                report.skipped_recent.push(format!("marker:{name}"));
                continue;
            }
            removed_marker_names.insert(name.clone());
            if args.dry_run {
                report.removed_markers.push(name);
            } else if let Err(err) = fs::remove_file(&path) {
                report
                    .errors
                    .push(format!("failed to remove marker {}: {err}", path.display()));
            } else {
                report.removed_markers.push(name);
            }
        }
    }

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
    } else {
        let mode = if args.dry_run { " (dry-run)" } else { "" };
        println!("=== Muse Ops Watcher GC{mode} ===");
        println!(
            "基準: {}日以上経過した paused t3-watch-* / t3_watch_auto_*.sh / marker",
            report.older_than_days
        );
        println!(
            "削除{}: cron {}件 / script {}件 / marker {}件",
            if args.dry_run { "予定" } else { "完了" },
            report.removed_cron_jobs.len(),
            report.removed_scripts.len(),
            report.removed_markers.len()
        );
        println!(
            "保護スキップ: {}件 / 期間未満スキップ: {}件",
            report.skipped_protected.len(),
            report.skipped_recent.len()
        );
        for err in &report.errors {
            eprintln!("error: {err}");
        }
    }

    if report.errors.is_empty() {
        0
    } else {
        1
    }
}
