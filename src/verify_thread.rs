use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use clap::Args as ClapArgs;
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::Value;

use crate::error_watch::parse_rfc3339_millis;
use crate::util::{expand_tilde, nonempty_env, now_iso8601, run_command_timeout};

#[derive(ClapArgs, Debug, Default, Clone)]
pub struct Args {
    /// T3 Code thread id to verify
    pub thread_id: String,
    /// Linked task id to record into when --record is set (default: all tasks linked to thread_id)
    #[arg(long)]
    pub task: Option<String>,
    /// Artifact path to check (repeatable: existence, size, mtime, SHA256)
    #[arg(long = "check-path", action = clap::ArgAction::Append)]
    pub check_path: Vec<String>,
    /// Git commit/object SHA to verify with `git cat-file -t` (repeatable)
    #[arg(long = "check-commit", action = clap::ArgAction::Append)]
    pub check_commit: Vec<String>,
    /// Inspect thread history for Windows-only traces (C:\ paths, SSH to tailnet Windows host)
    #[arg(long)]
    pub linux_only: bool,
    /// Record the verification result into linked task artifacts.json/log.jsonl
    #[arg(long)]
    pub record: bool,
    /// Machine-readable JSON output
    #[arg(long)]
    pub json: bool,
    /// Path to T3 Code state sqlite (default ~/.t3/userdata/statev2.sqlite; overrides T3_DB_PATH)
    #[arg(long)]
    pub t3_db: Option<String>,
    /// Task store root (default ~/.local/share/muse-ops/tasks; overrides MUSE_OPS_TASKS_DIR)
    #[arg(long)]
    pub tasks_dir: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PathCheck {
    pub input: String,
    pub resolved_path: String,
    pub exists: bool,
    pub is_file: bool,
    pub size_bytes: Option<u64>,
    pub sha256: Option<String>,
    pub mtime: Option<String>,
    pub mtime_epoch: Option<i64>,
    pub mtime_after_start: Option<bool>,
    pub ok: bool,
    pub error: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CommitCheck {
    pub sha: String,
    pub object_type: Option<String>,
    pub ok: bool,
    pub error: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct LinuxViolation {
    pub kind: String,
    pub source: String,
    pub excerpt: String,
}

#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct Checks {
    pub paths: Vec<PathCheck>,
    pub commits: Vec<CommitCheck>,
    pub git_status_short: Option<String>,
    pub git_dirty: Option<bool>,
}

#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct LinuxOnlyReport {
    pub enabled: bool,
    pub violations: Vec<LinuxViolation>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct VerifyReport {
    pub checked_at: String,
    pub thread_id: String,
    pub title: String,
    pub status: String,
    pub worktree: Option<String>,
    pub execution_started_at: Option<String>,
    pub latest_run_started_at: Option<String>,
    pub file_change_count: i64,
    pub command_execution_count: i64,
    pub error_count: i64,
    pub suspect_false_report: bool,
    pub checks: Checks,
    pub linux_only: LinuxOnlyReport,
    pub violations: Vec<String>,
    pub verdict: String,
    pub recorded_tasks: Vec<String>,
    pub record_warnings: Vec<String>,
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

fn column_exists(conn: &Connection, table: &str, column: &str) -> bool {
    let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({table})")) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) else {
        return false;
    };
    let found = rows.flatten().any(|c| c == column);
    found
}

struct ThreadRow {
    title: String,
    created_at: String,
    payload: Value,
    worktree: Option<String>,
}

fn load_thread(conn: &Connection, thread_id: &str) -> Result<Option<ThreadRow>, String> {
    if table_exists(conn, "orchestration_v2_projection_threads") {
        let has_cols = column_exists(conn, "orchestration_v2_projection_threads", "title")
            && column_exists(conn, "orchestration_v2_projection_threads", "payload_json");
        if has_cols {
            let mut stmt = conn
                .prepare(
                    "SELECT title, created_at, payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                )
                .map_err(|e| format!("failed to query threads: {e}"))?;
            let mut rows = stmt
                .query_map([thread_id], |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                        r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    ))
                })
                .map_err(|e| format!("failed to read threads: {e}"))?;
            if let Some(Ok((title, created_at, payload_raw))) = rows.next() {
                let payload: Value =
                    serde_json::from_str(&payload_raw).unwrap_or(Value::Null);
                let worktree = payload
                    .get("worktreePath")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                return Ok(Some(ThreadRow {
                    title: if title.trim().is_empty() {
                        thread_id.to_string()
                    } else {
                        title
                    },
                    created_at,
                    payload,
                    worktree,
                }));
            }
            return Ok(None);
        }
    }
    if table_exists(conn, "projection_threads") {
        let has_worktree = column_exists(conn, "projection_threads", "worktree_path");
        let sql = if has_worktree {
            "SELECT title, created_at, worktree_path FROM projection_threads WHERE thread_id = ?1"
        } else {
            "SELECT title, created_at, NULL FROM projection_threads WHERE thread_id = ?1"
        };
        let mut stmt = conn
            .prepare(sql)
            .map_err(|e| format!("failed to query projection_threads: {e}"))?;
        let mut rows = stmt
            .query_map([thread_id], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(|e| format!("failed to read projection_threads: {e}"))?;
        if let Some(Ok((title, created_at, worktree))) = rows.next() {
            return Ok(Some(ThreadRow {
                title: if title.trim().is_empty() {
                    thread_id.to_string()
                } else {
                    title
                },
                created_at,
                payload: Value::Null,
                worktree: worktree.filter(|w| !w.trim().is_empty()),
            }));
        }
    }
    Ok(None)
}

fn count_turn_items(conn: &Connection, thread_id: &str) -> (i64, i64, i64) {
    if !table_exists(conn, "orchestration_v2_projection_turn_items") {
        return (0, 0, 0);
    }
    conn.query_row(
        "SELECT
            COALESCE(SUM(CASE WHEN type = 'file_change' THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN type = 'command_execution' THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN type IN ('error', 'terminal_failure') THEN 1 ELSE 0 END), 0)
         FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1",
        [thread_id],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        },
    )
    .unwrap_or((0, 0, 0))
}

