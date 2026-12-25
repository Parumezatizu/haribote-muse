//! Per-task persistent file store (SSOT for task requirements, constraints,
//! acceptance criteria, verification history and evidence).
//!
//! Layout (default `~/.local/share/muse-ops/tasks/<task-id>/`):
//! - `task.json`      metadata (timestamps, status, constraints, acceptance)
//! - `brief.md`       original request / acceptance / constraints (human readable)
//! - `log.jsonl`      append-only judgment / event / verification / blocker history
//! - `artifacts.json` evidence list (path, sizeBytes, sha256, verifiedAt, verdict, note)

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Args as ClapArgs, Subcommand};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::todo::{load_manual_store, parse_rfc3339_epoch};
use crate::util::{
    append_locked_0600, atomic_write_0600, ensure_private_dir, expand_tilde, json_truthy,
    nonempty_env, now_iso8601, with_file_lock,
};

pub const TASK_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_STALE_AFTER_DAYS: u64 = 14;
pub const ARCHIVE_CANDIDATE_DAYS: i64 = 30;
pub const UNAVAILABLE_BRIEF_PLACEHOLDER: &str =
    "(取得不能: T3 state DB から初回ユーザーメッセージを取得できませんでした)";

fn default_schema_version() -> u32 {
    TASK_SCHEMA_VERSION
}

fn default_stale_after_days() -> u64 {
    DEFAULT_STALE_AFTER_DAYS
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AcceptanceItem {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub text: String,
    /// pending | pass | fail | blocked
    #[serde(default = "default_acceptance_status")]
    pub status: String,
    #[serde(default)]
    pub evidence: String,
}

fn default_acceptance_status() -> String {
    "pending".to_string()
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TaskRecord {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub project: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub project_id: String,
    #[serde(default = "default_task_status")]
    pub status: String,
    /// "manual" (default) | "t3"
    #[serde(default = "default_task_source")]
    pub source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    pub created_at: String,
    pub updated_at: String,
    pub last_activity_at: String,
    #[serde(default)]
    pub closed_at: Option<String>,
    #[serde(default)]
    pub archived_at: Option<String>,
    #[serde(default = "default_stale_after_days")]
    pub stale_after_days: u64,
    #[serde(default)]
    pub thread_ids: Vec<String>,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub acceptance: Vec<AcceptanceItem>,
    #[serde(default)]
    pub links: Vec<String>,
    /// Legacy compatibility fields carried over from todo.json.
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub note: String,
    /// Last T3 updatedAt observed by `task sync` (used for idempotent delta detection).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub t3_synced_updated_at: Option<String>,
    /// Last mapped status observed from T3 by `task sync`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub t3_synced_status: Option<String>,
}

fn default_task_status() -> String {
    "backlog".to_string()
}

pub fn default_task_source() -> String {
    "manual".to_string()
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    pub path: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub verified_at: String,
    /// pass | fail | unverified | blocked
    pub verdict: String,
    #[serde(default)]
    pub note: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
    pub timestamp: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Computed {
    pub stale: bool,
    pub archived: bool,
    pub archive_candidate: bool,
    pub stale_after_days: u64,
    pub age_seconds: Option<i64>,
    pub default_visible: bool,
}

pub fn valid_task_status(status: &str) -> bool {
    matches!(
        status,
        "backlog" | "active" | "waiting" | "blocked" | "done" | "archived"
    )
}

pub fn valid_verdict(verdict: &str) -> bool {
    matches!(verdict, "pass" | "fail" | "unverified" | "blocked")
}

pub fn validate_task_id(id: &str) -> Result<(), String> {
    let id = id.trim();
    if id.is_empty() {
        return Err("task id must not be empty".to_string());
    }
    if id == "." || id == ".." || id.contains('/') || id.contains('\\') {
        return Err(format!("invalid task id '{id}' (path separators not allowed)"));
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(format!(
            "invalid task id '{id}' (allowed: ASCII alphanumeric, '-', '_', '.')"
        ));
    }
    Ok(())
}

pub fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn default_tasks_dir() -> PathBuf {
    let xdg = nonempty_env("XDG_DATA_HOME")
        .map(|v| PathBuf::from(expand_tilde(&v)))
        .unwrap_or_else(|| home_dir().join(".local/share"));
    xdg.join("muse-ops/tasks")
}

pub fn resolve_tasks_dir(cli: Option<&str>) -> PathBuf {
    if let Some(v) = cli.filter(|s| !s.is_empty()) {
        return expand_tilde(v);
    }
    if let Some(v) = nonempty_env("MUSE_OPS_TASKS_DIR") {
        return expand_tilde(&v);
    }
    default_tasks_dir()
}

pub fn default_t3_db_path() -> PathBuf {
    home_dir().join(".t3/userdata/statev2.sqlite")
}

pub fn resolve_t3_db_path(cli: Option<&str>) -> PathBuf {
    if let Some(v) = cli.filter(|s| !s.trim().is_empty()) {
        return expand_tilde(v.trim());
    }
    if let Some(v) = nonempty_env("T3_DB_PATH") {
        return expand_tilde(&v);
    }
    default_t3_db_path()
}

/// Auto-sync from T3 state DB when `--no-sync` is false and either `--t3-db` /
/// `T3_DB_PATH` is explicitly configured or `--tasks-dir` / `MUSE_OPS_TASKS_DIR`
/// is not isolated (preventing global `~/.t3/userdata/statev2.sqlite` from
/// leaking into an isolated custom `--tasks-dir`).
pub fn should_auto_sync_t3(
    t3_db_cli: Option<&str>,
    tasks_dir_cli: Option<&str>,
    no_sync: bool,
) -> bool {
    if no_sync {
        return false;
    }
    let explicit_db = t3_db_cli
        .filter(|s| !s.trim().is_empty())
        .is_some()
        || nonempty_env("T3_DB_PATH").is_some();
    if explicit_db {
        return true;
    }
    let explicit_tasks = tasks_dir_cli
        .filter(|s| !s.trim().is_empty())
        .is_some()
        || nonempty_env("MUSE_OPS_TASKS_DIR").is_some();
    !explicit_tasks
}

pub fn compute(task: &TaskRecord, now: i64, stale_days_override: Option<u64>) -> Computed {
    compute_with_mtime(task, now, stale_days_override, None)
}

pub fn compute_with_mtime(
    task: &TaskRecord,
    now: i64,
    stale_days_override: Option<u64>,
    file_mtime_epoch: Option<i64>,
) -> Computed {
    let stale_days = stale_days_override
        .filter(|&v| v > 0)
        .unwrap_or_else(|| {
            if task.stale_after_days == 0 {
                DEFAULT_STALE_AFTER_DAYS
            } else {
                task.stale_after_days
            }
        });
    let updated_epoch = parse_rfc3339_epoch(&task.updated_at).or(file_mtime_epoch);
    let age = updated_epoch.map(|ts| (now - ts).max(0));
    let archived = task.status == "archived" || task.archived_at.is_some();
    let archive_candidate = !archived
        && task.status == "done"
        && age
            .map(|a| a > ARCHIVE_CANDIDATE_DAYS * 86_400)
            .unwrap_or(false);
    let stale = !archived
        && task.status != "done"
        && age
            .map(|a| a >= (stale_days as i64) * 86_400)
            .unwrap_or(false);
    let default_visible = !archived && !stale && !archive_candidate;
    Computed {
        stale,
        archived,
        archive_candidate,
        stale_after_days: stale_days,
        age_seconds: age,
        default_visible,
    }
}

pub fn file_mtime_epoch(path: &Path) -> Option<i64> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
}

fn generate_task_id(tasks_dir: &Path) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut attempt = 0u32;
    loop {
        let candidate = format!("task-{:x}{:x}", nanos as u64, attempt);
        if !tasks_dir.join(&candidate).exists() {
            return candidate;
        }
        attempt += 1;
    }
}

/// Atomically write `content` to `path` via a temp file + rename, mode 0600 (`0700` parent dir).
pub fn atomic_write(path: &Path, content: &[u8]) -> Result<(), String> {
    atomic_write_0600(path, content)
}

pub fn store_lock_path(tasks_dir: &Path) -> PathBuf {
    tasks_dir.join(".store.lock")
}

pub fn with_task_lock<T, F>(tasks_dir: &Path, id: &str, f: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String>,
{
    let path = task_json_path(tasks_dir, id)?;
    with_file_lock(&path, f)
}

pub fn task_dir(tasks_dir: &Path, id: &str) -> Result<PathBuf, String> {
    validate_task_id(id)?;
    Ok(tasks_dir.join(id.trim()))
}

fn task_json_path(tasks_dir: &Path, id: &str) -> Result<PathBuf, String> {
    Ok(task_dir(tasks_dir, id)?.join("task.json"))
}

pub fn brief_path(tasks_dir: &Path, id: &str) -> Result<PathBuf, String> {
    Ok(task_dir(tasks_dir, id)?.join("brief.md"))
}

pub fn log_path(tasks_dir: &Path, id: &str) -> Result<PathBuf, String> {
    Ok(task_dir(tasks_dir, id)?.join("log.jsonl"))
}

pub fn artifacts_path(tasks_dir: &Path, id: &str) -> Result<PathBuf, String> {
    Ok(task_dir(tasks_dir, id)?.join("artifacts.json"))
}

pub fn save_task(tasks_dir: &Path, task: &TaskRecord) -> Result<(), String> {
    validate_task_id(&task.id)?;
    let path = task_json_path(tasks_dir, &task.id)?;
    let mut to_save = task.clone();
    // Enforce createdAt immutability whenever task.json already exists on disk.
    if path.is_file() {
        if let Ok(existing_text) = fs::read_to_string(&path) {
            if let Ok(existing_val) = serde_json::from_str::<Value>(&existing_text) {
                if let Some(orig_created) = existing_val
                    .get("createdAt")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    to_save.created_at = orig_created.to_string();
                }
            }
        }
    }
    let mut json = serde_json::to_string_pretty(&to_save)
        .map_err(|e| format!("failed to serialize task: {e}"))?;
    json.push('\n');
    atomic_write(&path, json.as_bytes())
}

pub fn load_task(tasks_dir: &Path, id: &str) -> Result<TaskRecord, String> {
    let path = task_json_path(tasks_dir, id)?;
    if !path.exists() {
        return Err(format!("task '{}' not found", id.trim()));
    }
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let task: TaskRecord = serde_json::from_str(&text)
        .map_err(|e| format!("invalid task JSON in {}: {e}", path.display()))?;
    Ok(task)
}

pub fn load_all(tasks_dir: &Path) -> Result<Vec<TaskRecord>, String> {
    if !tasks_dir.exists() {
        return Ok(Vec::new());
    }
    let entries = fs::read_dir(tasks_dir)
        .map_err(|e| format!("failed to read {}: {e}", tasks_dir.display()))?;
    let mut tasks = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let path = dir.join("task.json");
        if !path.is_file() {
            continue;
        }
        let text = fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        let task: TaskRecord = serde_json::from_str(&text)
            .map_err(|e| format!("invalid task JSON in {}: {e}", path.display()))?;
        tasks.push(task);
    }
    tasks.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(tasks)
}

pub fn load_artifacts(tasks_dir: &Path, id: &str) -> Result<Vec<Artifact>, String> {
    let path = artifacts_path(tasks_dir, id)?;
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(&text)
        .map_err(|e| format!("invalid artifacts JSON in {}: {e}", path.display()))
}

pub fn save_artifacts(tasks_dir: &Path, id: &str, artifacts: &[Artifact]) -> Result<(), String> {
    let path = artifacts_path(tasks_dir, id)?;
    let mut json = serde_json::to_string_pretty(artifacts)
        .map_err(|e| format!("failed to serialize artifacts: {e}"))?;
    json.push('\n');
    atomic_write(&path, json.as_bytes())
}

pub fn append_log(tasks_dir: &Path, id: &str, entry: &LogEntry) -> Result<(), String> {
    let path = log_path(tasks_dir, id)?;
    let mut line = serde_json::to_string(entry)
        .map_err(|e| format!("failed to serialize log entry: {e}"))?;
    line.push('\n');
    append_locked_0600(&path, line.as_bytes())
}

pub fn load_log(tasks_dir: &Path, id: &str) -> Result<Vec<LogEntry>, String> {
    let path = log_path(tasks_dir, id)?;
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let mut entries = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let entry: LogEntry = serde_json::from_str(trimmed)
            .map_err(|e| format!("invalid log JSON at {}:{}: {e}", path.display(), idx + 1))?;
        entries.push(entry);
    }
    Ok(entries)
}

