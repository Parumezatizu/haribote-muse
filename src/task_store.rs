//! Per-task persistent file store (SSOT for task requirements, constraints,
//! acceptance criteria, verification history and evidence).
//!
//! Layout (default `~/.local/share/muse-ops/tasks/<task-id>/`):
//! - `task.json`      metadata (timestamps, status, constraints, acceptance)
//! - `brief.md`       original request / acceptance / constraints (human readable)
//! - `log.jsonl`      append-only judgment / event / verification / blocker history
//! - `artifacts.json` evidence list (path, sizeBytes, sha256, verifiedAt, verdict, note)

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Args as ClapArgs, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::todo::{load_manual_store, parse_rfc3339_epoch};
use crate::util::{expand_tilde, nonempty_env, now_iso8601};

pub const TASK_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_STALE_AFTER_DAYS: u64 = 14;
pub const ARCHIVE_CANDIDATE_DAYS: i64 = 30;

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
    #[serde(default = "default_task_status")]
    pub status: String,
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
}

fn default_task_status() -> String {
    "backlog".to_string()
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

fn set_dir_mode_0700(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|e| format!("failed to create {}: {e}", path.display()))?;
    set_dir_mode_0700(path);
    Ok(())
}

/// Atomically write `content` to `path` via a temp file + rename, mode 0600.
pub fn atomic_write(path: &Path, content: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            ensure_private_dir(parent)?;
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let tmp = path.with_file_name(format!(
        ".{file_name}.tmp-{}-{nanos}",
        std::process::id()
    ));
    let write_result = (|| -> Result<(), String> {
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp)
            .map_err(|e| format!("failed to create {}: {e}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
        file.write_all(content)
            .map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
        file.flush()
            .map_err(|e| format!("failed to flush {}: {e}", tmp.display()))?;
        file.sync_all()
            .map_err(|e| format!("failed to sync {}: {e}", tmp.display()))?;
        drop(file);
        fs::rename(&tmp, path)
            .map_err(|e| format!("failed to replace {}: {e}", path.display()))
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_result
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
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let mut line = serde_json::to_string(entry)
        .map_err(|e| format!("failed to serialize log entry: {e}"))?;
    line.push('\n');
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&path)
        .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    file.write_all(line.as_bytes())
        .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    file.flush()
        .map_err(|e| format!("failed to flush {}: {e}", path.display()))?;
    Ok(())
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
    let mut out = String::new();
    out.push_str(&format!("# {}\n\n", task.title));
    out.push_str(&format!("- id: `{}`\n", task.id));
    out.push_str(&format!("- project: `{}`\n", task.project));
    out.push_str(&format!("- status: `{}`\n", task.status));
    out.push_str(&format!("- createdAt: {}\n", task.created_at));
    out.push_str("\n## 依頼・背景\n\n");
    if original_brief.trim().is_empty() {
        out.push_str("(未記入)\n");
    } else {
        out.push_str(original_brief.trim());
        out.push('\n');
    }
    out.push_str("\n## 制約・禁止事項\n\n");
    if task.constraints.is_empty() {
        out.push_str("(なし)\n");
    } else {
        for c in &task.constraints {
            out.push_str(&format!("- {c}\n"));
        }
    }
    out.push_str("\n## 受入条件\n\n");
    if task.acceptance.is_empty() {
        out.push_str("(なし)\n");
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
    let end = rest.find("\n## 制約・禁止事項\n").unwrap_or(rest.len());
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
        status: status.clone(),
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
    };
    write_new_task_files(tasks_dir, &task, &input.brief)?;
    Ok(task)
}

pub fn touch_task(
    tasks_dir: &Path,
    id: &str,
    kind: &str,
    message: &str,
    details: Option<Value>,
) -> Result<TaskRecord, String> {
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
}

pub fn append_note(tasks_dir: &Path, id: &str, text: &str) -> Result<TaskRecord, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("note text must not be empty".to_string());
    }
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
    let path_text = input.path.trim();
    if path_text.is_empty() {
        return Err("artifact path must not be empty".to_string());
    }
    let mut task = load_task(tasks_dir, &input.id)?;
    let now = now_iso8601();
    let resolved = expand_tilde(path_text);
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
        path: path_text.to_string(),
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
}

pub fn archive_task(tasks_dir: &Path, id: &str) -> Result<TaskRecord, String> {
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
            status: status.clone(),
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
--all で全件表示し、task show <id> は常に表示します。task migrate は ~/.config/muse-ops/todo.json をバックアップ後に移行します。"
)]
pub struct Args {
    #[command(subcommand)]
    pub action: TaskAction,
    /// Task store root (default ~/.local/share/muse-ops/tasks; overrides MUSE_OPS_TASKS_DIR)
    #[arg(long, global = true)]
    pub tasks_dir: Option<String>,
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
                        t.project.to_lowercase().contains(&f) || t.id.to_lowercase().contains(&f)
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
    let matching: Vec<TaskRecord> = tasks
        .into_iter()
        .filter(|t| t.thread_ids.iter().any(|id| id == thread_id))
        .collect();
    if matching.is_empty() {
        return Ok(Vec::new());
    }
    let now = now_iso8601();
    let mut updated = Vec::new();
    for mut task in matching {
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
    let matching: Vec<TaskRecord> = tasks
        .into_iter()
        .filter(|t| t.thread_ids.iter().any(|id| id == thread_id))
        .collect();
    if matching.is_empty() {
        return Ok(Vec::new());
    }
    let now = now_iso8601();
    let mut updated = Vec::new();
    for mut task in matching {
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
            status: status.to_string(),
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
}