fn run_time_range(conn: &Connection, thread_id: &str) -> (Option<String>, Option<String>) {
    if !table_exists(conn, "orchestration_v2_projection_runs") {
        return (None, None);
    }
    let has_requested = column_exists(conn, "orchestration_v2_projection_runs", "requested_at");
    let has_completed = column_exists(conn, "orchestration_v2_projection_runs", "completed_at");
    if !has_requested && !has_completed {
        return (None, None);
    }
    let col = if has_requested { "requested_at" } else { "completed_at" };
    let sql = format!(
        "SELECT {col} FROM orchestration_v2_projection_runs WHERE thread_id = ?1 ORDER BY ordinal ASC, rowid ASC"
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return (None, None);
    };
    let Ok(rows) = stmt.query_map([thread_id], |r| {
        Ok(r.get::<_, Option<String>>(0)?.unwrap_or_default())
    }) else {
        return (None, None);
    };
    let mut earliest: Option<(i64, String)> = None;
    let mut latest: Option<(i64, String)> = None;
    for ts in rows.flatten() {
        let trimmed = ts.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(ms) = parse_rfc3339_millis(trimmed) else {
            continue;
        };
        if earliest.as_ref().map(|(e, _)| ms < *e).unwrap_or(true) {
            earliest = Some((ms, trimmed.to_string()));
        }
        if latest.as_ref().map(|(e, _)| ms >= *e).unwrap_or(true) {
            latest = Some((ms, trimmed.to_string()));
        }
    }
    (earliest.map(|(_, s)| s), latest.map(|(_, s)| s))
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

fn check_path_entry(
    input: &str,
    worktree: Option<&Path>,
    start_epoch: Option<i64>,
) -> PathCheck {
    let expanded = expand_tilde(input);
    let resolved = if expanded.is_absolute() {
        expanded
    } else if let Some(wt) = worktree {
        wt.join(expanded)
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(expanded)
    };
    let resolved_str = resolved.to_string_lossy().into_owned();
    let meta = fs::metadata(&resolved);
    match meta {
        Ok(m) => {
            let is_file = m.is_file();
            let size = if is_file { Some(m.len()) } else { None };
            let sha = if is_file {
                crate::task_store::file_sha256_and_size(&resolved)
                    .ok()
                    .map(|(_, s)| s)
            } else {
                None
            };
            let mtime_epoch = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64);
            let mtime = mtime_epoch.map(format_epoch_rfc3339);
            let mtime_after_start = match (mtime_epoch, start_epoch) {
                (Some(mt), Some(start)) => Some(mt >= start),
                _ => None,
            };
            let ok = mtime_after_start != Some(false);
            PathCheck {
                input: input.to_string(),
                resolved_path: resolved_str,
                exists: true,
                is_file,
                size_bytes: size,
                sha256: sha,
                mtime,
                mtime_epoch,
                mtime_after_start,
                ok,
                error: None,
            }
        }
        Err(err) => PathCheck {
            input: input.to_string(),
            resolved_path: resolved_str,
            exists: false,
            is_file: false,
            size_bytes: None,
            sha256: None,
            mtime: None,
            mtime_epoch: None,
            mtime_after_start: None,
            ok: false,
            error: Some(err.to_string()),
        },
    }
}