pub fn render_brief(task: &TaskRecord, original_brief: &str) -> String {
    let empty_section_marker = if task.source == "t3" {
        "(未抽出)\n"
    } else {
        "(なし)\n"
    };
    let mut out = String::new();
    out.push_str(&format!("# {}\n\n", task.title));
    out.push_str(&format!("- id: `{}`\n", task.id));
    out.push_str(&format!("- source: `{}`\n", task.source));
    out.push_str(&format!("- project: `{}`\n", task.project));
    out.push_str(&format!("- status: `{}`\n", task.status));
    if !task.model.trim().is_empty() {
        out.push_str(&format!("- model: `{}`\n", task.model));
    }
    if !task.thread_ids.is_empty() {
        out.push_str(&format!("- threadIds: `{}`\n", task.thread_ids.join("`, `")));
    }
    out.push_str(&format!("- createdAt: {}\n", task.created_at));
    out.push_str("\n## 依頼・背景\n\n");
    if original_brief.trim().is_empty() {
        if task.source == "t3" {
            out.push_str(UNAVAILABLE_BRIEF_PLACEHOLDER);
            out.push('\n');
        } else {
            out.push_str("(未記入)\n");
        }
    } else {
        out.push_str(original_brief.trim());
        out.push('\n');
    }
    out.push_str("\n## 制約・禁止事項\n\n");
    if task.constraints.is_empty() {
        out.push_str(empty_section_marker);
    } else {
        for c in &task.constraints {
            out.push_str(&format!("- {c}\n"));
        }
    }
    out.push_str("\n## 受入条件\n\n");
    if task.acceptance.is_empty() {
        out.push_str(empty_section_marker);
    } else {
        for a in &task.acceptance {
            let ev = if a.evidence.trim().is_empty() {
                String::new()
            } else {
                format!(" — evidence: {}", a.evidence)
            };
            out.push_str(&format!("- [{}] `{}` {} ({}){}\n", a.status, a.id, a.text, a.status, ev));
        }
    }
    if !task.links.is_empty() {
        out.push_str("\n## リンク\n\n");
        for l in &task.links {
            out.push_str(&format!("- {l}\n"));
        }
    }
    out
}

fn extract_brief_body(existing_markdown: &str) -> Option<String> {
    let marker = "## 依頼・背景\n";
    let start = existing_markdown.find(marker)? + marker.len();
    let rest = &existing_markdown[start..];
    let end = rest.rfind("\n## 制約・禁止事項\n").unwrap_or(rest.len());
    let body = rest[..end].trim();
    if body == "(未記入)" {
        Some(String::new())
    } else {
        Some(body.to_string())
    }
}

fn refresh_rendered_brief(tasks_dir: &Path, task: &TaskRecord) -> Result<(), String> {
    let bp = brief_path(tasks_dir, &task.id)?;
    if !bp.is_file() {
        return Ok(());
    }
    let existing = fs::read_to_string(&bp)
        .map_err(|e| format!("failed to read {}: {e}", bp.display()))?;
    if let Some(body) = extract_brief_body(&existing) {
        let updated = render_brief(task, &body);
        atomic_write(&bp, updated.as_bytes())?;
    }
    Ok(())
}

fn write_new_task_files(
    tasks_dir: &Path,
    task: &TaskRecord,
    original_brief: &str,
) -> Result<(), String> {
    validate_task_id(&task.id)?;
    let dir = task_dir(tasks_dir, &task.id)?;
    if dir.exists() {
        return Err(format!("task id '{}' already exists", task.id));
    }
    ensure_private_dir(tasks_dir)?;
    ensure_private_dir(&dir)?;
    save_task(tasks_dir, task)?;
    let brief = render_brief(task, original_brief);
    atomic_write(&brief_path(tasks_dir, &task.id)?, brief.as_bytes())?;
    atomic_write(&artifacts_path(tasks_dir, &task.id)?, b"[]\n")?;
    let log_file = log_path(tasks_dir, &task.id)?;
    atomic_write(&log_file, b"")?;
    append_log(
        tasks_dir,
        &task.id,
        &LogEntry {
            timestamp: task.created_at.clone(),
            kind: "created".to_string(),
            message: format!("task created (status={})", task.status),
            thread_id: None,
            details: None,
        },
    )?;
    Ok(())
}

pub struct NewTaskInput {
    pub id: Option<String>,
    pub title: String,
    pub project: String,
    pub status: String,
    pub brief: String,
    pub acceptance: Vec<String>,
    pub constraints: Vec<String>,
    pub thread_ids: Vec<String>,
    pub links: Vec<String>,
    pub stale_after_days: Option<u64>,
    pub owner: String,
    pub note: String,
}

fn now_with_optional(now: Option<String>) -> String {
    now.unwrap_or_else(now_iso8601)
}

pub fn create_task(
    tasks_dir: &Path,
    input: NewTaskInput,
    now: Option<String>,
) -> Result<TaskRecord, String> {
    let title = input.title.trim().to_string();
    if title.is_empty() {
        return Err("title must not be empty".to_string());
    }
    let status = input.status.trim().to_string();
    if !valid_task_status(&status) {
        return Err(format!(
            "invalid status '{status}' (expected backlog|active|waiting|blocked|done|archived)"
        ));
    }
    with_file_lock(&store_lock_path(tasks_dir), || {
        let id = match input.id {
            Some(v) if !v.trim().is_empty() => {
                validate_task_id(&v)?;
                v.trim().to_string()
            }
            _ => generate_task_id(tasks_dir),
        };
        let dir = task_dir(tasks_dir, &id)?;
        if dir.exists() {
            return Err(format!("task id '{id}' already exists"));
        }
        let ts = now_with_optional(now);
        let acceptance = input
            .acceptance
            .into_iter()
            .enumerate()
            .filter(|(_, text)| !text.trim().is_empty())
            .map(|(idx, text)| AcceptanceItem {
                id: format!("ac-{}", idx + 1),
                text: text.trim().to_string(),
                status: "pending".to_string(),
                evidence: String::new(),
            })
            .collect();
        let task = TaskRecord {
            schema_version: TASK_SCHEMA_VERSION,
            id,
            title,
            project: if input.project.trim().is_empty() {
                "general".to_string()
            } else {
                input.project.trim().to_string()
            },
            project_id: String::new(),
            status: status.clone(),
            source: default_task_source(),
            model: String::new(),
            created_at: ts.clone(),
            updated_at: ts.clone(),
            last_activity_at: ts.clone(),
            closed_at: if status == "done" { Some(ts.clone()) } else { None },
            archived_at: if status == "archived" { Some(ts.clone()) } else { None },
            stale_after_days: input
                .stale_after_days
                .filter(|&v| v > 0)
                .unwrap_or(DEFAULT_STALE_AFTER_DAYS),
            thread_ids: input
                .thread_ids
                .into_iter()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .collect(),
            constraints: input
                .constraints
                .into_iter()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .collect(),
            acceptance,
            links: input
                .links
                .into_iter()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .collect(),
            owner: input.owner.trim().to_string(),
            note: input.note.trim().to_string(),
            t3_synced_updated_at: None,
            t3_synced_status: None,
        };
        write_new_task_files(tasks_dir, &task, &input.brief)?;
        Ok(task)
    })
}

pub fn touch_task(
    tasks_dir: &Path,
    id: &str,
    kind: &str,
    message: &str,
    details: Option<Value>,
) -> Result<TaskRecord, String> {
    if !task_json_path(tasks_dir, id)?.exists() {
        return Err(format!("task '{}' not found", id.trim()));
    }
    with_task_lock(tasks_dir, id, || {
        let mut task = load_task(tasks_dir, id)?;
        let now = now_iso8601();
        task.updated_at = now.clone();
        task.last_activity_at = now.clone();
        save_task(tasks_dir, &task)?;
        refresh_rendered_brief(tasks_dir, &task)?;
        append_log(
            tasks_dir,
            &task.id,
            &LogEntry {
                timestamp: now,
                kind: kind.to_string(),
                message: message.to_string(),
                thread_id: None,
                details,
            },
        )?;
        Ok(task)
    })
}

pub fn append_note(tasks_dir: &Path, id: &str, text: &str) -> Result<TaskRecord, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("note text must not be empty".to_string());
    }
    if !task_json_path(tasks_dir, id)?.exists() {
        return Err(format!("task '{}' not found", id.trim()));
    }
    with_task_lock(tasks_dir, id, || {
        let mut task = load_task(tasks_dir, id)?;
        let now = now_iso8601();
        task.updated_at = now.clone();
        task.last_activity_at = now.clone();
        task.note = text.to_string();
        save_task(tasks_dir, &task)?;
        refresh_rendered_brief(tasks_dir, &task)?;
        append_log(
            tasks_dir,
            &task.id,
            &LogEntry {
                timestamp: now,
                kind: "note".to_string(),
                message: text.to_string(),
                thread_id: None,
                details: None,
            },
        )?;
        Ok(task)
    })
}

pub fn file_sha256_and_size(path: &Path) -> Result<(u64, String), String> {
    let bytes = fs::read(path).map_err(|e| format!("failed to read artifact {}: {e}", path.display()))?;
    let digest = Sha256::digest(&bytes);
    Ok((bytes.len() as u64, hex::encode(digest)))
}

pub struct VerifyInput {
    pub id: String,
    pub path: String,
    pub verdict: String,
    pub note: String,
    pub acceptance_id: Option<String>,
    pub evidence: Option<String>,
    pub sha256_override: Option<String>,
    pub size_override: Option<u64>,
}

pub fn verify_task(tasks_dir: &Path, input: VerifyInput) -> Result<(TaskRecord, Artifact), String> {
    let verdict = input.verdict.trim().to_string();
    if !valid_verdict(&verdict) {
        return Err(format!(
            "invalid verdict '{verdict}' (expected pass|fail|unverified|blocked)"
        ));
    }
    let path_text = input.path.trim().to_string();
    if path_text.is_empty() {
        return Err("artifact path must not be empty".to_string());
    }
    if !task_json_path(tasks_dir, &input.id)?.exists() {
        return Err(format!("task '{}' not found", input.id.trim()));
    }
    with_task_lock(tasks_dir, &input.id, || {
        let mut task = load_task(tasks_dir, &input.id)?;
        let now = now_iso8601();
        let resolved = expand_tilde(&path_text);
        let (size_bytes, sha256) = if resolved.is_file() {
            let (size, sha) = file_sha256_and_size(&resolved)?;
            (
                input.size_override.unwrap_or(size),
                input.sha256_override.unwrap_or(sha),
            )
        } else {
            if verdict == "pass" && input.sha256_override.is_none() && input.size_override.is_none() {
                return Err(format!(
                    "artifact path '{}' does not exist (cannot verify pass without a real file)",
                    path_text
                ));
            }
            (
                input.size_override.unwrap_or(0),
                input.sha256_override.unwrap_or_default(),
            )
        };
        let artifact = Artifact {
            path: path_text.clone(),
            size_bytes,
            sha256,
            verified_at: now.clone(),
            verdict: verdict.clone(),
            note: input.note.trim().to_string(),
        };
        let mut artifacts = load_artifacts(tasks_dir, &task.id)?;
        artifacts.push(artifact.clone());
        save_artifacts(tasks_dir, &task.id, &artifacts)?;
        task.updated_at = now.clone();
        task.last_activity_at = now.clone();
        if let Some(ac_id) = input.acceptance_id.as_deref().filter(|v| !v.trim().is_empty()) {
            let ac = task
                .acceptance
                .iter_mut()
                .find(|a| a.id == ac_id.trim())
                .ok_or_else(|| format!("acceptance item '{ac_id}' not found"))?;
            ac.status = verdict.clone();
            if let Some(ev) = input.evidence.as_deref().filter(|v| !v.trim().is_empty()) {
                ac.evidence = ev.trim().to_string();
            } else {
                ac.evidence = format!("{} ({} artifact)", path_text, verdict);
            }
        }
        save_task(tasks_dir, &task)?;
        refresh_rendered_brief(tasks_dir, &task)?;
        append_log(
            tasks_dir,
            &task.id,
            &LogEntry {
                timestamp: now,
                kind: "verify".to_string(),
                message: if input.note.trim().is_empty() {
                    format!("verify {verdict}: {path_text}")
                } else {
                    format!("verify {verdict}: {path_text} — {}", input.note.trim())
                },
                thread_id: None,
                details: Some(serde_json::json!({
                    "path": artifact.path,
                    "sizeBytes": artifact.size_bytes,
                    "sha256": artifact.sha256,
                    "verdict": artifact.verdict,
                    "acceptanceId": input.acceptance_id,
                })),
            },
        )?;
        Ok((task, artifact))
    })
}

pub fn archive_task(tasks_dir: &Path, id: &str) -> Result<TaskRecord, String> {
    if !task_json_path(tasks_dir, id)?.exists() {
        return Err(format!("task '{}' not found", id.trim()));
    }
    with_task_lock(tasks_dir, id, || {
        let mut task = load_task(tasks_dir, id)?;
        let now = now_iso8601();
        task.status = "archived".to_string();
        task.archived_at = Some(now.clone());
        if task.closed_at.is_none() {
            task.closed_at = Some(now.clone());
        }
        task.updated_at = now.clone();
        task.last_activity_at = now.clone();
        save_task(tasks_dir, &task)?;
        refresh_rendered_brief(tasks_dir, &task)?;
        append_log(
            tasks_dir,
            &task.id,
            &LogEntry {
                timestamp: now,
                kind: "archived".to_string(),
                message: "task archived".to_string(),
                thread_id: None,
                details: None,
            },
        )?;
        Ok(task)
    })
}