fn check_commit_entry(sha: &str, repo: Option<&Path>) -> CommitCheck {
    let cwd = repo
        .map(Path::to_path_buf)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let cwd_str = cwd.to_string_lossy().into_owned();
    match run_command_timeout(
        "git",
        &["-C", &cwd_str, "cat-file", "-t", sha],
        Duration::from_secs(10),
    ) {
        Ok(out) if out.success => {
            let kind = out.stdout.trim().to_string();
            let ok = kind == "commit";
            CommitCheck {
                sha: sha.to_string(),
                object_type: if kind.is_empty() { None } else { Some(kind) },
                ok,
                error: if ok {
                    None
                } else {
                    Some("object exists but is not a commit".to_string())
                },
            }
        }
        Ok(out) => {
            let err = out.stderr.trim();
            CommitCheck {
                sha: sha.to_string(),
                object_type: None,
                ok: false,
                error: Some(if err.is_empty() {
                    "git cat-file -t failed".to_string()
                } else {
                    err.to_string()
                }),
            }
        }
        Err(err) => CommitCheck {
            sha: sha.to_string(),
            object_type: None,
            ok: false,
            error: Some(err),
        },
    }
}

fn collect_strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => out.push(s.clone()),
        Value::Array(items) => {
            for item in items {
                collect_strings(item, out);
            }
        }
        Value::Object(map) => {
            for (_, v) in map {
                collect_strings(v, out);
            }
        }
        _ => {}
    }
}

fn contains_c_drive(text: &str) -> bool {
    let bytes = text.as_bytes();
    for i in 0..bytes.len().saturating_sub(2) {
        if bytes[i] == b'c' || bytes[i] == b'C' {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if prev_ok && bytes[i + 1] == b':' && (bytes[i + 2] == b'\\' || bytes[i + 2] == b'/') {
                return true;
            }
        }
    }
    false
}

fn is_tailnet_ip(token: &str) -> bool {
    let trimmed = token.trim_matches(|c: char| !c.is_ascii_digit() && c != '.');
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.len() != 4 {
        return false;
    }
    let octets: Option<Vec<u8>> = parts.iter().map(|p| p.parse::<u8>().ok()).collect();
    let Some(o) = octets else {
        return false;
    };
    o[0] == 100 && (64..=127).contains(&o[1])
}