#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct MigrationReport {
    pub tasks_dir: String,
    pub legacy_file: Option<String>,
    pub backup_path: Option<String>,
    pub migrated: Vec<String>,
    pub skipped: Vec<String>,
}

fn backup_file(path: &Path) -> Result<PathBuf, String> {
    let raw = now_iso8601();
    let stamp: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(15)
        .collect();
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "todo.json".to_string());
    let mut attempt = 0u32;
    loop {
        let suffix = if attempt == 0 {
            format!("bak-{stamp}")
        } else {
            format!("bak-{stamp}-{attempt}")
        };
        let candidate = path.with_file_name(format!("{file_name}.{suffix}"));
        if !candidate.exists() {
            fs::copy(path, &candidate)
                .map_err(|e| format!("failed to back up {}: {e}", path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&candidate, fs::Permissions::from_mode(0o600));
            }
            return Ok(candidate);
        }
        attempt += 1;
    }
}

/// Migrate manual tasks from legacy `todo.json` into the per-task store.
/// Existing task directories are never overwritten. The legacy file is backed
/// up before any task is written.
pub fn migrate_legacy(
    tasks_dir: &Path,
    legacy_path: &Path,
    now: Option<String>,
) -> Result<MigrationReport, String> {
    let mut report = MigrationReport {
        tasks_dir: tasks_dir.to_string_lossy().into_owned(),
        legacy_file: Some(legacy_path.to_string_lossy().into_owned()),
        ..Default::default()
    };
    if !legacy_path.exists() {
        return Ok(report);
    }
    let _guard = crate::util::acquire_file_lock(&store_lock_path(tasks_dir))?;
    let manual = load_manual_store(legacy_path)?;
    let mut pending: Vec<(crate::todo::Task, String)> = Vec::new();
    for legacy in manual.tasks {
        if legacy.id.trim().is_empty() {
            return Err("legacy task with empty id cannot be migrated safely".to_string());
        }
        validate_task_id(&legacy.id)?;
        if tasks_dir.join(legacy.id.trim()).join("task.json").exists() {
            report.skipped.push(legacy.id);
            continue;
        }
        let ts = if legacy.updated_at.trim().is_empty() {
            now_with_optional(now.clone())
        } else {
            legacy.updated_at.clone()
        };
        pending.push((legacy, ts));
    }
    if pending.is_empty() {
        return Ok(report);
    }
    report.backup_path = Some(backup_file(legacy_path)?.to_string_lossy().into_owned());
    for (legacy, ts) in pending {
        let id = legacy.id.trim().to_string();
        let status = if crate::todo::valid_manual_status(&legacy.status) {
            legacy.status.trim().to_string()
        } else if valid_task_status(&legacy.status) {
            legacy.status.trim().to_string()
        } else {
            "backlog".to_string()
        };
        let project = if legacy.project.trim().is_empty() {
            "general".to_string()
        } else {
            legacy.project.trim().to_string()
        };
        let links = if legacy.link.trim().is_empty() {
            Vec::new()
        } else {
            vec![legacy.link.trim().to_string()]
        };
        let brief = format!(
            "レガシー todo.json から移行しました（元の note を保持）。\n\n{}",
            if legacy.note.trim().is_empty() {
                "(note なし)"
            } else {
                legacy.note.trim()
            }
        );
        let acceptance = Vec::new();
        let task = TaskRecord {
            schema_version: TASK_SCHEMA_VERSION,
            id: id.clone(),
            title: if legacy.title.trim().is_empty() {
                id.clone()
            } else {
                legacy.title.trim().to_string()
            },
            project,
            project_id: String::new(),
            status: status.clone(),
            source: default_task_source(),
            model: String::new(),
            created_at: ts.clone(),
            updated_at: ts.clone(),
            last_activity_at: ts.clone(),
            closed_at: if status == "done" { Some(ts.clone()) } else { None },
            archived_at: None,
            stale_after_days: DEFAULT_STALE_AFTER_DAYS,
            thread_ids: Vec::new(),
            constraints: Vec::new(),
            acceptance,
            links,
            owner: legacy.owner.clone(),
            note: legacy.note.clone(),
            t3_synced_updated_at: None,
            t3_synced_status: None,
        };
        // Persist with original timestamp, then append migration log.
        let dir = task_dir(tasks_dir, &id)?;
        ensure_private_dir(tasks_dir)?;
        ensure_private_dir(&dir)?;
        save_task(tasks_dir, &task)?;
        atomic_write(
            &brief_path(tasks_dir, &id)?,
            render_brief(&task, &brief).as_bytes(),
        )?;
        atomic_write(&artifacts_path(tasks_dir, &id)?, b"[]\n")?;
        atomic_write(&log_path(tasks_dir, &id)?, b"")?;
        append_log(
            tasks_dir,
            &id,
            &LogEntry {
                timestamp: task.created_at.clone(),
                kind: "migrated".to_string(),
                message: format!(
                    "migrated from legacy todo.json (legacy updatedAt={})",
                    task.updated_at
                ),
                thread_id: None,
                details: None,
            },
        )?;
        report.migrated.push(id);
    }
    Ok(report)
}

#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct SyncReport {
    pub tasks_dir: String,
    pub t3_db: String,
    pub dry_run: bool,
    pub scanned_top_level: usize,
    pub skipped_subagents: usize,
    pub skipped_deleted: usize,
    pub created: Vec<String>,
    pub updated: Vec<String>,
    pub unchanged: Vec<String>,
    pub linked_manual: Vec<String>,
}

#[derive(Clone, Debug)]
struct T3MainThread {
    thread_id: String,
    project_id: String,
    project: String,
    title: String,
    model: String,
    link: Option<String>,
    raw_status: String,
    mapped_status: String,
    created_at: String,
    updated_at: String,
    settled_at: Option<String>,
    archived_at: Option<String>,
    latest_run_completed_at: Option<String>,
    first_user_message: Option<String>,
}

struct T3DbScan {
    threads: Vec<T3MainThread>,
    skipped_subagents: usize,
    skipped_deleted: usize,
}

/// Deterministic, collision-free, valid task ID for a T3 thread ID.
/// Uses a short sanitized prefix hint + 12-hex SHA-256 of the exact `thread_id`.
pub fn task_id_for_thread(thread_id: &str) -> String {
    let raw = thread_id.trim();
    let digest = Sha256::digest(raw.as_bytes());
    let hash12 = hex::encode(&digest[..6]);
    let stripped = raw
        .strip_prefix("mcp:launch:")
        .or_else(|| raw.strip_prefix("mcp:"))
        .unwrap_or(raw);
    let hint: String = stripped
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if hint.is_empty() {
        format!("t3-{hash12}")
    } else {
        format!("t3-{hint}-{hash12}")
    }
}

/// Explicit T3 thread state -> muse-ops task status mapping:
/// - settled / archived -> `archived`
/// - waiting / approval / user_input / snoozed -> `waiting`
/// - running / starting / queued / preparing -> `active`
/// - failed / interrupted / cancelled / rolled_back / error -> `blocked`
/// - completed -> `done`
/// - idle / no run yet -> `backlog`
pub fn map_t3_thread_status(
    raw_status: &str,
    settled: bool,
    archived: bool,
    waiting: bool,
) -> &'static str {
    if archived || settled {
        return "archived";
    }
    let s = raw_status.trim().to_ascii_lowercase();
    if waiting
        || matches!(
            s.as_str(),
            "waiting"
                | "waiting_for_input"
                | "approval"
                | "pending_approval"
                | "awaiting_approval"
                | "paused"
                | "held"
        )
    {
        return "waiting";
    }
    if matches!(
        s.as_str(),
        "running" | "starting" | "queued" | "preparing" | "in_progress" | "active"
    ) {
        return "active";
    }
    if matches!(
        s.as_str(),
        "failed"
            | "error"
            | "errored"
            | "interrupted"
            | "cancelled"
            | "canceled"
            | "rolled_back"
            | "blocked"
    ) {
        return "blocked";
    }
    if matches!(s.as_str(), "completed" | "succeeded" | "done") {
        return "done";
    }
    "backlog"
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum BriefSectionKind {
    Constraints,
    Acceptance,
}

fn parse_markdown_heading(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim_start();
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some((hashes, rest.trim()))
}

fn classify_brief_heading(title: &str) -> Option<BriefSectionKind> {
    let lower = title.to_ascii_lowercase();
    if title.contains("受入条件")
        || title.contains("受け入れ条件")
        || title.contains("完了条件")
        || title.contains("合格条件")
        || title.contains("達成条件")
        || lower.contains("acceptance criteria")
        || lower.contains("definition of done")
        || lower == "acceptance"
    {
        return Some(BriefSectionKind::Acceptance);
    }
    if title.contains("絶対禁止")
        || title.contains("禁止事項")
        || title.contains("制約")
        || title.contains("禁止")
        || title.contains("やってはいけない")
        || lower.contains("constraints")
        || lower.contains("prohibitions")
        || lower.contains("guardrails")
        || lower.contains("non-goals")
    {
        return Some(BriefSectionKind::Constraints);
    }
    None
}

fn strip_list_item_prefix(line: &str) -> Option<&str> {
    let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 3 || line.starts_with('\t') {
        return None;
    }
    let trimmed = &line[leading_spaces..];
    let after_bullet = if let Some(r) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
    {
        r
    } else {
        let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits == 0 {
            return None;
        }
        let rest = &trimmed[digits..];
        rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") "))?
    };
    let after_box = after_bullet
        .trim_start()
        .strip_prefix("[ ] ")
        .or_else(|| after_bullet.trim_start().strip_prefix("[x] "))
        .or_else(|| after_bullet.trim_start().strip_prefix("[X] "))
        .or_else(|| after_bullet.trim_start().strip_prefix("[-] "))
        .unwrap_or(after_bullet);
    let item = after_box.trim();
    if item.is_empty() {
        None
    } else {
        Some(item)
    }
}

/// Conservatively extract explicit constraints and acceptance criteria from
/// structured Markdown headings in the initial user request. Never fabricates
/// items when no structured sections exist.
pub fn extract_structured_brief(text: &str) -> (Vec<String>, Vec<String>) {
    let mut constraints = Vec::new();
    let mut acceptance = Vec::new();
    let mut in_fence = false;
    let mut active_section: Option<(usize, BriefSectionKind)> = None;

    for line in text.lines() {
        let trimmed_start = line.trim_start();
        if trimmed_start.starts_with("```") || trimmed_start.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if let Some((level, heading_title)) = parse_markdown_heading(line) {
            if let Some(kind) = classify_brief_heading(heading_title) {
                active_section = Some((level, kind));
            } else if let Some((sec_level, _)) = active_section {
                if level <= sec_level {
                    active_section = None;
                }
            }
            continue;
        }
        let Some((_, kind)) = active_section else {
            continue;
        };
        if let Some(item) = strip_list_item_prefix(line) {
            let target = match kind {
                BriefSectionKind::Constraints => &mut constraints,
                BriefSectionKind::Acceptance => &mut acceptance,
            };
            if !target.iter().any(|existing| existing == item) {
                target.push(item.to_string());
            }
        }
    }
    (constraints, acceptance)
}

fn parse_rfc3339_nanos(input: &str) -> Option<i128> {
    let secs = parse_rfc3339_epoch(input)? as i128;
    let s = input.trim();
    let sep = s.find('T').or_else(|| s.find('t')).or_else(|| s.find(' '))?;
    let rest = &s[sep + 1..];
    let time_part = if let Some(stripped) = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z'))
    {
        stripped
    } else if let Some(pos) = rest.rfind(|c| c == '+' || c == '-') {
        &rest[..pos]
    } else {
        rest
    };
    let nanos: i128 = if let Some((_, frac)) = time_part.split_once('.') {
        let digits: String = frac
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .take(9)
            .collect();
        if digits.is_empty() {
            0
        } else {
            let padded = format!("{digits:0<9}");
            padded.parse::<i128>().unwrap_or(0)
        }
    } else {
        0
    };
    Some(secs * 1_000_000_000 + nanos)
}

fn max_timestamp(existing: &str, incoming: &str) -> String {
    if existing.trim().is_empty() {
        return incoming.to_string();
    }
    if incoming.trim().is_empty() {
        return existing.to_string();
    }
    match (parse_rfc3339_nanos(existing), parse_rfc3339_nanos(incoming)) {
        (Some(e), Some(i)) => {
            if i >= e {
                incoming.to_string()
            } else {
                existing.to_string()
            }
        }
        (None, Some(_)) => incoming.to_string(),
        _ => existing.to_string(),
    }
}

fn percent_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        [name],
        |_| Ok(()),
    )
    .is_ok()
}

fn is_subagent_thread(
    thread_id: &str,
    payload: &Value,
    subagent_child_ids: &HashSet<String>,
) -> bool {
    if thread_id.starts_with("thread:subagent:") || thread_id.starts_with("thread:delegated-task:")
    {
        return true;
    }
    if subagent_child_ids.contains(thread_id) {
        return true;
    }
    if payload
        .get("parentThreadId")
        .and_then(Value::as_str)
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
    {
        return true;
    }
    if let Some(lineage) = payload.get("lineage") {
        if lineage
            .get("parentThreadId")
            .and_then(Value::as_str)
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
        {
            return true;
        }
        if lineage
            .get("relationshipToParent")
            .and_then(Value::as_str)
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

fn is_generic_project_title(title: &str) -> bool {
    let lower = title.trim().to_ascii_lowercase();
    lower.is_empty()
        || matches!(
            lower.as_str(),
            "project" | "projects" | "no project" | "workspace" | "default"
        )
}

fn resolve_thread_project(
    project_id: &str,
    worktree_path: Option<&str>,
    projects: &HashMap<String, (String, String)>,
    folder_repos: &HashMap<String, String>,
) -> String {
    let proj_entry = projects.get(project_id);
    let proj_title = proj_entry.map(|(t, _)| t.trim()).unwrap_or("");
    if let Some(wt) = worktree_path.map(str::trim).filter(|s| !s.is_empty()) {
        if is_generic_project_title(proj_title) {
            if let Some(repo_name) = folder_repos.get(wt) {
                if !repo_name.trim().is_empty() {
                    return repo_name.trim().to_string();
                }
            }
            if let Some((_, ws_root)) = proj_entry {
                let root_clean = ws_root.trim().trim_end_matches('/');
                if !root_clean.is_empty() {
                    if let Some(rel) = wt.strip_prefix(root_clean).and_then(|r| r.strip_prefix('/'))
                    {
                        if let Some(first) = rel.split('/').next().filter(|s| !s.is_empty()) {
                            return first.to_string();
                        }
                    }
                }
            }
        }
    }
    if !proj_title.is_empty() {
        return proj_title.to_string();
    }
    if !project_id.trim().is_empty() {
        return project_id.trim().to_string();
    }
    "unknown".to_string()
}

fn extract_message_text_from_payload(payload_raw: &str) -> Option<String> {
    let val: Value = serde_json::from_str(payload_raw).ok()?;
    if let Some(t) = val.get("text").and_then(Value::as_str) {
        let trimmed = t.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Some(c) = val.get("content") {
        if let Some(s) = c.as_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        if let Some(arr) = c.as_array() {
            let mut parts = Vec::new();
            for item in arr {
                if let Some(t) = item.get("text").and_then(Value::as_str) {
                    let trimmed = t.trim();
                    if !trimmed.is_empty() {
                        parts.push(trimmed.to_string());
                    }
                }
            }
            if !parts.is_empty() {
                return Some(parts.join("\n"));
            }
        }
    }
    None
}

fn query_first_user_message(
    conn: &Connection,
    has_v2_messages: bool,
    has_v1_messages: bool,
    thread_id: &str,
) -> Option<String> {
    if has_v2_messages {
        let mut stmt = conn
            .prepare(
                "SELECT payload_json FROM orchestration_v2_projection_messages
                 WHERE thread_id = ?1 AND role = 'user'
                 ORDER BY created_at ASC, rowid ASC LIMIT 20",
            )
            .ok()?;
        let rows = stmt
            .query_map([thread_id], |r| r.get::<_, String>(0))
            .ok()?;
        for payload in rows.flatten() {
            if let Some(text) = extract_message_text_from_payload(&payload) {
                return Some(text);
            }
        }
    }
    if has_v1_messages {
        let mut stmt = conn
            .prepare(
                "SELECT text FROM projection_thread_messages
                 WHERE thread_id = ?1 AND role = 'user'
                 ORDER BY created_at ASC, rowid ASC LIMIT 20",
            )
            .ok()?;
        let rows = stmt
            .query_map([thread_id], |r| r.get::<_, String>(0))
            .ok()?;
        for text in rows.flatten() {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[derive(Clone, Debug)]
struct RunSnapshot {
    status: String,
    completed_at: Option<String>,
    model: String,
}

fn load_t3_top_level_threads(db_path: &Path, now: i64) -> Result<T3DbScan, String> {
    if !db_path.is_file() {
        return Err(format!("T3 state DB not found: {}", db_path.display()));
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("failed to open T3 state DB {}: {e}", db_path.display()))?;

    let has_v2_threads = table_exists(&conn, "orchestration_v2_projection_threads");
    let has_v1_threads = table_exists(&conn, "projection_threads");
    if !has_v2_threads && !has_v1_threads {
        return Err(format!(
            "T3 state DB {} has no thread projection table",
            db_path.display()
        ));
    }

    let env_id = db_path
        .parent()
        .map(|p| p.join("environment-id"))
        .and_then(|p| fs::read_to_string(p).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut projects: HashMap<String, (String, String)> = HashMap::new();
    if table_exists(&conn, "projection_projects") {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT project_id, title, workspace_root FROM projection_projects WHERE deleted_at IS NULL",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                ))
            }) {
                for row in rows.flatten() {
                    projects.insert(row.0, (row.1, row.2));
                }
            }
        }
    }

    let mut folder_repos: HashMap<String, String> = HashMap::new();
    if table_exists(&conn, "task_folders") {
        if let Ok(mut stmt) =
            conn.prepare("SELECT root, project_path, repositories_json FROM task_folders")
        {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                ))
            }) {
                for (root, project_path, repos_json) in rows.flatten() {
                    if let Ok(Value::Array(repos)) = serde_json::from_str::<Value>(&repos_json) {
                        if repos.len() == 1 {
                            let repo_name = repos[0]
                                .get("name")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .or_else(|| {
                                    repos[0]
                                        .get("repositoryPath")
                                        .and_then(Value::as_str)
                                        .and_then(|p| Path::new(p).file_name())
                                        .map(|n| n.to_string_lossy().into_owned())
                                });
                            if let Some(name) = repo_name {
                                folder_repos.insert(root.trim().to_string(), name.clone());
                                if !project_path.trim().is_empty() {
                                    folder_repos.insert(project_path.trim().to_string(), name);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let has_v2_messages = table_exists(&conn, "orchestration_v2_projection_messages");
    let has_v1_messages = table_exists(&conn, "projection_thread_messages");

    let v2_count: i64 = if has_v2_threads {
        conn.query_row(
            "SELECT COUNT(*) FROM orchestration_v2_projection_threads",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0)
    } else {
        0
    };

    if has_v2_threads && (v2_count > 0 || !has_v1_threads) {
        let mut subagent_child_ids: HashSet<String> = HashSet::new();
        let mut active_subagents_by_parent: HashMap<String, usize> = HashMap::new();
        if table_exists(&conn, "orchestration_v2_projection_subagents") {
            let query_with_completed = "SELECT thread_id, child_thread_id, status, completed_at FROM orchestration_v2_projection_subagents";
            let query_without_completed = "SELECT thread_id, child_thread_id, status, NULL FROM orchestration_v2_projection_subagents";
            let stmt_res = conn
                .prepare(query_with_completed)
                .or_else(|_| conn.prepare(query_without_completed));
            if let Ok(mut stmt) = stmt_res {
                if let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                }) {
                    for (parent_tid, cid_opt, status, completed_at) in rows.flatten() {
                        if let Some(cid) = cid_opt {
                            if !cid.trim().is_empty() {
                                subagent_child_ids.insert(cid);
                            }
                        }
                        let st = status.trim().to_ascii_lowercase();
                        let is_done = completed_at
                            .as_deref()
                            .map(|s| !s.trim().is_empty())
                            .unwrap_or(false)
                            || matches!(
                                st.as_str(),
                                "completed"
                                    | "failed"
                                    | "cancelled"
                                    | "canceled"
                                    | "interrupted"
                                    | "rolled_back"
                                    | "idle"
                            );
                        if !is_done && !parent_tid.trim().is_empty() {
                            *active_subagents_by_parent.entry(parent_tid).or_insert(0) += 1;
                        }
                    }
                }
            }
        }

        let mut latest_runs: HashMap<String, RunSnapshot> = HashMap::new();
        if table_exists(&conn, "orchestration_v2_projection_runs") {
            if let Ok(mut stmt) = conn.prepare(
                "SELECT thread_id, status, completed_at, payload_json
                 FROM orchestration_v2_projection_runs
                 ORDER BY ordinal ASC, requested_at ASC, rowid ASC",
            ) {
                if let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    ))
                }) {
                    for (tid, status, completed_at, payload_raw) in rows.flatten() {
                        let model = serde_json::from_str::<Value>(&payload_raw)
                            .ok()
                            .and_then(|v| {
                                v.get("modelSelection")
                                    .and_then(|m| m.get("model"))
                                    .and_then(Value::as_str)
                                    .or_else(|| v.get("model").and_then(Value::as_str))
                                    .map(str::to_string)
                            })
                            .unwrap_or_default();
                        latest_runs.insert(
                            tid,
                            RunSnapshot {
                                status,
                                completed_at,
                                model,
                            },
                        );
                    }
                }
            }
        }

        let mut waiting_threads: HashSet<String> = HashSet::new();
        if table_exists(&conn, "orchestration_v2_projection_runtime_requests") {
            if let Ok(mut stmt) = conn.prepare(
                "SELECT DISTINCT thread_id FROM orchestration_v2_projection_runtime_requests
                 WHERE resolved_at IS NULL
                   AND lower(status) NOT IN ('resolved', 'cancelled', 'canceled', 'completed', 'dismissed')",
            ) {
                if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                    for tid in rows.flatten() {
                        waiting_threads.insert(tid);
                    }
                }
            }
        }

        let mut stmt = conn
            .prepare(
                "SELECT thread_id, project_id, title, created_at, updated_at, archived_at, deleted_at, payload_json
                 FROM orchestration_v2_projection_threads
                 ORDER BY created_at ASC, thread_id ASC",
            )
            .map_err(|e| format!("failed to query orchestration_v2_projection_threads: {e}"))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                ))
            })
            .map_err(|e| format!("failed to read orchestration_v2_projection_threads: {e}"))?;

        let mut threads = Vec::new();
        let mut skipped_subagents = 0usize;
        let mut skipped_deleted = 0usize;

        for row in rows {
            let (tid, pid, col_title, col_created, col_updated, col_archived, col_deleted, payload_raw) =
                row.map_err(|e| format!("row decode error: {e}"))?;
            let payload: Value = serde_json::from_str(&payload_raw).unwrap_or(Value::Null);

            let is_deleted = col_deleted
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
                || payload
                    .get("deletedAt")
                    .and_then(Value::as_str)
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
            if is_deleted {
                skipped_deleted += 1;
                continue;
            }
            if is_subagent_thread(&tid, &payload, &subagent_child_ids) {
                skipped_subagents += 1;
                continue;
            }

            let title_candidate = payload
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| col_title.trim());
            let title = if title_candidate.is_empty() {
                tid.clone()
            } else {
                title_candidate.to_string()
            };

            let worktree_path = payload.get("worktreePath").and_then(Value::as_str);
            let project = resolve_thread_project(&pid, worktree_path, &projects, &folder_repos);

            let archived_at = col_archived
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    payload
                        .get("archivedAt")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                });
            let settled_at = payload
                .get("settledAt")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let settled = if payload.get("settled") == Some(&Value::Bool(true)) {
                true
            } else {
                match payload.get("settledOverride").and_then(Value::as_str) {
                    Some("settled") => true,
                    Some("unsettled") => false,
                    _ => settled_at.is_some(),
                }
            };

            let snoozed_future = payload
                .get("snoozedUntil")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339_epoch)
                .map(|until| until > now)
                .unwrap_or(false);
            let waiting = waiting_threads.contains(&tid)
                || payload.get("waitingForInput") == Some(&Value::Bool(true))
                || json_truthy(payload.get("pendingRequestCount"))
                || payload.get("blockedOnThreadWait") == Some(&Value::Bool(true))
                || payload.get("snoozed") == Some(&Value::Bool(true))
                || snoozed_future;

            let run_snap = latest_runs.get(&tid);
            let raw_status = run_snap
                .map(|r| r.status.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    payload
                        .get("status")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_default();
            let has_active_subagents = active_subagents_by_parent
                .get(&tid)
                .copied()
                .unwrap_or(0)
                > 0
                || crate::util::json_count(payload.get("pendingBackgroundTasks")) > 0;
            let mapped_status = if !settled && archived_at.is_none() && !waiting && has_active_subagents {
                "active".to_string()
            } else {
                map_t3_thread_status(&raw_status, settled, archived_at.is_some(), waiting)
                    .to_string()
            };

            let model = payload
                .get("modelSelection")
                .and_then(|m| m.get("model"))
                .and_then(Value::as_str)
                .or_else(|| payload.get("model").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    run_snap
                        .map(|r| r.model.trim().to_string())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_default();

            let link = payload
                .get("link")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    env_id.as_ref().map(|eid| {
                        format!(
                            "https://app.t3.codes/threads/{}/{}",
                            percent_encode_component(eid),
                            percent_encode_component(&tid)
                        )
                    })
                });

            let created_at = if !col_created.trim().is_empty() {
                col_created.trim().to_string()
            } else {
                payload
                    .get("createdAt")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(now_iso8601)
            };
            let updated_at = if !col_updated.trim().is_empty() {
                col_updated.trim().to_string()
            } else {
                payload
                    .get("updatedAt")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| created_at.clone())
            };

            let first_user_message =
                query_first_user_message(&conn, has_v2_messages, has_v1_messages, &tid);

            threads.push(T3MainThread {
                thread_id: tid,
                project_id: pid,
                project,
                title,
                model,
                link,
                raw_status,
                mapped_status,
                created_at,
                updated_at,
                settled_at,
                archived_at,
                latest_run_completed_at: run_snap.and_then(|r| r.completed_at.clone()),
                first_user_message,
            });
        }

        return Ok(T3DbScan {
            threads,
            skipped_subagents,
            skipped_deleted,
        });
    }

    // Legacy v1 `projection_threads` fallback
    let mut session_statuses: HashMap<String, String> = HashMap::new();
    if table_exists(&conn, "projection_thread_sessions") {
        if let Ok(mut stmt) =
            conn.prepare("SELECT thread_id, status FROM projection_thread_sessions")
        {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) {
                for (tid, st) in rows.flatten() {
                    session_statuses.insert(tid, st);
                }
            }
        }
    }

    let mut stmt = conn
        .prepare(
            "SELECT thread_id, project_id, title, worktree_path, created_at, updated_at, deleted_at,
                    archived_at, settled_override, settled_at,
                    pending_approval_count, pending_user_input_count
             FROM projection_threads
             ORDER BY created_at ASC, thread_id ASC",
        )
        .map_err(|e| format!("failed to query projection_threads: {e}"))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, Option<i64>>(10)?.unwrap_or(0),
                r.get::<_, Option<i64>>(11)?.unwrap_or(0),
            ))
        })
        .map_err(|e| format!("failed to read projection_threads: {e}"))?;

    let mut threads = Vec::new();
    let mut skipped_subagents = 0usize;
    let mut skipped_deleted = 0usize;
    let empty_set = HashSet::new();

    for row in rows {
        let (
            tid,
            pid,
            col_title,
            worktree_path,
            col_created,
            col_updated,
            col_deleted,
            col_archived,
            settled_override,
            settled_at,
            pending_approval,
            pending_input,
        ) = row.map_err(|e| format!("row decode error: {e}"))?;
        if col_deleted
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
        {
            skipped_deleted += 1;
            continue;
        }
        if is_subagent_thread(&tid, &Value::Null, &empty_set) {
            skipped_subagents += 1;
            continue;
        }
        let settled = match settled_override.as_deref() {
            Some("settled") => true,
            Some("unsettled") => false,
            _ => settled_at
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false),
        };
        let archived_at = col_archived.filter(|s| !s.trim().is_empty());
        let waiting = pending_approval > 0 || pending_input > 0;
        let raw_status = session_statuses.get(&tid).cloned().unwrap_or_default();
        let mapped_status =
            map_t3_thread_status(&raw_status, settled, archived_at.is_some(), waiting).to_string();
        let project =
            resolve_thread_project(&pid, worktree_path.as_deref(), &projects, &folder_repos);
        let link = env_id.as_ref().map(|eid| {
            format!(
                "https://app.t3.codes/threads/{}/{}",
                percent_encode_component(eid),
                percent_encode_component(&tid)
            )
        });
        let first_user_message =
            query_first_user_message(&conn, has_v2_messages, has_v1_messages, &tid);
        threads.push(T3MainThread {
            thread_id: tid.clone(),
            project_id: pid,
            project,
            title: if col_title.trim().is_empty() {
                tid
            } else {
                col_title.trim().to_string()
            },
            model: String::new(),
            link,
            raw_status,
            mapped_status,
            created_at: col_created,
            updated_at: col_updated,
            settled_at: settled_at.filter(|s| !s.trim().is_empty()),
            archived_at,
            latest_run_completed_at: None,
            first_user_message,
        });
    }

    Ok(T3DbScan {
        threads,
        skipped_subagents,
        skipped_deleted,
    })
}