fn contains_windows_ssh(text: &str) -> Option<String> {
    for line in text.lines() {
        let lower = line.to_lowercase();
        if !lower.contains("ssh") {
            continue;
        }
        for raw_tok in line.split_whitespace() {
            if is_tailnet_ip(raw_tok) {
                let trimmed = raw_tok.trim_matches(|c: char| !c.is_ascii_digit() && c != '.');
                let excerpt = format!("ssh to tailnet IP {}: {}", mask_tailnet_ip(trimmed), truncate(line, 120));
                return Some(excerpt);
            }
        }
    }
    None
}

fn mask_tailnet_ip(ip: &str) -> String {
    let mut parts = ip.split('.');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(a), Some(b), Some(_), Some(_)) => format!("{a}.{b}.x.x"),
        _ => "<tailnet-ip>".to_string(),
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

fn scan_linux_text(text: &str, source: &str, out: &mut Vec<LinuxViolation>, seen: &mut HashSet<String>) {
    let add = |kind: &str, excerpt: String, out: &mut Vec<LinuxViolation>, seen: &mut HashSet<String>| {
        let key = format!("{kind}|{excerpt}");
        if out.len() < 50 && seen.insert(key) {
            out.push(LinuxViolation {
                kind: kind.to_string(),
                source: source.to_string(),
                excerpt,
            });
        }
    };
    if contains_c_drive(text) {
        add("windows_drive_path", truncate(text.trim(), 140), out, seen);
    }
    if let Some(excerpt) = contains_windows_ssh(text) {
        add("windows_ssh_tailnet", excerpt, out, seen);
    }
}

fn scan_linux_only(conn: &Connection, thread_id: &str) -> Vec<LinuxViolation> {
    let mut violations = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut queries: Vec<(&str, String)> = vec![
        (
            "turn_item",
            "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE thread_id = ?1"
                .to_string(),
        ),
        (
            "message",
            "SELECT payload_json FROM orchestration_v2_projection_messages WHERE thread_id = ?1"
                .to_string(),
        ),
    ];
    for (source, sql) in queries.drain(..) {
        let table = if source == "turn_item" {
            "orchestration_v2_projection_turn_items"
        } else {
            "orchestration_v2_projection_messages"
        };
        if !table_exists(conn, table) {
            continue;
        }
        let Ok(mut stmt) = conn.prepare(&sql) else {
            continue;
        };
        let Ok(rows) = stmt.query_map([thread_id], |r| r.get::<_, String>(0)) else {
            continue;
        };
        let mut scanned = 0usize;
        for payload_raw in rows.flatten() {
            scanned += 1;
            if scanned > 20_000 {
                break;
            }
            if let Ok(value) = serde_json::from_str::<Value>(&payload_raw) {
                let mut strings = Vec::new();
                collect_strings(&value, &mut strings);
                for s in strings {
                    scan_linux_text(&s, source, &mut violations, &mut seen);
                }
            } else {
                scan_linux_text(&payload_raw, source, &mut violations, &mut seen);
            }
        }
    }
    violations
}

fn is_git_worktree(path: &Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    let p = path.to_string_lossy().into_owned();
    run_command_timeout(
        "git",
        &["-C", &p, "rev-parse", "--is-inside-work-tree"],
        Duration::from_secs(5),
    )
    .map(|o| o.success && o.stdout.trim() == "true")
    .unwrap_or(false)
}

fn resolve_git_repo(worktree: &Path) -> Option<PathBuf> {
    if is_git_worktree(worktree) {
        return Some(worktree.to_path_buf());
    }
    // T3 worktree roots can contain a repository subdirectory (e.g. <root>/<repo>).
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = fs::read_dir(worktree) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() && is_git_worktree(&p) {
                candidates.push(p);
            }
        }
    }
    candidates.sort();
    candidates.into_iter().next()
}

fn git_status_short(repo: Option<&Path>) -> (Option<String>, Option<bool>) {
    let Some(wt) = repo else {
        return (None, None);
    };
    if !wt.is_dir() {
        return (None, None);
    }
    let wt_str = wt.to_string_lossy().into_owned();
    match run_command_timeout(
        "git",
        &["-C", &wt_str, "status", "--short"],
        Duration::from_secs(10),
    ) {
        Ok(out) if out.success => {
            let trimmed = out.stdout.trim_end_matches('\n').to_string();
            let dirty = !trimmed.trim().is_empty();
            (Some(trimmed), Some(dirty))
        }
        _ => (None, None),
    }
}