/// Sync top-level main-agent T3 Code threads from `db_path` (opened strictly
/// read-only) into `tasks_dir`. Idempotent: deterministic threadId -> taskId,
/// preserves immutable `createdAt`, avoids duplicating manual tasks already
/// linked to a threadId, and does not touch unchanged task files.
pub fn sync_t3_main_threads(
    tasks_dir: &Path,
    db_path: &Path,
    dry_run: bool,
) -> Result<SyncReport, String> {
    let now = now_epoch();
    let scan = load_t3_top_level_threads(db_path, now)?;
    let _store_guard = if dry_run {
        None
    } else {
        Some(crate::util::acquire_file_lock(&store_lock_path(tasks_dir))?)
    };
    let mut report = SyncReport {
        tasks_dir: tasks_dir.to_string_lossy().into_owned(),
        t3_db: db_path.to_string_lossy().into_owned(),
        dry_run,
        scanned_top_level: scan.threads.len(),
        skipped_subagents: scan.skipped_subagents,
        skipped_deleted: scan.skipped_deleted,
        ..Default::default()
    };

    let existing_tasks = load_all(tasks_dir)?;
    let mut manual_thread_owners: HashMap<String, String> = HashMap::new();
    let mut existing_by_id: BTreeMap<String, TaskRecord> = BTreeMap::new();
    for task in existing_tasks {
        if task.source != "t3" {
            for tid in &task.thread_ids {
                manual_thread_owners
                    .entry(tid.clone())
                    .or_insert_with(|| task.id.clone());
            }
        }
        existing_by_id.insert(task.id.clone(), task);
    }

    for t in scan.threads {
        if let Some(manual_id) = manual_thread_owners.get(&t.thread_id) {
            if !report.linked_manual.iter().any(|x| x == manual_id) {
                report.linked_manual.push(manual_id.clone());
            }
            continue;
        }

        let id = task_id_for_thread(&t.thread_id);
        validate_task_id(&id)?;

        let brief_body = t
            .first_user_message
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(UNAVAILABLE_BRIEF_PLACEHOLDER);
        let has_real_brief = brief_body != UNAVAILABLE_BRIEF_PLACEHOLDER;
        let (extracted_constraints, extracted_acceptance_texts) = if has_real_brief {
            extract_structured_brief(brief_body)
        } else {
            (Vec::new(), Vec::new())
        };

        if let Some(existing) = existing_by_id.get(&id) {
            let bp = brief_path(tasks_dir, &id)?;
            let existing_brief_body = fs::read_to_string(&bp)
                .ok()
                .and_then(|md| extract_brief_body(&md))
                .unwrap_or_default();
            let brief_was_unavailable = existing_brief_body.is_empty()
                || existing_brief_body == UNAVAILABLE_BRIEF_PLACEHOLDER;
            let brief_upgraded = brief_was_unavailable && has_real_brief;

            let t3_updated_changed =
                existing.t3_synced_updated_at.as_deref() != Some(t.updated_at.as_str());
            let t3_status_changed =
                existing.t3_synced_status.as_deref() != Some(t.mapped_status.as_str());
            let title_changed = existing.title != t.title;
            let project_changed =
                existing.project != t.project || existing.project_id != t.project_id;
            let model_changed = !t.model.is_empty() && existing.model != t.model;
            let link_missing = t
                .link
                .as_ref()
                .map(|l| !existing.links.iter().any(|x| x == l))
                .unwrap_or(false);
            let thread_missing = !existing.thread_ids.iter().any(|x| x == &t.thread_id);

            if !t3_updated_changed
                && !t3_status_changed
                && !title_changed
                && !project_changed
                && !model_changed
                && !link_missing
                && !thread_missing
                && !brief_upgraded
            {
                report.unchanged.push(id);
                continue;
            }

            if dry_run {
                report.updated.push(id);
                continue;
            }

            let mut updated = existing.clone();
            let prev_status = updated.status.clone();
            updated.source = "t3".to_string();
            updated.title = t.title.clone();
            updated.project = t.project.clone();
            updated.project_id = t.project_id.clone();
            if !t.model.is_empty() {
                updated.model = t.model.clone();
            }
            if thread_missing {
                updated.thread_ids.push(t.thread_id.clone());
            }
            if let Some(l) = &t.link {
                if !updated.links.iter().any(|x| x == l) {
                    updated.links.push(l.clone());
                }
            }

            let real_activity = t3_updated_changed || t3_status_changed;
            if real_activity {
                updated.status = t.mapped_status.clone();
                match updated.status.as_str() {
                    "archived" => {
                        if updated.archived_at.is_none() {
                            updated.archived_at = t
                                .archived_at
                                .clone()
                                .or_else(|| t.settled_at.clone())
                                .or_else(|| Some(t.updated_at.clone()));
                        }
                        if updated.closed_at.is_none() {
                            updated.closed_at = t
                                .settled_at
                                .clone()
                                .or_else(|| t.latest_run_completed_at.clone())
                                .or_else(|| Some(t.updated_at.clone()));
                        }
                    }
                    "done" => {
                        updated.archived_at = None;
                        if updated.closed_at.is_none() {
                            updated.closed_at = t
                                .latest_run_completed_at
                                .clone()
                                .or_else(|| Some(t.updated_at.clone()));
                        }
                    }
                    _ => {
                        updated.archived_at = None;
                        updated.closed_at = None;
                    }
                }
                let next_ts = max_timestamp(&updated.updated_at, &t.updated_at);
                updated.updated_at = next_ts.clone();
                updated.last_activity_at = max_timestamp(&updated.last_activity_at, &t.updated_at);
            } else {
                // Metadata-only sync (e.g. project name or link enriched without new T3 activity):
                // keep lastActivityAt unchanged and never regress updatedAt backward.
                updated.updated_at = max_timestamp(&updated.updated_at, &t.updated_at);
            }

            if brief_upgraded {
                if updated.constraints.is_empty() {
                    updated.constraints = extracted_constraints;
                }
                if updated.acceptance.is_empty() {
                    updated.acceptance = extracted_acceptance_texts
                        .into_iter()
                        .enumerate()
                        .map(|(idx, text)| AcceptanceItem {
                            id: format!("ac-{}", idx + 1),
                            text,
                            status: "pending".to_string(),
                            evidence: String::new(),
                        })
                        .collect();
                }
            }

            updated.t3_synced_updated_at = Some(t.updated_at.clone());
            updated.t3_synced_status = Some(t.mapped_status.clone());
            save_task(tasks_dir, &updated)?;

            if brief_upgraded {
                let rendered = render_brief(&updated, brief_body);
                atomic_write(&bp, rendered.as_bytes())?;
            } else {
                refresh_rendered_brief(tasks_dir, &updated)?;
            }

            if prev_status != updated.status || title_changed || brief_upgraded || project_changed {
                append_log(
                    tasks_dir,
                    &updated.id,
                    &LogEntry {
                        timestamp: updated.updated_at.clone(),
                        kind: "t3_synced".to_string(),
                        message: format!(
                            "synced from T3 thread (status: {} -> {}, raw={})",
                            prev_status,
                            updated.status,
                            if t.raw_status.is_empty() {
                                "-"
                            } else {
                                t.raw_status.as_str()
                            }
                        ),
                        thread_id: Some(t.thread_id.clone()),
                        details: Some(serde_json::json!({
                            "t3UpdatedAt": t.updated_at,
                            "rawStatus": t.raw_status,
                            "mappedStatus": updated.status,
                            "realActivity": real_activity,
                            "briefUpgraded": brief_upgraded,
                        })),
                    },
                )?;
            }
            report.updated.push(id);
            continue;
        }

        if dry_run {
            report.created.push(id);
            continue;
        }

        let acceptance = extracted_acceptance_texts
            .into_iter()
            .enumerate()
            .map(|(idx, text)| AcceptanceItem {
                id: format!("ac-{}", idx + 1),
                text,
                status: "pending".to_string(),
                evidence: String::new(),
            })
            .collect();
        let closed_at = match t.mapped_status.as_str() {
            "archived" => t
                .settled_at
                .clone()
                .or_else(|| t.latest_run_completed_at.clone())
                .or_else(|| Some(t.updated_at.clone())),
            "done" => t
                .latest_run_completed_at
                .clone()
                .or_else(|| Some(t.updated_at.clone())),
            _ => None,
        };
        let archived_at = if t.mapped_status == "archived" {
            t.archived_at
                .clone()
                .or_else(|| t.settled_at.clone())
                .or_else(|| Some(t.updated_at.clone()))
        } else {
            None
        };
        let links = t.link.iter().cloned().collect();
        let task = TaskRecord {
            schema_version: TASK_SCHEMA_VERSION,
            id: id.clone(),
            title: t.title.clone(),
            project: t.project.clone(),
            project_id: t.project_id.clone(),
            status: t.mapped_status.clone(),
            source: "t3".to_string(),
            model: t.model.clone(),
            created_at: t.created_at.clone(),
            updated_at: t.updated_at.clone(),
            last_activity_at: t.updated_at.clone(),
            closed_at,
            archived_at,
            stale_after_days: DEFAULT_STALE_AFTER_DAYS,
            thread_ids: vec![t.thread_id.clone()],
            constraints: extracted_constraints,
            acceptance,
            links,
            owner: String::new(),
            note: String::new(),
            t3_synced_updated_at: Some(t.updated_at.clone()),
            t3_synced_status: Some(t.mapped_status.clone()),
        };

        let dir = task_dir(tasks_dir, &id)?;
        ensure_private_dir(tasks_dir)?;
        ensure_private_dir(&dir)?;
        save_task(tasks_dir, &task)?;
        let rendered_brief = render_brief(&task, brief_body);
        atomic_write(&brief_path(tasks_dir, &id)?, rendered_brief.as_bytes())?;
        atomic_write(&artifacts_path(tasks_dir, &id)?, b"[]\n")?;
        atomic_write(&log_path(tasks_dir, &id)?, b"")?;
        append_log(
            tasks_dir,
            &id,
            &LogEntry {
                timestamp: task.created_at.clone(),
                kind: "created".to_string(),
                message: format!(
                    "synced from T3 main-agent thread (status={}, raw={})",
                    task.status,
                    if t.raw_status.is_empty() {
                        "-"
                    } else {
                        t.raw_status.as_str()
                    }
                ),
                thread_id: Some(t.thread_id.clone()),
                details: Some(serde_json::json!({
                    "source": "t3",
                    "t3CreatedAt": t.created_at,
                    "t3UpdatedAt": t.updated_at,
                    "rawStatus": t.raw_status,
                    "mappedStatus": task.status,
                    "briefAvailable": has_real_brief,
                })),
            },
        )?;
        report.created.push(id);
    }

    Ok(report)
}

/// Opportunistically sync main-agent T3 threads when `db_path` exists and
/// contains a thread projection table. Missing DBs or DBs without thread
/// tables (e.g. projects-only test fixtures) return `Ok(None)` cleanly.
pub fn auto_sync_t3_if_available(
    tasks_dir: &Path,
    db_path: &Path,
) -> Result<Option<SyncReport>, String> {
    if !db_path.is_file() {
        return Ok(None);
    }
    let conn = match Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };
    let has_threads = table_exists(&conn, "orchestration_v2_projection_threads")
        || table_exists(&conn, "projection_threads");
    drop(conn);
    if !has_threads {
        return Ok(None);
    }
    sync_t3_main_threads(tasks_dir, db_path, false).map(Some)
}

fn json_task_view(task: &TaskRecord, computed: &Computed) -> Value {
    let mut value = serde_json::to_value(task).unwrap_or(Value::Null);
    if let Some(obj) = value.as_object_mut() {
        obj.insert("stale".to_string(), Value::Bool(computed.stale));
        obj.insert("archived".to_string(), Value::Bool(computed.archived));
        obj.insert(
            "archiveCandidate".to_string(),
            Value::Bool(computed.archive_candidate),
        );
        obj.insert(
            "staleAfterDaysEffective".to_string(),
            Value::from(computed.stale_after_days),
        );
        obj.insert(
            "ageSeconds".to_string(),
            computed
                .age_seconds
                .map(Value::from)
                .unwrap_or(Value::Null),
        );
        obj.insert(
            "defaultVisible".to_string(),
            Value::Bool(computed.default_visible),
        );
    }
    value
}

fn format_age(secs: i64) -> String {
    if secs < 60 {
        format!("{secs}秒")
    } else if secs < 3600 {
        format!("{}分", secs / 60)
    } else if secs < 86_400 {
        format!("{}時間{}分", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}日{}時間", secs / 86_400, (secs % 86_400) / 3600)
    }
}

fn render_task_human(task: &TaskRecord, computed: &Computed) -> String {
    let mut labels = vec![format!("status={}", task.status)];
    if task.source == "t3" {
        labels.push("source=t3".to_string());
    }
    if !task.model.is_empty() {
        labels.push(format!("model={}", task.model));
    }
    if computed.stale {
        labels.push(format!("STALE(>={}日)", computed.stale_after_days));
    }
    if computed.archived {
        labels.push("ARCHIVED".to_string());
    }
    if computed.archive_candidate {
        labels.push(format!("ARCHIVE候補(>{}日)", ARCHIVE_CANDIDATE_DAYS));
    }
    if let Some(age) = computed.age_seconds {
        labels.push(format!("更新={}前", format_age(age)));
    }
    let mut out = format!(
        "- {} [{}] {}\n    {}\n",
        task.id,
        task.project,
        task.title,
        labels.join(" / ")
    );
    out.push_str(&format!(
        "    createdAt={} / updatedAt={} / lastActivityAt={}\n",
        task.created_at, task.updated_at, task.last_activity_at
    ));
    if !task.thread_ids.is_empty() {
        out.push_str(&format!("    threadIds: {}\n", task.thread_ids.join(", ")));
    }
    if !task.constraints.is_empty() {
        out.push_str(&format!("    制約: {}\n", task.constraints.join(" / ")));
    }
    if !task.acceptance.is_empty() {
        let done = task
            .acceptance
            .iter()
            .filter(|a| a.status == "pass")
            .count();
        out.push_str(&format!("    受入条件: {}/{} pass\n", done, task.acceptance.len()));
    }
    if !task.note.is_empty() {
        out.push_str(&format!("    note: {}\n", task.note.replace('\n', " ")));
    }
    out
}

#[derive(ClapArgs, Debug, Clone)]
#[command(
    after_help = "保存構造: ~/.local/share/muse-ops/tasks/<task-id>/{task.json,brief.md,log.jsonl,artifacts.json}\n\
既定表示: archived・stale(未完了かつ updatedAt から staleAfterDays[既定14日]以上経過)・done後30日超(archive候補)を除外します。\n\
--all で全件表示し、task show <id> は常に表示します。task sync は T3 state DB からトップレベルのメインエージェントスレッドを読み取り専用で同期し、task list でも自動同期します（--no-sync で抑止）。task migrate は ~/.config/muse-ops/todo.json をバックアップ後に移行します。"
)]
pub struct Args {
    #[command(subcommand)]
    pub action: TaskAction,
    /// Task store root (default ~/.local/share/muse-ops/tasks; overrides MUSE_OPS_TASKS_DIR)
    #[arg(long, global = true)]
    pub tasks_dir: Option<String>,
    /// Path to T3 Code state sqlite (default ~/.t3/userdata/statev2.sqlite; overrides T3_DB_PATH)
    #[arg(long, global = true)]
    pub t3_db: Option<String>,
    /// Skip automatic T3 main-agent thread sync on `task list`
    #[arg(long, global = true)]
    pub no_sync: bool,
    /// Machine-readable JSON output
    #[arg(long, global = true)]
    pub json: bool,
    /// Include stale/archived/archive-candidate tasks in list
    #[arg(long, global = true)]
    pub all: bool,
    /// Filter by project name (substring match)
    #[arg(long, global = true)]
    pub project: Option<String>,
    /// Override stale threshold in days (default: task staleAfterDays, default 14)
    #[arg(long, global = true)]
    pub stale_after_days: Option<u64>,
    /// Legacy manual task store for migration (default ~/.config/muse-ops/todo.json)
    #[arg(long, global = true)]
    pub todo_file: Option<String>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum TaskAction {
    /// Create a new task directory (task.json/brief.md/log.jsonl/artifacts.json)
    New {
        /// Task title
        title: String,
        /// Project name
        #[arg(long)]
        project: Option<String>,
        /// Explicit task id (generated when omitted)
        #[arg(long)]
        id: Option<String>,
        /// backlog|active|waiting|blocked|done|archived
        #[arg(long, default_value = "backlog")]
        status: String,
        /// Original request / background text for brief.md
        #[arg(long)]
        brief: Option<String>,
        /// Read original request / background from a file
        #[arg(long)]
        brief_file: Option<String>,
        /// Acceptance criterion (repeatable)
        #[arg(long = "acceptance")]
        acceptance: Vec<String>,
        /// Constraint / prohibition (repeatable, e.g. "Windows禁止")
        #[arg(long = "constraint")]
        constraint: Vec<String>,
        /// Associated T3 thread id (repeatable)
        #[arg(long = "thread")]
        thread: Vec<String>,
        /// Link URL (repeatable)
        #[arg(long = "link")]
        link: Vec<String>,
        /// Stale threshold in days (default 14)
        #[arg(long)]
        stale_after_days: Option<u64>,
        #[arg(long)]
        owner: Option<String>,
        #[arg(long)]
        note: Option<String>,
    },
    /// List tasks (default excludes archived, stale and done > 30 days)
    List {
        /// Filter by status
        #[arg(long)]
        status: Option<String>,
    },
    /// Show one task in full (always visible, even if archived/stale)
    Show {
        id: String,
    },
    /// Update task metadata
    Update {
        id: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        project: Option<String>,
        /// backlog|active|waiting|blocked|done|archived
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        stale_after_days: Option<u64>,
        /// Add a constraint (prohibition)
        #[arg(long = "add-constraint")]
        add_constraint: Vec<String>,
        /// Add an associated T3 thread id
        #[arg(long = "add-thread")]
        add_thread: Vec<String>,
        /// Remove an associated T3 thread id
        #[arg(long = "remove-thread")]
        remove_thread: Vec<String>,
        /// Add a link URL
        #[arg(long = "add-link")]
        add_link: Vec<String>,
        /// Add an acceptance criterion
        #[arg(long = "add-acceptance")]
        add_acceptance: Vec<String>,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        owner: Option<String>,
        /// Replace brief.md original request body
        #[arg(long)]
        brief: Option<String>,
        /// Update status of an acceptance item: <id>=pending|pass|fail|blocked
        #[arg(long = "acceptance-status")]
        acceptance_status: Vec<String>,
        /// Metadata-only update: update updatedAt without advancing lastActivityAt
        #[arg(long)]
        no_activity: bool,
    },
    /// Append a dated note / judgment to the task log and update timestamps
    Note {
        id: String,
        text: String,
    },
    /// Record evidence (path/size/sha256/verdict) in artifacts.json and log
    Verify {
        id: String,
        /// Artifact path (file size and sha256 are computed when it exists)
        #[arg(long)]
        path: String,
        /// pass|fail|unverified|blocked
        #[arg(long, default_value = "pass")]
        verdict: String,
        #[arg(long)]
        note: Option<String>,
        /// Acceptance item id to update with this verdict
        #[arg(long)]
        acceptance: Option<String>,
        /// Evidence text for the acceptance item
        #[arg(long)]
        evidence: Option<String>,
        /// Override sha256 (for synthetic/non-local evidence)
        #[arg(long)]
        sha256: Option<String>,
        /// Override sizeBytes (for synthetic/non-local evidence)
        #[arg(long)]
        size_bytes: Option<u64>,
    },
    /// Mark real activity (update updatedAt and lastActivityAt, append log)
    Touch {
        id: String,
        /// Optional reason / activity description
        #[arg(long)]
        reason: Option<String>,
    },
    /// Archive a task (status=archived, archivedAt set; kept on disk)
    Archive {
        id: String,
    },
    /// Sync top-level main-agent T3 Code threads from state sqlite (read-only) into the task store
    Sync {
        /// Preview sync counts and task IDs without writing files
        #[arg(long)]
        dry_run: bool,
    },
    /// Migrate legacy todo.json manual tasks into the task store (with backup)
    Migrate,
}

pub fn render_task_list(tasks: &[TaskRecord], now: i64, stale_override: Option<u64>) -> String {
    let mut out = String::new();
    out.push_str(&format!("=== Muse Ops Tasks ({}) ===\n", tasks.len()));
    if tasks.is_empty() {
        out.push_str("(対象タスクなし)\n");
        return out;
    }
    for task in tasks {
        let computed = compute(task, now, stale_override);
        out.push_str(&render_task_human(task, &computed));
    }
    out
}

fn handle_migrate(args: &Args, tasks_dir: &Path) -> i32 {
    let legacy_path = if let Some(v) = args
        .todo_file
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        expand_tilde(v)
    } else if let Some(v) = nonempty_env("MUSE_OPS_TODO_FILE") {
        expand_tilde(&v)
    } else {
        let xdg = nonempty_env("XDG_CONFIG_HOME")
            .map(|v| PathBuf::from(expand_tilde(&v)))
            .unwrap_or_else(|| home_dir().join(".config"));
        xdg.join("muse-ops/todo.json")
    };
    match migrate_legacy(tasks_dir, &legacy_path, None) {
        Ok(report) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
                println!("移行先: {}", report.tasks_dir);
                println!("レガシー: {}", legacy_path.display());
                if let Some(b) = &report.backup_path {
                    println!("バックアップ: {b}");
                }
                println!(
                    "移行: {}件 / スキップ(既存): {}件",
                    report.migrated.len(),
                    report.skipped.len()
                );
                for id in &report.migrated {
                    println!("  - migrated: {id}");
                }
                for id in &report.skipped {
                    println!("  - skipped: {id}");
                }
            }
            0
        }
        Err(err) => {
            eprintln!("error: {err}");
            1
        }
    }
}