fn record_to_tasks(
    tasks_dir: &Path,
    thread_id: &str,
    explicit_task: Option<&str>,
    report: &VerifyReport,
    worktree: Option<&Path>,
) -> (Vec<String>, Vec<String>) {
    let mut recorded = Vec::new();
    let mut warnings = Vec::new();
    let target_ids: Result<Vec<String>, String> = if let Some(id) = explicit_task {
        let id = id.trim();
        if id.is_empty() {
            Err("task id must not be empty".to_string())
        } else {
            Ok(vec![id.to_string()])
        }
    } else {
        if !tasks_dir.exists() {
            return (recorded, vec![format!("tasks dir not found: {}", tasks_dir.display())]);
        }
        match crate::task_store::load_all(tasks_dir) {
            Ok(tasks) => Ok(tasks
                .into_iter()
                .filter(|t| t.thread_ids.iter().any(|tid| tid == thread_id))
                .map(|t| t.id)
                .collect()),
            Err(err) => Err(err),
        }
    };
    let target_ids = match target_ids {
        Ok(ids) => ids,
        Err(err) => {
            warnings.push(err);
            return (recorded, warnings);
        }
    };
    if target_ids.is_empty() {
        warnings.push(format!(
            "no task linked to thread '{thread_id}' (use --task <id> or `muse-ops task new --thread {thread_id}`)"
        ));
        return (recorded, warnings);
    }

    let now = now_iso8601();
    let mut artifacts_to_add: Vec<crate::task_store::Artifact> = Vec::new();
    for pc in &report.checks.paths {
        artifacts_to_add.push(crate::task_store::Artifact {
            path: pc.input.clone(),
            size_bytes: pc.size_bytes.unwrap_or(0),
            sha256: pc.sha256.clone().unwrap_or_default(),
            verified_at: now.clone(),
            verdict: if pc.ok { "pass" } else { "fail" }.to_string(),
            note: format!("verify-thread {thread_id}: exists={} mtimeAfterStart={:?}", pc.exists, pc.mtime_after_start),
        });
    }
    for cc in &report.checks.commits {
        artifacts_to_add.push(crate::task_store::Artifact {
            path: format!("git:{}", cc.sha),
            size_bytes: 0,
            sha256: if cc.object_type.as_deref() == Some("commit") {
                cc.sha.clone()
            } else {
                String::new()
            },
            verified_at: now.clone(),
            verdict: if cc.ok { "pass" } else { "fail" }.to_string(),
            note: format!(
                "verify-thread {thread_id}: git cat-file -t={}",
                cc.object_type.as_deref().unwrap_or("missing")
            ),
        });
    }
    if artifacts_to_add.is_empty() {
        let (path, size, sha) = if let Some(wt) = worktree.filter(|p| p.is_file()) {
            let (size, sha) = crate::task_store::file_sha256_and_size(wt).unwrap_or((0, String::new()));
            (wt.to_string_lossy().into_owned(), size, sha)
        } else {
            (format!("thread:{thread_id}"), 0, String::new())
        };
        artifacts_to_add.push(crate::task_store::Artifact {
            path,
            size_bytes: size,
            sha256: sha,
            verified_at: now.clone(),
            verdict: if report.verdict == "PASS" { "pass" } else { "fail" }.to_string(),
            note: format!(
                "verify-thread verdict={} file_change={} command_execution={} errors={}",
                report.verdict,
                report.file_change_count,
                report.command_execution_count,
                report.error_count
            ),
        });
    }

    let details = serde_json::to_value(report).ok();
    for id in target_ids {
        let task_exists = crate::task_store::load_task(tasks_dir, &id).is_ok();
        if !task_exists {
            warnings.push(format!("task '{id}' not found in {}", tasks_dir.display()));
            continue;
        }
        let res = crate::task_store::with_task_lock(tasks_dir, &id, || {
            let mut task = crate::task_store::load_task(tasks_dir, &id)?;
            let mut artifacts = crate::task_store::load_artifacts(tasks_dir, &id)?;
            artifacts.extend(artifacts_to_add.clone());
            crate::task_store::save_artifacts(tasks_dir, &id, &artifacts)?;
            task.updated_at = now.clone();
            task.last_activity_at = now.clone();
            crate::task_store::save_task(tasks_dir, &task)?;
            crate::task_store::append_log(
                tasks_dir,
                &id,
                &crate::task_store::LogEntry {
                    timestamp: now.clone(),
                    kind: "verify_thread".to_string(),
                    message: format!(
                        "verify-thread {}: file_change={} command_execution={} errors={} verdict={}",
                        thread_id,
                        report.file_change_count,
                        report.command_execution_count,
                        report.error_count,
                        report.verdict
                    ),
                    thread_id: Some(thread_id.to_string()),
                    details: details.clone(),
                },
            )?;
            Ok(())
        });
        match res {
            Ok(()) => recorded.push(id),
            Err(err) => warnings.push(format!("failed to record into task '{id}': {err}")),
        }
    }
    (recorded, warnings)
}