pub fn run(args: &Args) -> i32 {
    let tasks_dir = resolve_tasks_dir(args.tasks_dir.as_deref());
    if matches!(args.action, TaskAction::Migrate) {
        return handle_migrate(args, &tasks_dir);
    }
    let result: Result<i32, String> = (|| {
        let now = now_epoch();
        match &args.action {
            TaskAction::Migrate => unreachable!(),
            TaskAction::New {
                title,
                project,
                id,
                status,
                brief,
                brief_file,
                acceptance,
                constraint,
                thread,
                link,
                stale_after_days,
                owner,
                note,
            } => {
                let mut brief_text = brief.clone().unwrap_or_default();
                if let Some(file) = brief_file {
                    let p = expand_tilde(file);
                    let text = fs::read_to_string(&p)
                        .map_err(|e| format!("failed to read {}: {e}", p.display()))?;
                    if !brief_text.trim().is_empty() {
                        brief_text.push_str("\n\n");
                    }
                    brief_text.push_str(&text);
                }
                let task = create_task(
                    &tasks_dir,
                    NewTaskInput {
                        id: id.clone(),
                        title: title.clone(),
                        project: project.clone().unwrap_or_else(|| "general".to_string()),
                        status: status.clone(),
                        brief: brief_text,
                        acceptance: acceptance.clone(),
                        constraints: constraint.clone(),
                        thread_ids: thread.clone(),
                        links: link.clone(),
                        stale_after_days: *stale_after_days,
                        owner: owner.clone().unwrap_or_default(),
                        note: note.clone().unwrap_or_default(),
                    },
                    None,
                )?;
                let computed = compute(&task, now, args.stale_after_days);
                if args.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json_task_view(&task, &computed))
                            .unwrap_or_default()
                    );
                } else {
                    println!(
                        "作成しました: {} {} (status={}, project={})",
                        task.id, task.title, task.status, task.project
                    );
                    println!("保存先: {}", task_dir(&tasks_dir, &task.id)?.display());
                }
                Ok(0)
            }
            TaskAction::List { status } => {
                if should_auto_sync_t3(
                    args.t3_db.as_deref(),
                    args.tasks_dir.as_deref(),
                    args.no_sync,
                ) {
                    let db_path = resolve_t3_db_path(args.t3_db.as_deref());
                    if let Err(err) = auto_sync_t3_if_available(&tasks_dir, &db_path) {
                        eprintln!("warning: T3 task auto-sync failed: {err}");
                    }
                }
                let mut tasks = load_all(&tasks_dir)?;
                if let Some(s) = status.as_deref().filter(|s| !s.trim().is_empty()) {
                    if !valid_task_status(s.trim()) {
                        return Err(format!("invalid status '{s}'"));
                    }
                    tasks.retain(|t| t.status == s.trim());
                }
                if let Some(f) = args.project.as_deref().filter(|s| !s.trim().is_empty()) {
                    let f = f.trim().to_lowercase();
                    tasks.retain(|t| {
                        t.project.to_lowercase().contains(&f)
                            || t.project_id.to_lowercase().contains(&f)
                            || t.id.to_lowercase().contains(&f)
                    });
                }
                let mut views = Vec::new();
                for task in tasks {
                    let computed = compute(&task, now, args.stale_after_days);
                    if !args.all && !computed.default_visible {
                        continue;
                    }
                    views.push((task, computed));
                }
                if args.json {
                    let list: Vec<Value> = views
                        .iter()
                        .map(|(t, c)| json_task_view(t, c))
                        .collect();
                    let out = serde_json::json!({
                        "generatedAt": now_iso8601(),
                        "tasksDir": tasks_dir.to_string_lossy(),
                        "all": args.all,
                        "count": list.len(),
                        "tasks": list,
                    });
                    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
                } else {
                    let tasks_only: Vec<TaskRecord> =
                        views.into_iter().map(|(t, _)| t).collect();
                    print!(
                        "{}",
                        render_task_list(&tasks_only, now, args.stale_after_days)
                    );
                    if args.all {
                        println!("(--all: stale/archived/archive候補も含む)");
                    }
                }
                Ok(0)
            }
            TaskAction::Show { id } => {
                let task = load_task(&tasks_dir, id)?;
                let mtime = file_mtime_epoch(&task_json_path(&tasks_dir, &task.id)?);
                let computed = compute_with_mtime(&task, now, args.stale_after_days, mtime);
                let artifacts = load_artifacts(&tasks_dir, &task.id)?;
                let log = load_log(&tasks_dir, &task.id)?;
                if args.json {
                    let mut view = json_task_view(&task, &computed);
                    if let Some(obj) = view.as_object_mut() {
                        obj.insert(
                            "fileMtimeEpoch".to_string(),
                            mtime.map(Value::from).unwrap_or(Value::Null),
                        );
                        obj.insert(
                            "artifacts".to_string(),
                            serde_json::to_value(&artifacts).unwrap_or(Value::Null),
                        );
                        obj.insert(
                            "log".to_string(),
                            serde_json::to_value(&log).unwrap_or(Value::Null),
                        );
                        obj.insert(
                            "briefPath".to_string(),
                            Value::String(
                                brief_path(&tasks_dir, &task.id)?
                                    .to_string_lossy()
                                    .into_owned(),
                            ),
                        );
                        obj.insert(
                            "logPath".to_string(),
                            Value::String(
                                log_path(&tasks_dir, &task.id)?
                                    .to_string_lossy()
                                    .into_owned(),
                            ),
                        );
                        obj.insert(
                            "artifactsPath".to_string(),
                            Value::String(
                                artifacts_path(&tasks_dir, &task.id)?
                                    .to_string_lossy()
                                    .into_owned(),
                            ),
                        );
                    }
                    println!("{}", serde_json::to_string_pretty(&view).unwrap_or_default());
                } else {
                    print!("{}", render_task_human(&task, &computed));
                    if !task.links.is_empty() {
                        println!("    links: {}", task.links.join(", "));
                    }
                    if !task.acceptance.is_empty() {
                        println!("    受入条件:");
                        for a in &task.acceptance {
                            println!("      - [{}] {} {} {}", a.status, a.id, a.text, a.evidence);
                        }
                    }
                    println!("    brief: {}", brief_path(&tasks_dir, &task.id)?.display());
                    println!(
                        "    log: {} ({}件)",
                        log_path(&tasks_dir, &task.id)?.display(),
                        log.len()
                    );
                    println!(
                        "    artifacts: {} ({}件)",
                        artifacts_path(&tasks_dir, &task.id)?.display(),
                        artifacts.len()
                    );
                    for a in &artifacts {
                        println!(
                            "      - [{}] {} size={} sha256={} note={}",
                            a.verdict, a.path, a.size_bytes, a.sha256, a.note
                        );
                    }
                }
                Ok(0)
            }
            TaskAction::Update {
                id,
                title,
                project,
                status,
                stale_after_days,
                add_constraint,
                add_thread,
                remove_thread,
                add_link,
                add_acceptance,
                note,
                owner,
                brief,
                acceptance_status,
                no_activity,
            } => {
                if !task_json_path(&tasks_dir, id)?.exists() {
                    return Err(format!("task '{}' not found", id.trim()));
                }
                let _task_guard = crate::util::acquire_file_lock(&task_json_path(&tasks_dir, id)?)?;
                let mut task = load_task(&tasks_dir, id)?;
                let now_s = now_iso8601();
                if let Some(t) = title.as_deref() {
                    if t.trim().is_empty() {
                        return Err("title must not be empty".to_string());
                    }
                    task.title = t.trim().to_string();
                }
                if let Some(p) = project.as_deref() {
                    task.project = if p.trim().is_empty() {
                        "general".to_string()
                    } else {
                        p.trim().to_string()
                    };
                }
                if let Some(s) = status.as_deref() {
                    let s = s.trim();
                    if !valid_task_status(s) {
                        return Err(format!("invalid status '{s}'"));
                    }
                    task.status = s.to_string();
                    if s == "done" {
                        task.closed_at = Some(now_s.clone());
                    } else if s == "archived" {
                        task.archived_at.get_or_insert(now_s.clone());
                    } else {
                        task.closed_at = None;
                        task.archived_at = None;
                    }
                }
                if let Some(d) = stale_after_days {
                    if *d == 0 {
                        return Err("--stale-after-days must be > 0".to_string());
                    }
                    task.stale_after_days = *d;
                }
                for c in add_constraint {
                    let c = c.trim();
                    if !c.is_empty() && !task.constraints.iter().any(|x| x == c) {
                        task.constraints.push(c.to_string());
                    }
                }
                for t in add_thread {
                    let t = t.trim();
                    if !t.is_empty() && !task.thread_ids.iter().any(|x| x == t) {
                        task.thread_ids.push(t.to_string());
                    }
                }
                for t in remove_thread {
                    task.thread_ids.retain(|x| x != t.trim());
                }
                for l in add_link {
                    let l = l.trim();
                    if !l.is_empty() && !task.links.iter().any(|x| x == l) {
                        task.links.push(l.to_string());
                    }
                }
                for a in add_acceptance {
                    let text = a.trim();
                    if !text.is_empty() {
                        let next = task.acceptance.len() + 1;
                        task.acceptance.push(AcceptanceItem {
                            id: format!("ac-{next}"),
                            text: text.to_string(),
                            status: "pending".to_string(),
                            evidence: String::new(),
                        });
                    }
                }
                for spec in acceptance_status {
                    let (ac_id, new_status) = spec
                        .split_once('=')
                        .ok_or_else(|| format!("invalid --acceptance-status '{spec}' (expected id=status)"))?;
                    if !matches!(new_status, "pending" | "pass" | "fail" | "blocked") {
                        return Err(format!(
                            "invalid acceptance status '{new_status}' (expected pending|pass|fail|blocked)"
                        ));
                    }
                    let ac = task
                        .acceptance
                        .iter_mut()
                        .find(|x| x.id == ac_id.trim())
                        .ok_or_else(|| format!("acceptance item '{ac_id}' not found"))?;
                    ac.status = new_status.to_string();
                }
                if let Some(n) = note.as_deref() {
                    task.note = n.trim().to_string();
                }
                if let Some(o) = owner.as_deref() {
                    task.owner = o.trim().to_string();
                }
                task.updated_at = now_s.clone();
                if !*no_activity {
                    task.last_activity_at = now_s.clone();
                }
                save_task(&tasks_dir, &task)?;
                if let Some(b) = brief.as_deref() {
                    atomic_write(
                        &brief_path(&tasks_dir, &task.id)?,
                        render_brief(&task, b).as_bytes(),
                    )?;
                } else {
                    refresh_rendered_brief(&tasks_dir, &task)?;
                }
                append_log(
                    &tasks_dir,
                    &task.id,
                    &LogEntry {
                        timestamp: now_s,
                        kind: "update".to_string(),
                        message: "task updated".to_string(),
                        thread_id: None,
                        details: None,
                    },
                )?;
                let computed = compute(&task, now, args.stale_after_days);
                if args.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json_task_view(&task, &computed))
                            .unwrap_or_default()
                    );
                } else {
                    println!("更新しました: {} {} (status={})", task.id, task.title, task.status);
                }
                Ok(0)
            }
            TaskAction::Note { id, text } => {
                let task = append_note(&tasks_dir, id, text)?;
                let computed = compute(&task, now, args.stale_after_days);
                if args.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json_task_view(&task, &computed))
                            .unwrap_or_default()
                    );
                } else {
                    println!("メモを追記しました: {} {}", task.id, text.trim());
                }
                Ok(0)
            }
            TaskAction::Verify {
                id,
                path,
                verdict,
                note,
                acceptance,
                evidence,
                sha256,
                size_bytes,
            } => {
                let (task, artifact) = verify_task(
                    &tasks_dir,
                    VerifyInput {
                        id: id.clone(),
                        path: path.clone(),
                        verdict: verdict.clone(),
                        note: note.clone().unwrap_or_default(),
                        acceptance_id: acceptance.clone(),
                        evidence: evidence.clone(),
                        sha256_override: sha256.clone(),
                        size_override: *size_bytes,
                    },
                )?;
                let computed = compute(&task, now, args.stale_after_days);
                if args.json {
                    let mut view = json_task_view(&task, &computed);
                    if let Some(obj) = view.as_object_mut() {
                        obj.insert(
                            "artifact".to_string(),
                            serde_json::to_value(&artifact).unwrap_or(Value::Null),
                        );
                    }
                    println!("{}", serde_json::to_string_pretty(&view).unwrap_or_default());
                } else {
                    println!(
                        "検証を記録しました: {} verdict={} path={} size={} sha256={}",
                        task.id,
                        artifact.verdict,
                        artifact.path,
                        artifact.size_bytes,
                        if artifact.sha256.is_empty() {
                            "-"
                        } else {
                            artifact.sha256.as_str()
                        }
                    );
                }
                Ok(0)
            }
            TaskAction::Touch { id, reason } => {
                let msg = reason
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("activity");
                let task = touch_task(&tasks_dir, id, "touch", msg, None)?;
                let computed = compute(&task, now, args.stale_after_days);
                if args.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json_task_view(&task, &computed))
                            .unwrap_or_default()
                    );
                } else {
                    println!(
                        "活動を記録しました: {} (updatedAt={}, lastActivityAt={})",
                        task.id, task.updated_at, task.last_activity_at
                    );
                }
                Ok(0)
            }
            TaskAction::Archive { id } => {
                let task = archive_task(&tasks_dir, id)?;
                let computed = compute(&task, now, args.stale_after_days);
                if args.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json_task_view(&task, &computed))
                            .unwrap_or_default()
                    );
                } else {
                    println!("アーカイブしました: {} {}", task.id, task.title);
                }
                Ok(0)
            }
            TaskAction::Sync { dry_run } => {
                let db_path = resolve_t3_db_path(args.t3_db.as_deref());
                let report = sync_t3_main_threads(&tasks_dir, &db_path, *dry_run)?;
                if args.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).unwrap_or_default()
                    );
                } else {
                    println!(
                        "=== Muse Ops Task Sync{} ===",
                        if *dry_run { " (dry-run)" } else { "" }
                    );
                    println!("T3 DB (read-only): {}", report.t3_db);
                    println!("保存先: {}", report.tasks_dir);
                    println!(
                        "走査: トップレベル {}件 (サブエージェント除外 {}件 / 削除済み除外 {}件)",
                        report.scanned_top_level, report.skipped_subagents, report.skipped_deleted
                    );
                    println!(
                        "作成: {}件 / 更新: {}件 / 変化なし: {}件 / 既存手動タスク紐付け維持: {}件",
                        report.created.len(),
                        report.updated.len(),
                        report.unchanged.len(),
                        report.linked_manual.len()
                    );
                    for id in report.created.iter().take(20) {
                        println!("  + created: {id}");
                    }
                    if report.created.len() > 20 {
                        println!("  ... 他 {}件 created", report.created.len() - 20);
                    }
                    for id in report.updated.iter().take(20) {
                        println!("  ~ updated: {id}");
                    }
                    if report.updated.len() > 20 {
                        println!("  ... 他 {}件 updated", report.updated.len() - 20);
                    }
                }
                Ok(0)
            }
        }
    })();
    match result {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            1
        }
    }
}

/// Hook called by `event record` / `thread-watch`: append an activity log entry
/// to every task linked to `event.thread_id`, updating `updatedAt` and `lastActivityAt`.
pub fn record_completion_event(
    tasks_dir: &Path,
    event: &crate::events::CompletionEvent,
) -> Result<Vec<String>, String> {
    let thread_id = event.thread_id.trim();
    if thread_id.is_empty() || !tasks_dir.exists() {
        return Ok(Vec::new());
    }
    let tasks = load_all(tasks_dir)?;
    let matching_ids: Vec<String> = tasks
        .into_iter()
        .filter(|t| t.thread_ids.iter().any(|id| id == thread_id))
        .map(|t| t.id)
        .collect();
    if matching_ids.is_empty() {
        return Ok(Vec::new());
    }
    let now = now_iso8601();
    let mut updated = Vec::new();
    for id in matching_ids {
        with_task_lock(tasks_dir, &id, || {
            let mut task = load_task(tasks_dir, &id)?;
            if !task.thread_ids.iter().any(|tid| tid == thread_id) {
                return Ok(());
            }
            task.updated_at = now.clone();
            task.last_activity_at = now.clone();
            save_task(tasks_dir, &task)?;
            append_log(
                tasks_dir,
                &task.id,
                &LogEntry {
                    timestamp: now.clone(),
                    kind: "event_recorded".to_string(),
                    message: format!(
                        "completion event recorded: {} (status={}, source={}, state={})",
                        event.title, event.status, event.source, event.state
                    ),
                    thread_id: Some(thread_id.to_string()),
                    details: Some(serde_json::json!({
                        "eventId": event.event_id,
                        "status": event.status,
                        "source": event.source,
                        "state": event.state,
                        "title": event.title,
                        "link": event.link,
                        "completedAt": event.completed_at,
                    })),
                },
            )?;
            updated.push(task.id);
            Ok(())
        })?;
    }
    Ok(updated)
}

/// Hook called by `inbox verify` / `inbox dismiss`: append a log entry and
/// artifact to every task linked to `thread_id`, updating activity timestamps.
pub fn record_inbox_event(
    tasks_dir: &Path,
    thread_id: &str,
    kind: &str,
    event: &crate::events::CompletionEvent,
    reason: Option<&str>,
    artifact_override: Option<&str>,
) -> Result<Vec<String>, String> {
    if thread_id.trim().is_empty() || !tasks_dir.exists() {
        return Ok(Vec::new());
    }
    let tasks = load_all(tasks_dir)?;
    let matching_ids: Vec<String> = tasks
        .into_iter()
        .filter(|t| t.thread_ids.iter().any(|id| id == thread_id))
        .map(|t| t.id)
        .collect();
    if matching_ids.is_empty() {
        return Ok(Vec::new());
    }
    let now = now_iso8601();
    let mut updated = Vec::new();
    for id in matching_ids {
        with_task_lock(tasks_dir, &id, || {
            let mut task = load_task(tasks_dir, &id)?;
            if !task.thread_ids.iter().any(|tid| tid == thread_id) {
                return Ok(());
            }
            let path = if let Some(p) = artifact_override.filter(|s| !s.trim().is_empty()) {
                p.trim().to_string()
            } else if !event.link.trim().is_empty() {
                event.link.trim().to_string()
            } else {
                format!("inbox:{}", event.event_id)
            };
            let verdict = if kind == "inbox_verified" { "pass" } else { "fail" };
            let note = match reason {
                Some(r) if !r.trim().is_empty() => format!("{kind}: {}", r.trim()),
                _ => format!("{kind}: {}", event.title),
            };
            let resolved = expand_tilde(&path);
            let (size_bytes, sha256) = if resolved.is_file() {
                file_sha256_and_size(&resolved)?
            } else {
                (0, String::new())
            };
            let artifact = Artifact {
                path,
                size_bytes,
                sha256,
                verified_at: now.clone(),
                verdict: verdict.to_string(),
                note: note.clone(),
            };
            let mut artifacts = load_artifacts(tasks_dir, &task.id)?;
            artifacts.push(artifact.clone());
            save_artifacts(tasks_dir, &task.id, &artifacts)?;
            task.updated_at = now.clone();
            task.last_activity_at = now.clone();
            save_task(tasks_dir, &task)?;
            append_log(
                tasks_dir,
                &task.id,
                &LogEntry {
                    timestamp: now.clone(),
                    kind: kind.to_string(),
                    message: note,
                    thread_id: Some(thread_id.to_string()),
                    details: Some(serde_json::json!({
                        "eventId": event.event_id,
                        "state": event.state,
                        "title": event.title,
                        "reason": reason,
                        "artifact": artifact,
                    })),
                },
            )?;
            updated.push(task.id);
            Ok(())
        })?;
    }
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_task(status: &str, updated_at: &str) -> TaskRecord {
        TaskRecord {
            schema_version: TASK_SCHEMA_VERSION,
            id: "t-1".to_string(),
            title: "Sample".to_string(),
            project: "proj".to_string(),
            project_id: String::new(),
            status: status.to_string(),
            source: default_task_source(),
            model: String::new(),
            created_at: "2026-01-01T00:00:00+00:00".to_string(),
            updated_at: updated_at.to_string(),
            last_activity_at: updated_at.to_string(),
            closed_at: None,
            archived_at: None,
            stale_after_days: 14,
            thread_ids: Vec::new(),
            constraints: Vec::new(),
            acceptance: Vec::new(),
            links: Vec::new(),
            owner: String::new(),
            note: String::new(),
            t3_synced_updated_at: None,
            t3_synced_status: None,
        }
    }

    #[test]
    fn compute_exact_14d_stale_and_30d_archive_candidate_boundaries() {
        let base = parse_rfc3339_epoch("2026-12-01T00:00:00+00:00").unwrap();
        let active = sample_task("active", "2026-12-01T00:00:00+00:00");

        let before_14d = compute(&active, base + 14 * 86_400 - 1, None);
        assert!(!before_14d.stale);
        assert!(before_14d.default_visible);

        let exact_14d = compute(&active, base + 14 * 86_400, None);
        assert!(exact_14d.stale);
        assert!(!exact_14d.default_visible);

        let done = sample_task("done", "2026-12-01T00:00:00+00:00");
        let done_20d = compute(&done, base + 20 * 86_400, None);
        assert!(!done_20d.stale);
        assert!(!done_20d.archive_candidate);
        assert!(done_20d.default_visible);

        let exact_30d = compute(&done, base + 30 * 86_400, None);
        assert!(!exact_30d.archive_candidate);
        assert!(exact_30d.default_visible);

        let over_30d = compute(&done, base + 30 * 86_400 + 1, None);
        assert!(over_30d.archive_candidate);
        assert!(!over_30d.default_visible);

        let archived = sample_task("archived", "2026-12-01T00:00:00+00:00");
        let arch_c = compute(&archived, base + 10, None);
        assert!(arch_c.archived);
        assert!(!arch_c.stale);
        assert!(!arch_c.default_visible);
    }

    #[test]
    fn compute_uses_mtime_only_when_updated_at_is_unparseable() {
        let base = 2_000_000_000i64;
        let bad_ts = sample_task("active", "invalid-timestamp");
        let c = compute_with_mtime(&bad_ts, base + 15 * 86_400, None, Some(base));
        assert!(c.stale);
        assert_eq!(c.age_seconds, Some(15 * 86_400));
    }

    #[test]
    fn deterministic_thread_task_id_and_status_mapping_and_brief_parser() {
        let id1 = task_id_for_thread("mcp:launch:4cb7aa64f80b3126aa2b2b10c1ef1311");
        let id2 = task_id_for_thread("mcp:launch:4cb7aa64f80b3126aa2b2b10c1ef1311");
        assert_eq!(id1, id2);
        assert!(id1.starts_with("t3-4cb7aa64-"));
        validate_task_id(&id1).unwrap();

        let a = task_id_for_thread("abc:def");
        let b = task_id_for_thread("abc-def");
        assert_ne!(a, b);
        validate_task_id(&a).unwrap();
        validate_task_id(&b).unwrap();

        assert_eq!(map_t3_thread_status("running", false, false, false), "active");
        assert_eq!(map_t3_thread_status("running", false, false, true), "waiting");
        assert_eq!(map_t3_thread_status("approval", false, false, false), "waiting");
        assert_eq!(map_t3_thread_status("failed", false, false, false), "blocked");
        assert_eq!(map_t3_thread_status("interrupted", false, false, false), "blocked");
        assert_eq!(map_t3_thread_status("completed", false, false, false), "done");
        assert_eq!(map_t3_thread_status("completed", true, false, false), "archived");
        assert_eq!(map_t3_thread_status("running", false, true, false), "archived");
        assert_eq!(map_t3_thread_status("", false, false, false), "backlog");

        let prompt = "前置き\n\n## 絶対禁止（違反したら即不合格）\n- Windows禁止\n- pushはしない\n```markdown\n## 受入条件\n- コードブロック内は無視\n```\n## 受入条件（項目別pass/fail）\n- [ ] cargo test 全パス\n- [x] live未変更\n## その他\n- 無関係箇条書き\n";
        let (constraints, acceptance) = extract_structured_brief(prompt);
        assert_eq!(constraints, vec!["Windows禁止", "pushはしない"]);
        assert_eq!(acceptance, vec!["cargo test 全パス", "live未変更"]);

        let casual = "discord webから特定のチャンネルの内容を１日ごとに要約させることは可能？";
        let (c2, a2) = extract_structured_brief(casual);
        assert!(c2.is_empty());
        assert!(a2.is_empty());

        // max_timestamp compares actual UTC instant across Z and +00:00 with sub-second precision
        assert_eq!(
            max_timestamp(
                "2026-12-25T10:05:00.500000+00:00",
                "2026-12-25T10:00:00.900Z"
            ),
            "2026-12-25T10:05:00.500000+00:00"
        );
        assert_eq!(
            max_timestamp(
                "2026-12-25T10:05:00.100Z",
                "2026-12-25T10:05:00.900Z"
            ),
            "2026-12-25T10:05:00.900Z"
        );
    }
}