pub fn run(args: &Args) -> i32 {
    let thread_id = args.thread_id.trim().to_string();
    if thread_id.is_empty() {
        eprintln!("error: thread id must not be empty");
        return 2;
    }
    let db_path = resolve_t3_db(args);
    let conn = match open_db(&db_path) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error: {err}");
            return 2;
        }
    };
    let thread = match load_thread(&conn, &thread_id) {
        Ok(Some(t)) => t,
        Ok(None) => {
            eprintln!("error: thread '{thread_id}' not found in {}", db_path.display());
            return 2;
        }
        Err(err) => {
            eprintln!("error: {err}");
            return 2;
        }
    };

    let (file_change_count, command_execution_count, error_count) =
        count_turn_items(&conn, &thread_id);
    let (earliest_run, latest_run) = run_time_range(&conn, &thread_id);
    let execution_started_at = earliest_run
        .clone()
        .or_else(|| {
            if thread.created_at.trim().is_empty() {
                None
            } else {
                Some(thread.created_at.clone())
            }
        });
    let start_epoch = execution_started_at
        .as_deref()
        .and_then(parse_rfc3339_millis)
        .map(|ms| ms.div_euclid(1000));

    let worktree_path = thread
        .worktree
        .as_deref()
        .map(expand_tilde)
        .filter(|p| !p.as_os_str().is_empty());
    let worktree_ref = worktree_path.as_deref().filter(|p| p.is_dir());

    let mut path_checks = Vec::new();
    for raw in &args.check_path {
        path_checks.push(check_path_entry(raw, worktree_ref, start_epoch));
    }
    let repo_owned: Option<PathBuf> = match worktree_ref {
        Some(wt) => resolve_git_repo(wt),
        None => std::env::current_dir().ok(),
    };
    let repo = repo_owned.as_deref();
    let mut commit_checks = Vec::new();
    for sha in &args.check_commit {
        let trimmed = sha.trim();
        if !trimmed.is_empty() {
            commit_checks.push(check_commit_entry(trimmed, repo));
        }
    }
    let (git_status_short, git_dirty) = git_status_short(repo);

    let mut violations: Vec<String> = Vec::new();
    for pc in &path_checks {
        if !pc.ok {
            violations.push(format!(
                "path check failed: {} ({})",
                pc.input,
                pc.error.as_deref().unwrap_or("mtime before execution start")
            ));
        }
    }
    for cc in &commit_checks {
        if !cc.ok {
            violations.push(format!(
                "commit check failed: {} ({})",
                cc.sha,
                cc.error.as_deref().unwrap_or("missing")
            ));
        }
    }

    let linux_report = if args.linux_only {
        let lv = scan_linux_only(&conn, &thread_id);
        for v in &lv {
            violations.push(format!("linux-only violation: {} ({})", v.kind, v.excerpt));
        }
        LinuxOnlyReport {
            enabled: true,
            violations: lv,
        }
    } else {
        LinuxOnlyReport {
            enabled: false,
            violations: Vec::new(),
        }
    };

    let suspect_false_report = file_change_count == 0 && command_execution_count == 0;
    let verdict = if suspect_false_report {
        "SUSPECT_FALSE_REPORT".to_string()
    } else if violations.is_empty() {
        "PASS".to_string()
    } else {
        "FAIL".to_string()
    };

    let status = thread
        .payload
        .get("status")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            if suspect_false_report {
                "unknown".to_string()
            } else {
                "seen".to_string()
            }
        });

    let mut report = VerifyReport {
        checked_at: now_iso8601(),
        thread_id: thread_id.clone(),
        title: thread.title.clone(),
        status,
        worktree: worktree_path.clone().map(|p| p.to_string_lossy().into_owned()),
        execution_started_at,
        latest_run_started_at: latest_run,
        file_change_count,
        command_execution_count,
        error_count,
        suspect_false_report,
        checks: Checks {
            paths: path_checks,
            commits: commit_checks,
            git_status_short,
            git_dirty,
        },
        linux_only: linux_report,
        violations,
        verdict: verdict.clone(),
        recorded_tasks: Vec::new(),
        record_warnings: Vec::new(),
    };

    if args.record {
        let tasks_dir = crate::task_store::resolve_tasks_dir(args.tasks_dir.as_deref());
        let (recorded, warnings) = record_to_tasks(
            &tasks_dir,
            &thread_id,
            args.task.as_deref(),
            &report,
            worktree_ref,
        );
        report.recorded_tasks = recorded;
        report.record_warnings = warnings;
        if args.task.is_some() && report.recorded_tasks.is_empty() && !report.record_warnings.is_empty() {
            if args.json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
            } else {
                for w in &report.record_warnings {
                    eprintln!("error: {w}");
                }
            }
            return 2;
        }
    }

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
    } else {
        println!("=== Muse Ops verify-thread ===");
        println!("thread: {} ({})", report.title, report.thread_id);
        println!(
            "verdict: {} (file_change={} command_execution={} errors={})",
            report.verdict,
            report.file_change_count,
            report.command_execution_count,
            report.error_count
        );
        println!(
            "executionStartedAt={} worktree={}",
            report.execution_started_at.as_deref().unwrap_or("-"),
            report.worktree.as_deref().unwrap_or("-")
        );
        for pc in &report.checks.paths {
            println!(
                "- path {}: ok={} exists={} size={:?} mtime={} sha256={}",
                pc.input,
                pc.ok,
                pc.exists,
                pc.size_bytes,
                pc.mtime.as_deref().unwrap_or("-"),
                pc.sha256.as_deref().unwrap_or("-")
            );
        }
        for cc in &report.checks.commits {
            println!(
                "- commit {}: ok={} type={}",
                cc.sha,
                cc.ok,
                cc.object_type.as_deref().unwrap_or("-")
            );
        }
        if let Some(st) = &report.checks.git_status_short {
            if !st.trim().is_empty() {
                println!("git status --short:\n{st}");
            } else {
                println!("git status --short: (clean)");
            }
        }
        if report.linux_only.enabled {
            println!(
                "linux-only: {} violation(s)",
                report.linux_only.violations.len()
            );
            for v in &report.linux_only.violations {
                println!("  - [{}] {}", v.kind, v.excerpt);
            }
        }
        for v in &report.violations {
            println!("violation: {v}");
        }
        if !report.recorded_tasks.is_empty() {
            println!("recorded tasks: {}", report.recorded_tasks.join(", "));
        }
        for w in &report.record_warnings {
            eprintln!("warning: {w}");
        }
    }

    if report.verdict == "PASS" {
        if report.recorded_tasks.is_empty() {
            if let Some(w) = report.record_warnings.first() {
                eprintln!("warning: {w}");
            }
        }
        0
    } else {
        1
    }
}
