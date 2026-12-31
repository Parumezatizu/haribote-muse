use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{Args as ClapArgs, Subcommand};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::events::{self, CompletionEvent};
use crate::task_store;
use crate::util::{
    atomic_write_0600, atomic_write_locked, expand_tilde, json_count, nonempty_env, now_iso8601,
    run_command_timeout, which, with_file_lock,
};

const DEFAULT_STALE_MINUTES: u64 = 30;
const DEFAULT_T3_TIMEOUT_SECS: u64 = 10;

const GROUP_ORDER: [&str; 5] = ["running", "review", "waiting", "backlog", "done"];

fn group_label(group: &str) -> &'static str {
    match group {
        "running" => "今実行中",
        "review" => "要確認",
        "waiting" => "待ち・ブロック",
        "backlog" => "未着手",
        "done" => "完了",
        _ => "その他",
    }
}

#[derive(ClapArgs, Debug, Clone)]
pub struct Args {
    #[command(subcommand)]
    pub action: Option<Action>,

    /// Path to the manual task store (default ~/.config/muse-ops/todo.json)
    #[arg(long, global = true)]
    pub todo_file: Option<String>,
    /// Path to the T3 snapshot cache (default ~/.local/share/muse-ops/todo-cache.json)
    #[arg(long, global = true)]
    pub cache_file: Option<String>,
    /// T3 Code CLI binary (overrides T3_BIN)
    #[arg(long, global = true)]
    pub t3_bin: Option<String>,
    /// Path to T3 Code state sqlite (default ~/.t3/userdata/statev2.sqlite)
    #[arg(long, global = true)]
    pub t3_db: Option<String>,
    /// Hermes home directory for cron job inspection (default ~/.hermes)
    #[arg(long, global = true)]
    pub hermes_home: Option<String>,
    /// Timeout in seconds for each T3 CLI call
    #[arg(long, global = true)]
    pub t3_timeout_secs: Option<u64>,
    /// Mark running T3 threads stale after this many minutes without updates
    #[arg(long, global = true)]
    pub stale_minutes: Option<u64>,
    /// Filter displayed items by project name or project id
    #[arg(long, global = true)]
    pub project: Option<String>,
    /// Also show settled T3 threads
    #[arg(long, global = true)]
    pub all: bool,
    /// Machine-readable JSON output
    #[arg(long, global = true)]
    pub json: bool,
    /// Self-contained HTML output
    #[arg(long, global = true)]
    pub html: bool,
    /// Path to completion events JSONL (overrides MUSE_OPS_EVENTS_FILE)
    #[arg(long, global = true)]
    pub events_file: Option<String>,
    /// Task store root (default ~/.local/share/muse-ops/tasks; overrides MUSE_OPS_TASKS_DIR)
    #[arg(long, global = true)]
    pub tasks_dir: Option<String>,
    /// Override task stale threshold in days (default: task staleAfterDays / 14)
    #[arg(long, global = true)]
    pub stale_after_days: Option<u64>,
    /// Skip automatic T3 main-agent thread sync into the task store
    #[arg(long, global = true)]
    pub no_sync: bool,
}

#[derive(Subcommand, Debug, Clone)]
pub enum Action {
    /// Add a manual task
    Add {
        /// Task title
        title: String,
        /// backlog|active|waiting|blocked|done
        #[arg(long, default_value = "backlog")]
        status: String,
        /// Project name
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        owner: Option<String>,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        link: Option<String>,
        /// Explicit task id (generated when omitted)
        #[arg(long)]
        id: Option<String>,
    },
    /// Show the dashboard (same as running `muse-ops todo` with no action)
    List,
    /// Mark a manual task done
    Done {
        id: String,
    },
    /// Reopen a manual task (status=backlog)
    Reopen {
        id: String,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub(crate) struct Task {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub project: String,
    #[serde(default = "default_manual_status")]
    pub status: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub link: String,
    #[serde(rename = "updatedAt", default)]
    pub updated_at: String,
}

fn default_manual_status() -> String {
    "backlog".to_string()
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub(crate) struct ManualStore {
    #[serde(default)]
    pub(crate) tasks: Vec<Task>,
}

fn deserialize_pending_bg<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    Ok(json_count(val.as_ref()))
}

#[derive(Deserialize, Debug, Default)]
#[serde(rename_all = "camelCase")]
struct T3Thread {
    #[serde(default)]
    thread_id: String,
    #[serde(default)]
    project_id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    link: String,
    #[serde(default)]
    settled: bool,
    #[serde(default)]
    settled_at: Option<String>,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    waiting_for_input: bool,
    #[serde(default)]
    blocked_on_thread_wait: bool,
    #[serde(default)]
    snoozed: bool,
    #[serde(default)]
    parent_thread_id: Option<String>,
    #[serde(default)]
    item_count: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_pending_bg")]
    pending_background_tasks: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ThreadEntry {
    pub thread_id: String,
    pub project_id: String,
    pub project: String,
    pub title: String,
    pub status: String,
    pub model: String,
    pub link: String,
    pub settled: bool,
    pub settled_at: Option<String>,
    pub updated_at: String,
    pub created_at: String,
    pub waiting_for_input: bool,
    pub blocked_on_thread_wait: bool,
    pub snoozed: bool,
    pub parent_thread_id: Option<String>,
    pub item_count: Option<u64>,
    #[serde(default)]
    pub pending_background_tasks: u64,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct CacheFile {
    fetched_at: String,
    threads: Vec<ThreadEntry>,
}

#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
struct AcceptanceProgress {
    total: usize,
    passed: usize,
    failed: usize,
    blocked: usize,
    pending: usize,
}

fn summarize_acceptance(items: &[task_store::AcceptanceItem]) -> Option<AcceptanceProgress> {
    if items.is_empty() {
        return None;
    }
    let mut prog = AcceptanceProgress {
        total: items.len(),
        ..Default::default()
    };
    for item in items {
        match item.status.as_str() {
            "pass" => prog.passed += 1,
            "fail" => prog.failed += 1,
            "blocked" => prog.blocked += 1,
            _ => prog.pending += 1,
        }
    }
    Some(prog)
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
struct DashboardItem {
    source: String,
    id: String,
    thread_id: Option<String>,
    project: String,
    project_id: Option<String>,
    title: String,
    status: String,
    group: String,
    group_label: String,
    owner: Option<String>,
    model: Option<String>,
    note: Option<String>,
    link: Option<String>,
    updated_at: Option<String>,
    age_seconds: Option<i64>,
    stale: bool,
    settled: Option<bool>,
    waiting_for_input: Option<bool>,
    item_count: Option<u64>,
    inbox_state: Option<String>,
    watcher_summary: Option<bool>,
    summary: Option<String>,
    completed_at: Option<String>,
    archived: bool,
    archive_candidate: bool,
    stale_after_days: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    constraints: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    acceptance_progress: Option<AcceptanceProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_background_tasks: Option<u64>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
struct CronJobView {
    id: String,
    name: String,
    enabled: bool,
    state: String,
    schedule: String,
    script: String,
    next_run_at: Option<String>,
    completed: Option<u64>,
    times: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct T3Status {
    ok: bool,
    source: String,
    error: Option<String>,
    fetched_at: Option<String>,
    thread_count: usize,
}

#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
struct InboxCounts {
    unprocessed: usize,
    verified: usize,
    dismissed: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Dashboard {
    generated_at: String,
    stale_minutes: u64,
    tasks_dir: String,
    project_filter: Option<String>,
    all: bool,
    t3: T3Status,
    inbox: InboxCounts,
    items: Vec<DashboardItem>,
    cron_jobs: Vec<CronJobView>,
    warnings: Vec<String>,
}

fn resolve_path(cli: Option<&str>, env_name: &str, default: PathBuf) -> PathBuf {
    if let Some(v) = cli.filter(|s| !s.is_empty()) {
        return expand_tilde(v);
    }
    if let Some(v) = nonempty_env(env_name) {
        return expand_tilde(&v);
    }
    default
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn todo_file_path(args: &Args) -> PathBuf {
    let xdg = nonempty_env("XDG_CONFIG_HOME")
        .map(|v| PathBuf::from(expand_tilde(&v)))
        .unwrap_or_else(|| home_dir().join(".config"));
    resolve_path(
        args.todo_file.as_deref(),
        "MUSE_OPS_TODO_FILE",
        xdg.join("muse-ops/todo.json"),
    )
}

fn tasks_dir_path(args: &Args) -> PathBuf {
    task_store::resolve_tasks_dir(args.tasks_dir.as_deref())
}

/// Sync with legacy `todo.json` when `--todo-file` / `MUSE_OPS_TODO_FILE` is set
/// or when neither `tasks_dir` nor `todo_file` is explicitly overridden.
/// When `--tasks-dir` / `MUSE_OPS_TASKS_DIR` is isolated without an explicit
/// `todo_file`, avoid touching the global default `~/.config/muse-ops/todo.json`.
fn should_sync_legacy_todo(args: &Args) -> bool {
    let explicit_todo = args
        .todo_file
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .is_some()
        || nonempty_env("MUSE_OPS_TODO_FILE").is_some();
    if explicit_todo {
        return true;
    }
    let explicit_tasks = args
        .tasks_dir
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .is_some()
        || nonempty_env("MUSE_OPS_TASKS_DIR").is_some();
    !explicit_tasks
}

fn cache_file_path(args: &Args) -> PathBuf {
    let xdg = nonempty_env("XDG_DATA_HOME")
        .map(|v| PathBuf::from(expand_tilde(&v)))
        .unwrap_or_else(|| home_dir().join(".local/share"));
    resolve_path(
        args.cache_file.as_deref(),
        "MUSE_OPS_TODO_CACHE",
        xdg.join("muse-ops/todo-cache.json"),
    )
}

fn t3_db_path(args: &Args) -> PathBuf {
    resolve_path(
        args.t3_db.as_deref(),
        "T3_DB_PATH",
        home_dir().join(".t3/userdata/statev2.sqlite"),
    )
}

fn hermes_home_path(args: &Args) -> PathBuf {
    resolve_path(
        args.hermes_home.as_deref(),
        "HERMES_HOME",
        home_dir().join(".hermes"),
    )
}

fn stale_minutes(args: &Args) -> u64 {
    args.stale_minutes
        .filter(|&v| v > 0)
        .or_else(|| {
            nonempty_env("MUSE_OPS_STALE_MINUTES")
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|&v| v > 0)
        })
        .unwrap_or(DEFAULT_STALE_MINUTES)
}

fn t3_timeout(args: &Args) -> Duration {
    let secs = args
        .t3_timeout_secs
        .filter(|&v| v > 0)
        .or_else(|| {
            nonempty_env("MUSE_OPS_T3_TIMEOUT_SECS")
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|&v| v > 0)
        })
        .unwrap_or(DEFAULT_T3_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

/// Resolve the T3 CLI: explicit arg, T3_BIN, newest ~/.t3/runtime/versions/*/t3,
/// PATH, ~/.local/bin/t3, then bare `t3`.
fn resolve_t3_bin(args: &Args) -> String {
    if let Some(v) = args.t3_bin.as_deref().filter(|s| !s.is_empty()) {
        return expand_tilde(v).to_string_lossy().into_owned();
    }
    if let Some(v) = nonempty_env("T3_BIN") {
        return expand_tilde(&v).to_string_lossy().into_owned();
    }
    if let Some(p) = latest_runtime_t3() {
        return p.to_string_lossy().into_owned();
    }
    if let Some(p) = which("t3") {
        return p.to_string_lossy().into_owned();
    }
    let local = home_dir().join(".local/bin/t3");
    if local.is_file() {
        return local.to_string_lossy().into_owned();
    }
    "t3".to_string()
}

fn version_key(name: &str) -> Vec<u64> {
    name.split('.')
        .map(|p| {
            p.chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse::<u64>()
                .unwrap_or(0)
        })
        .collect()
}

fn latest_runtime_t3() -> Option<PathBuf> {
    let root = home_dir().join(".t3/runtime/versions");
    let entries = fs::read_dir(&root).ok()?;
    let mut versions: Vec<(Vec<u64>, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let bin = entry.path().join("t3");
        if bin.is_file() {
            versions.push((version_key(&name), name, bin));
        }
    }
    versions.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    versions.pop().map(|(_, _, p)| p)
}

pub(crate) fn load_manual_store(path: &Path) -> Result<ManualStore, String> {
    if !path.exists() {
        return Ok(ManualStore::default());
    }
    let text = fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    if text.trim().is_empty() {
        return Ok(ManualStore::default());
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| format!("invalid JSON in {}: {e}", path.display()))?;
    if value.is_array() {
        let tasks: Vec<Task> = serde_json::from_value(value)
            .map_err(|e| format!("invalid task list in {}: {e}", path.display()))?;
        return Ok(ManualStore { tasks });
    }
    serde_json::from_value(value).map_err(|e| format!("invalid task store in {}: {e}", path.display()))
}

fn save_manual_store(path: &Path, store: &ManualStore) -> Result<(), String> {
    let mut json = serde_json::to_string_pretty(store)
        .map_err(|e| format!("failed to serialize task store: {e}"))?;
    json.push('\n');
    atomic_write_0600(path, json.as_bytes())
}

pub(crate) fn valid_manual_status(status: &str) -> bool {
    matches!(status, "backlog" | "active" | "waiting" | "blocked" | "done")
}

/// Compatibility mirror helpers for non-printing callers (e.g. the MCP server).
/// These keep legacy todo.json in sync with the task_store without writing to stdout.
pub(crate) fn mirror_add_manual_task(
    path: &Path,
    task: &task_store::TaskRecord,
) -> Result<bool, String> {
    with_file_lock(path, || {
        let mut store = load_manual_store(path)?;
        if store.tasks.iter().any(|t| t.id == task.id) {
            return Ok(false);
        }
        store.tasks.push(Task {
            id: task.id.clone(),
            title: task.title.clone(),
            project: if task.project.trim().is_empty() {
                "general".to_string()
            } else {
                task.project.clone()
            },
            status: task.status.clone(),
            owner: task.owner.clone(),
            note: task.note.clone(),
            link: task.links.first().cloned().unwrap_or_default(),
            updated_at: task.updated_at.clone(),
        });
        save_manual_store(path, &store)?;
        Ok(true)
    })
}

pub(crate) fn mirror_update_manual_task(
    path: &Path,
    id: &str,
    status: Option<&str>,
    note: Option<&str>,
    updated_at: &str,
) -> Result<bool, String> {
    if !path.exists() {
        return Ok(false);
    }
    with_file_lock(path, || {
        let mut store = load_manual_store(path)?;
        let Some(task) = store.tasks.iter_mut().find(|t| t.id == id) else {
            return Ok(false);
        };
        if let Some(status) = status {
            task.status = status.to_string();
        }
        if let Some(note) = note {
            task.note = note.to_string();
        }
        task.updated_at = updated_at.to_string();
        save_manual_store(path, &store)?;
        Ok(true)
    })
}

fn generate_task_id(existing: &[Task]) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut attempt = 0u32;
    loop {
        let candidate = format!("task-{:x}{:x}", nanos as u64, attempt);
        if !existing.iter().any(|t| t.id == candidate) {
            return candidate;
        }
        attempt += 1;
    }
}

fn add_task(store: &mut ManualStore, args: &Args) -> Result<(), String> {
    let (title, status, project, owner, note, link, id) = match args.action.as_ref() {
        Some(Action::Add {
            title,
            status,
            project,
            owner,
            note,
            link,
            id,
        }) => (
            title.trim().to_string(),
            status.trim().to_string(),
            project.clone(),
            owner.clone(),
            note.clone(),
            link.clone(),
            id.clone(),
        ),
        _ => return Err("internal: not an add action".to_string()),
    };
    if title.is_empty() {
        return Err("title must not be empty".to_string());
    }
    if !valid_manual_status(&status) {
        return Err(format!(
            "invalid status '{status}' (expected backlog|active|waiting|blocked|done)"
        ));
    }
    let tasks_dir = tasks_dir_path(args);
    let existing_tasks = task_store::load_all(&tasks_dir)?;
    let task_id = id
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.trim().to_string())
        .unwrap_or_else(|| generate_task_id(&store.tasks));
    if store.tasks.iter().any(|t| t.id == task_id)
        || existing_tasks.iter().any(|t| t.id == task_id)
    {
        return Err(format!("task id '{task_id}' already exists"));
    }
    let updated_at = now_iso8601();
    let project_value = project.unwrap_or_else(|| "general".to_string());
    let note_value = note.unwrap_or_default();
    let link_value = link.unwrap_or_default();
    // Task store is the entity; legacy todo.json is kept as a compatibility mirror.
    task_store::create_task(
        &tasks_dir,
        task_store::NewTaskInput {
            id: Some(task_id.clone()),
            title: title.clone(),
            project: project_value.clone(),
            status: status.clone(),
            brief: note_value.clone(),
            acceptance: Vec::new(),
            constraints: Vec::new(),
            thread_ids: Vec::new(),
            links: if link_value.trim().is_empty() {
                Vec::new()
            } else {
                vec![link_value.clone()]
            },
            stale_after_days: args.stale_after_days,
            owner: owner.clone().unwrap_or_default(),
            note: note_value.clone(),
        },
        Some(updated_at.clone()),
    )?;
    let task = Task {
        id: task_id,
        title,
        project: project_value,
        status,
        owner: owner.unwrap_or_default(),
        note: note_value,
        link: link_value,
        updated_at,
    };
    println!(
        "追加しました: {} {} (status={}, project={})",
        task.id, task.title, task.status, task.project
    );
    store.tasks.push(task);
    Ok(())
}

fn transition_task(
    store: &mut ManualStore,
    args: &Args,
    id: &str,
    new_status: &str,
    sync_legacy: bool,
) -> Result<bool, String> {
    let tasks_dir = tasks_dir_path(args);
    if sync_legacy {
        let legacy_path = todo_file_path(args);
        if legacy_path.exists() {
            let _ = task_store::migrate_legacy(&tasks_dir, &legacy_path, None);
        }
    }
    let (record, now) = task_store::with_task_lock(&tasks_dir, id, || {
        let mut record = task_store::load_task(&tasks_dir, id)?;
        let now = now_iso8601();
        record.status = new_status.to_string();
        record.updated_at = now.clone();
        record.last_activity_at = now.clone();
        if new_status == "done" {
            record.closed_at = Some(now.clone());
        } else {
            record.closed_at = None;
            if new_status == "backlog" {
                record.archived_at = None;
            }
        }
        task_store::save_task(&tasks_dir, &record)?;
        task_store::append_log(
            &tasks_dir,
            &record.id,
            &task_store::LogEntry {
                timestamp: now.clone(),
                kind: "status".to_string(),
                message: format!("status changed to {new_status} via muse-ops todo"),
                thread_id: None,
                details: None,
            },
        )?;
        Ok((record, now))
    })?;
    let mut legacy_updated = false;
    if sync_legacy {
        if let Some(task) = store.tasks.iter_mut().find(|t| t.id == id) {
            task.status = new_status.to_string();
            task.updated_at = now;
            legacy_updated = true;
        }
    }
    let verb = match new_status {
        "done" => "完了にしました",
        "backlog" => "再開しました",
        _ => "更新しました",
    };
    println!("{verb}: {} {} (status={})", record.id, record.title, new_status);
    Ok(legacy_updated)
}

fn handle_action(args: &Args) -> Result<(), String> {
    let sync_legacy = should_sync_legacy_todo(args);
    let path = todo_file_path(args);
    let run_inner = || -> Result<(), String> {
        let mut store = if sync_legacy {
            load_manual_store(&path)?
        } else {
            ManualStore::default()
        };
        let should_save_legacy = match args.action.as_ref() {
            Some(Action::Add { .. }) => {
                add_task(&mut store, args)?;
                sync_legacy
            }
            Some(Action::Done { id }) => {
                transition_task(&mut store, args, id, "done", sync_legacy)?
            }
            Some(Action::Reopen { id }) => {
                transition_task(&mut store, args, id, "backlog", sync_legacy)?
            }
            _ => return Ok(()),
        };
        if should_save_legacy {
            save_manual_store(&path, &store)?;
        }
        Ok(())
    };
    if sync_legacy {
        with_file_lock(&path, run_inner)
    } else {
        run_inner()
    }
}

fn load_project_names(db_path: &Path) -> Vec<(String, String)> {
    if !db_path.is_file() {
        return Vec::new();
    }
    let Ok(conn) = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT project_id, title FROM projection_projects WHERE deleted_at IS NULL ORDER BY created_at",
    ) else {
        return Vec::new();
    };
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    });
    let Ok(rows) = rows else {
        return Vec::new();
    };
    rows.filter_map(|r| r.ok()).collect()
}

fn project_matches(name: &str, id: &str, filter: &str) -> bool {
    let f = filter.trim().to_lowercase();
    if f.is_empty() {
        return true;
    }
    let name_l = name.to_lowercase();
    let id_l = id.to_lowercase();
    name_l == f || id_l == f || name_l.contains(&f) || id_l.contains(&f)
}

fn parse_threads(stdout: &str) -> Result<Vec<T3Thread>, String> {
    let value: Value =
        serde_json::from_str(stdout).map_err(|e| format!("invalid T3 JSON: {e}"))?;
    // Accept either a bare array or an object wrapping a `threads` array.
    let array = if value.is_array() {
        value
    } else if let Some(arr) = value.get("threads") {
        arr.clone()
    } else if let Some(arr) = value.get("items") {
        arr.clone()
    } else {
        return Err("unexpected T3 JSON shape (expected array)".to_string());
    };
    serde_json::from_value(array).map_err(|e| format!("invalid T3 thread list: {e}"))
}

fn to_entry(t: T3Thread, project_name: Option<&str>) -> ThreadEntry {
    let project = project_name
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| t.project_id.clone());
    ThreadEntry {
        thread_id: t.thread_id,
        project_id: t.project_id,
        project,
        title: t.title,
        status: t.status,
        model: t.model,
        link: t.link,
        settled: t.settled,
        settled_at: t.settled_at,
        updated_at: t.updated_at,
        created_at: t.created_at,
        waiting_for_input: t.waiting_for_input,
        blocked_on_thread_wait: t.blocked_on_thread_wait,
        snoozed: t.snoozed,
        parent_thread_id: t.parent_thread_id,
        item_count: t.item_count,
        pending_background_tasks: t.pending_background_tasks,
    }
}

fn call_t3_thread_list(
    t3_bin: &str,
    project_id: Option<&str>,
    timeout: Duration,
) -> Result<String, String> {
    let mut argv = vec!["thread", "list", "--json"];
    if let Some(pid) = project_id {
        argv.push("--project");
        argv.push(pid);
    }
    let output = run_command_timeout(t3_bin, &argv, timeout)
        .map_err(|e| format!("T3 CLI failed: {e}"))?;
    if !output.success {
        let stderr = output.stderr.trim();
        let msg = if stderr.is_empty() {
            "T3 CLI exited non-zero".to_string()
        } else {
            format!("T3 CLI failed: {}", stderr.lines().next().unwrap_or(stderr))
        };
        return Err(msg);
    }
    Ok(output.stdout)
}

fn fetch_t3_threads(
    args: &Args,
    t3_bin: &str,
    timeout: Duration,
) -> Result<(Vec<ThreadEntry>, Vec<String>), String> {
    let projects = load_project_names(&t3_db_path(args));
    let filter = args.project.as_deref().filter(|v| !v.trim().is_empty());
    let mut warnings = Vec::new();
    let mut entries = Vec::new();
    let mut seen = HashSet::new();

    if projects.is_empty() {
        let stdout = call_t3_thread_list(t3_bin, None, timeout)?;
        for t in parse_threads(&stdout)? {
            let key = t.thread_id.clone();
            if seen.insert(key) {
                entries.push(to_entry(t, None));
            }
        }
        return Ok((entries, warnings));
    }

    let selected: Vec<&(String, String)> = projects
        .iter()
        .filter(|(id, name)| match filter {
            Some(f) => project_matches(name, id, f),
            None => true,
        })
        .collect();
    let mut ok_calls = 0usize;
    let mut last_error = String::new();
    for (pid, pname) in &selected {
        match call_t3_thread_list(t3_bin, Some(pid), timeout) {
            Ok(stdout) => match parse_threads(&stdout) {
                Ok(threads) => {
                    ok_calls += 1;
                    for t in threads {
                        let key = t.thread_id.clone();
                        if seen.insert(key) {
                            let resolved = if t.project_id == *pid {
                                Some(pname.as_str())
                            } else {
                                projects
                                    .iter()
                                    .find(|(id, _)| id == &t.project_id)
                                    .map(|(_, n)| n.as_str())
                            };
                            entries.push(to_entry(t, resolved));
                        }
                    }
                }
                Err(e) => {
                    last_error = e;
                    warnings.push(format!("project {pname}: {last_error}"));
                }
            },
            Err(e) => {
                last_error = e;
                warnings.push(format!("project {pname}: {last_error}"));
            }
        }
    }
    if let Some(f) = filter {
        if selected.is_empty() {
            warnings.push(format!("project filter '{f}' matched no T3 project"));
        }
    }
    if ok_calls == 0 && !selected.is_empty() {
        return Err(if last_error.is_empty() {
            "T3 CLI returned no results".to_string()
        } else {
            last_error
        });
    }
    Ok((entries, warnings))
}

fn load_cache(path: &Path) -> Option<CacheFile> {
    let text = fs::read_to_string(path).ok()?;
    if text.trim().is_empty() {
        return None;
    }
    serde_json::from_str(&text).ok()
}

fn save_cache(path: &Path, fetched_at: &str, threads: &[ThreadEntry]) {
    let cache = CacheFile {
        fetched_at: fetched_at.to_string(),
        threads: threads.to_vec(),
    };
    if let Ok(mut json) = serde_json::to_string_pretty(&cache) {
        json.push('\n');
        let _ = atomic_write_locked(path, json.as_bytes());
    }
}

#[derive(Deserialize, Default)]
struct CronJobsFile {
    #[serde(default)]
    jobs: Vec<CronJobRaw>,
}

#[derive(Deserialize, Default)]
struct CronJobRaw {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    state: String,
    #[serde(default)]
    schedule: Option<Value>,
    #[serde(default)]
    script: Option<String>,
    #[serde(default)]
    next_run_at: Option<String>,
    #[serde(default)]
    repeat: Option<Value>,
}

fn load_cron_jobs(hermes_home: &Path) -> Vec<CronJobView> {
    let path = hermes_home.join("cron/jobs.json");
    let Ok(text) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(file) = serde_json::from_str::<CronJobsFile>(&text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for j in file.jobs {
        let schedule = j
            .schedule
            .as_ref()
            .and_then(|s| s.get("display").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string();
        let completed = j
            .repeat
            .as_ref()
            .and_then(|r| r.get("completed").and_then(|v| v.as_u64()));
        let times = j
            .repeat
            .as_ref()
            .and_then(|r| r.get("times").and_then(|v| v.as_u64()));
        out.push(CronJobView {
            id: j.id,
            name: j.name,
            enabled: j.enabled,
            state: j.state,
            schedule,
            script: j.script.unwrap_or_default(),
            next_run_at: j.next_run_at,
            completed,
            times,
        });
    }
    out
}

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Parse an RFC3339 timestamp (with `Z` or `±HH:MM` offset) into Unix seconds.
pub fn parse_rfc3339_epoch(input: &str) -> Option<i64> {
    let s = input.trim();
    if s.len() < 20 {
        return None;
    }
    let sep = s.find('T').or_else(|| s.find('t')).or_else(|| s.find(' '))?;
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
        // Find the last '+' or '-' after the time portion.
        let sign_pos = rest.rfind(|c| c == '+' || c == '-')?;
        let (time_part, off) = rest.split_at(sign_pos);
        let sign = if off.starts_with('-') { -1i64 } else { 1i64 };
        let off = &off[1..];
        let (oh, om) = off.split_once(':')?;
        let oh: i64 = oh.parse().ok()?;
        let om: i64 = om.parse().ok()?;
        (time_part, sign * (oh * 3600 + om * 60))
    };
    let mut tp = time_part.split(':');
    let hour: i64 = tp.next()?.parse().ok()?;
    let minute: i64 = tp.next()?.parse().ok()?;
    let sec_raw = tp.next()?;
    if tp.next().is_some() || !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
        return None;
    }
    let sec_str = sec_raw.split('.').next()?;
    let second: i64 = sec_str.parse().ok()?;
    if !(0..=60).contains(&second) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let local = days * 86_400 + hour * 3_600 + minute * 60 + second;
    Some(local - offset_secs)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = m as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn age_seconds(updated_at: Option<&str>, now: i64) -> Option<i64> {
    let ts = updated_at.and_then(parse_rfc3339_epoch)?;
    Some((now - ts).max(0))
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

fn classify_manual_status(status: &str) -> &'static str {
    match status {
        "active" => "running",
        "waiting" | "blocked" => "waiting",
        "done" | "archived" => "done",
        _ => "backlog",
    }
}

fn classify_t3_thread(t: &ThreadEntry) -> &'static str {
    if t.settled {
        return "done";
    }
    if t.waiting_for_input || t.snoozed {
        return "waiting";
    }
    if t.pending_background_tasks > 0 {
        return "running";
    }
    if matches!(t.status.as_str(), "running" | "starting" | "queued" | "preparing") {
        if t.blocked_on_thread_wait {
            return "waiting";
        }
        return "running";
    }
    if matches!(t.status.as_str(), "waiting" | "waiting_for_input") {
        return "waiting";
    }
    if matches!(
        t.status.as_str(),
        "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back"
    ) {
        return "review";
    }
    "review"
}

fn task_record_to_item(
    task: &task_store::TaskRecord,
    computed: &task_store::Computed,
) -> DashboardItem {
    let status = if task.status.trim().is_empty() {
        "backlog"
    } else {
        task.status.as_str()
    };
    let group = classify_manual_status(status);
    let updated = if task.updated_at.trim().is_empty() {
        None
    } else {
        Some(task.updated_at.clone())
    };
    DashboardItem {
        source: "task".to_string(),
        id: task.id.clone(),
        thread_id: task.thread_ids.first().cloned(),
        project: if task.project.trim().is_empty() {
            "general".to_string()
        } else {
            task.project.clone()
        },
        project_id: if task.project_id.trim().is_empty() {
            None
        } else {
            Some(task.project_id.clone())
        },
        title: task.title.clone(),
        status: status.to_string(),
        group: group.to_string(),
        group_label: group_label(group).to_string(),
        owner: if task.owner.is_empty() {
            None
        } else {
            Some(task.owner.clone())
        },
        model: if task.model.trim().is_empty() {
            None
        } else {
            Some(task.model.clone())
        },
        note: if task.note.is_empty() {
            None
        } else {
            Some(task.note.clone())
        },
        link: task.links.first().cloned(),
        updated_at: updated,
        age_seconds: computed.age_seconds,
        stale: computed.stale,
        settled: None,
        waiting_for_input: None,
        item_count: None,
        inbox_state: None,
        watcher_summary: None,
        summary: None,
        completed_at: task.closed_at.clone(),
        archived: computed.archived,
        archive_candidate: computed.archive_candidate,
        stale_after_days: Some(computed.stale_after_days),
        constraints: task.constraints.clone(),
        acceptance_progress: summarize_acceptance(&task.acceptance),
        pending_background_tasks: None,
    }
}

fn event_to_item(
    ev: &CompletionEvent,
    project: String,
    now: i64,
) -> DashboardItem {
    let group = if ev.is_verified() { "done" } else { "review" };
    let updated = if ev.completed_at.trim().is_empty() {
        None
    } else {
        Some(ev.completed_at.clone())
    };
    let summary = ev
        .summary
        .as_ref()
        .map(|s| {
            let trimmed = s.trim();
            if trimmed.chars().count() > 1200 {
                format!("{}…", trimmed.chars().take(1200).collect::<String>())
            } else {
                trimmed.to_string()
            }
        })
        .filter(|s| !s.is_empty());
    DashboardItem {
        source: "inbox".to_string(),
        id: ev.thread_id.clone(),
        thread_id: if ev.thread_id.is_empty() {
            None
        } else {
            Some(ev.thread_id.clone())
        },
        project,
        project_id: if ev.project_id.is_empty() {
            None
        } else {
            Some(ev.project_id.clone())
        },
        title: if ev.title.is_empty() {
            ev.thread_id.clone()
        } else {
            ev.title.clone()
        },
        status: ev.status.clone(),
        group: group.to_string(),
        group_label: group_label(group).to_string(),
        owner: None,
        model: if ev.model.is_empty() {
            None
        } else {
            Some(ev.model.clone())
        },
        note: None,
        link: if ev.link.is_empty() {
            None
        } else {
            Some(ev.link.clone())
        },
        updated_at: updated.clone(),
        age_seconds: age_seconds(updated.as_deref(), now),
        stale: false,
        settled: None,
        waiting_for_input: None,
        item_count: None,
        inbox_state: Some(ev.state.clone()),
        watcher_summary: Some(ev.watcher_summary),
        summary,
        completed_at: updated,
        archived: false,
        archive_candidate: false,
        stale_after_days: None,
        constraints: Vec::new(),
        acceptance_progress: None,
        pending_background_tasks: None,
    }
}

fn thread_to_item(t: &ThreadEntry, now: i64, stale_minutes: u64) -> DashboardItem {
    let group = classify_t3_thread(t);
    let age = age_seconds(Some(&t.updated_at), now);
    let stale = group == "running"
        && !t.settled
        && age
            .map(|a| a > (stale_minutes as i64) * 60)
            .unwrap_or(false);
    DashboardItem {
        source: "t3".to_string(),
        id: t.thread_id.clone(),
        thread_id: if t.thread_id.is_empty() {
            None
        } else {
            Some(t.thread_id.clone())
        },
        project: t.project.clone(),
        project_id: Some(t.project_id.clone()),
        title: t.title.clone(),
        status: t.status.clone(),
        group: group.to_string(),
        group_label: group_label(group).to_string(),
        owner: None,
        model: if t.model.is_empty() {
            None
        } else {
            Some(t.model.clone())
        },
        note: None,
        link: if t.link.is_empty() {
            None
        } else {
            Some(t.link.clone())
        },
        updated_at: if t.updated_at.is_empty() {
            None
        } else {
            Some(t.updated_at.clone())
        },
        age_seconds: age,
        stale,
        settled: Some(t.settled),
        waiting_for_input: Some(t.waiting_for_input),
        item_count: t.item_count,
        inbox_state: None,
        watcher_summary: None,
        summary: None,
        completed_at: None,
        archived: false,
        archive_candidate: false,
        stale_after_days: None,
        constraints: Vec::new(),
        acceptance_progress: None,
        pending_background_tasks: if t.pending_background_tasks > 0 {
            Some(t.pending_background_tasks)
        } else {
            None
        },
    }
}

fn build_dashboard(args: &Args) -> Dashboard {
    let now = now_epoch();
    let stale = stale_minutes(args);
    let mut warnings = Vec::new();
    let tasks_dir = tasks_dir_path(args);

    if should_sync_legacy_todo(args) {
        let legacy_path = todo_file_path(args);
        if legacy_path.exists() {
            if let Err(err) = task_store::migrate_legacy(&tasks_dir, &legacy_path, None) {
                warnings.push(err);
            }
        }
    }

    let mut db_synced_report: Option<task_store::SyncReport> = None;
    if task_store::should_auto_sync_t3(
        args.t3_db.as_deref(),
        args.tasks_dir.as_deref(),
        args.no_sync,
    ) {
        let db_path = t3_db_path(args);
        match task_store::auto_sync_t3_if_available(&tasks_dir, &db_path) {
            Ok(rep) => db_synced_report = rep,
            Err(err) => warnings.push(err),
        }
    }

    let stored_tasks = match task_store::load_all(&tasks_dir) {
        Ok(tasks) => tasks,
        Err(err) => {
            warnings.push(err);
            Vec::new()
        }
    };

    let (threads, t3_status) = if let Some(rep) = &db_synced_report {
        (
            Vec::new(),
            T3Status {
                ok: true,
                source: "sqlite".to_string(),
                error: None,
                fetched_at: Some(now_iso8601()),
                thread_count: rep.scanned_top_level,
            },
        )
    } else {
        let t3_bin = resolve_t3_bin(args);
        let timeout = t3_timeout(args);
        let cache_path = cache_file_path(args);

        match fetch_t3_threads(args, &t3_bin, timeout) {
            Ok((threads, fetch_warnings)) => {
                warnings.extend(fetch_warnings);
                let fetched_at = now_iso8601();
                save_cache(&cache_path, &fetched_at, &threads);
                let count = threads.len();
                (
                    threads,
                    T3Status {
                        ok: true,
                        source: "live".to_string(),
                        error: None,
                        fetched_at: Some(fetched_at),
                        thread_count: count,
                    },
                )
            }
            Err(err) => {
                if let Some(cache) = load_cache(&cache_path) {
                    let count = cache.threads.len();
                    (
                        cache.threads,
                        T3Status {
                            ok: false,
                            source: "cache".to_string(),
                            error: Some(err),
                            fetched_at: Some(cache.fetched_at),
                            thread_count: count,
                        },
                    )
                } else {
                    (
                        Vec::new(),
                        T3Status {
                            ok: false,
                            source: "none".to_string(),
                            error: Some(err),
                            fetched_at: None,
                            thread_count: 0,
                        },
                    )
                }
            }
        }
    };

    let mut manual_claimed_threads: HashSet<String> = HashSet::new();
    let mut all_task_claimed_threads: HashSet<String> = HashSet::new();
    let mut task_by_thread: BTreeMap<String, &task_store::TaskRecord> = BTreeMap::new();
    for task in &stored_tasks {
        for tid in &task.thread_ids {
            all_task_claimed_threads.insert(tid.clone());
            if task.source == "t3" {
                task_by_thread.entry(tid.clone()).or_insert(task);
            } else {
                manual_claimed_threads.insert(tid.clone());
                task_by_thread.insert(tid.clone(), task);
            }
        }
    }

    let events = if crate::features::is_enabled_current("event_inbox") {
        let events_path = events::resolve_events_path(args.events_file.as_deref());
        match events::load_events(&events_path) {
            Ok(events) => events,
            Err(err) => {
                warnings.push(err);
                Vec::new()
            }
        }
    } else {
        // event_inbox feature disabled: skip reading the inbox file.
        Vec::new()
    };
    let mut inbox_counts = InboxCounts::default();
    for ev in &events {
        match ev.state.as_str() {
            "verified" => inbox_counts.verified += 1,
            "dismissed" => inbox_counts.dismissed += 1,
            _ => inbox_counts.unprocessed += 1,
        }
    }
    let project_name_map: BTreeMap<String, String> =
        load_project_names(&t3_db_path(args)).into_iter().collect();
    let event_project = |ev: &CompletionEvent| -> String {
        if let Some(task) = task_by_thread.get(&ev.thread_id) {
            if !task.project.trim().is_empty() {
                return task.project.clone();
            }
        }
        if let Some(thread) = threads.iter().find(|t| t.thread_id == ev.thread_id) {
            return thread.project.clone();
        }
        if !ev.project.is_empty() {
            return ev.project.clone();
        }
        project_name_map
            .get(&ev.project_id)
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if ev.project_id.is_empty() {
                    "unknown".to_string()
                } else {
                    ev.project_id.clone()
                }
            })
    };

    let project_filter = args.project.as_deref().filter(|v| !v.trim().is_empty());
    let mut items = Vec::new();
    let mut handled_event_threads: HashSet<String> = HashSet::new();
    let mut unprocessed_event_threads: HashSet<String> = HashSet::new();
    let mut verified_event_threads: HashSet<String> = HashSet::new();
    for ev in &events {
        if ev.state == "dismissed" {
            continue;
        }
        handled_event_threads.insert(ev.thread_id.clone());
        if ev.is_verified() {
            verified_event_threads.insert(ev.thread_id.clone());
            if all_task_claimed_threads.contains(&ev.thread_id) {
                // Represented by its linked task record (avoid duplicate rows under --all).
                continue;
            }
            if !args.all {
                continue;
            }
            let project = event_project(ev);
            if let Some(f) = project_filter {
                if !project_matches(&project, &ev.project_id, f) {
                    continue;
                }
            }
            items.push(event_to_item(ev, project, now));
            continue;
        }

        unprocessed_event_threads.insert(ev.thread_id.clone());
        let project = event_project(ev);
        if let Some(f) = project_filter {
            let matches_ev = project_matches(&project, &ev.project_id, f);
            let matches_task = task_by_thread
                .get(&ev.thread_id)
                .map(|t| {
                    project_matches(&t.project, &t.id, f)
                        || (!t.project_id.is_empty() && project_matches(&t.project, &t.project_id, f))
                })
                .unwrap_or(false);
            if !matches_ev && !matches_task {
                continue;
            }
        }
        let mut item = event_to_item(ev, project, now);
        if let Some(linked_task) = task_by_thread.get(&ev.thread_id) {
            if item.constraints.is_empty() {
                item.constraints = linked_task.constraints.clone();
            }
            if item.acceptance_progress.is_none() {
                item.acceptance_progress = summarize_acceptance(&linked_task.acceptance);
            }
            if item.link.is_none() {
                item.link = linked_task.links.first().cloned();
            }
            if item.model.is_none() && !linked_task.model.trim().is_empty() {
                item.model = Some(linked_task.model.clone());
            }
        }
        items.push(item);
    }
    for task in &stored_tasks {
        if task.source == "t3"
            && !task.thread_ids.is_empty()
            && task
                .thread_ids
                .iter()
                .all(|tid| manual_claimed_threads.contains(tid))
        {
            continue;
        }
        if !task.thread_ids.is_empty()
            && task
                .thread_ids
                .iter()
                .all(|tid| unprocessed_event_threads.contains(tid))
        {
            continue;
        }
        if let Some(f) = project_filter {
            let matched = project_matches(&task.project, &task.id, f)
                || (!task.project_id.is_empty()
                    && project_matches(&task.project, &task.project_id, f));
            if !matched {
                continue;
            }
        }
        let computed = task_store::compute(task, now, args.stale_after_days);
        if !args.all && !computed.default_visible {
            continue;
        }
        let mut item = task_record_to_item(task, &computed);
        if task
            .thread_ids
            .iter()
            .any(|tid| verified_event_threads.contains(tid))
        {
            item.inbox_state = Some("verified".to_string());
        }
        items.push(item);
    }
    for thread in &threads {
        if handled_event_threads.contains(&thread.thread_id)
            || all_task_claimed_threads.contains(&thread.thread_id)
        {
            continue;
        }
        if thread
            .parent_thread_id
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
            || thread.thread_id.starts_with("thread:subagent:")
            || thread.thread_id.starts_with("thread:delegated-task:")
        {
            continue;
        }
        if thread.settled && !args.all {
            continue;
        }
        if let Some(f) = project_filter {
            if !project_matches(&thread.project, &thread.project_id, f) {
                continue;
            }
        }
        items.push(thread_to_item(thread, now, stale));
    }

    let group_rank = |g: &str| GROUP_ORDER.iter().position(|&x| x == g).unwrap_or(99);
    let review_priority = |item: &DashboardItem| -> u8 {
        if item.group == "review" && item.source == "inbox" && item.inbox_state.as_deref() == Some("unprocessed") {
            0
        } else {
            1
        }
    };
    items.sort_by(|a, b| {
        group_rank(&a.group)
            .cmp(&group_rank(&b.group))
            .then_with(|| review_priority(a).cmp(&review_priority(b)))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.title.cmp(&b.title))
    });

    let cron_jobs = load_cron_jobs(&hermes_home_path(args));

    Dashboard {
        generated_at: now_iso8601(),
        stale_minutes: stale,
        tasks_dir: tasks_dir.to_string_lossy().into_owned(),
        project_filter: project_filter.map(str::to_string),
        all: args.all,
        t3: t3_status,
        inbox: inbox_counts,
        items,
        cron_jobs,
        warnings,
    }
}

fn render_human(dash: &Dashboard) -> String {
    let mut out = String::new();
    out.push_str("=== Muse TODO ダッシュボード ===\n");
    out.push_str(&format!("生成: {}\n", dash.generated_at));
    let t3_line = match dash.t3.source.as_str() {
        "sqlite" => format!("T3: sqlite ({} top-level threads)", dash.t3.thread_count),
        "live" => format!("T3: live ({} threads)", dash.t3.thread_count),
        "cache" => format!(
            "T3: キャッシュ (fetchedAt: {}, {} threads) — {}",
            dash.t3.fetched_at.as_deref().unwrap_or("-"),
            dash.t3.thread_count,
            dash.t3.error.as_deref().unwrap_or("T3 CLI unavailable")
        ),
        _ => format!(
            "T3: 取得不可 ({}) — 手動タスクのみ表示",
            dash.t3.error.as_deref().unwrap_or("unknown error")
        ),
    };
    out.push_str(&t3_line);
    out.push('\n');
    if let Some(f) = &dash.project_filter {
        out.push_str(&format!("プロジェクト絞り込み: {f}\n"));
    }
    if dash.all {
        out.push_str("settle済みT3スレッド・stale/archivedタスクも表示\n");
    }
    out.push_str(&format!(
        "stale閾値: {}分 / 表示件数: {}\n",
        dash.stale_minutes,
        dash.items.len()
    ));
    if dash.inbox.unprocessed + dash.inbox.verified + dash.inbox.dismissed > 0 {
        out.push_str(&format!(
            "完了イベント受信箱: 未処理 {} / 検証済み {} / 却下 {}\n",
            dash.inbox.unprocessed, dash.inbox.verified, dash.inbox.dismissed
        ));
    }
    if !dash.warnings.is_empty() {
        for w in &dash.warnings {
            out.push_str(&format!("警告: {w}\n"));
        }
    }
    out.push('\n');

    let mut grouped: BTreeMap<&str, Vec<&DashboardItem>> = BTreeMap::new();
    for item in &dash.items {
        grouped.entry(item.group.as_str()).or_default().push(item);
    }
    for group in GROUP_ORDER {
        let list = grouped.get(group).cloned().unwrap_or_default();
        out.push_str(&format!("■ {} ({})\n", group_label(group), list.len()));
        if list.is_empty() {
            out.push_str("  (なし)\n");
        }
        for item in list {
            let src = match item.source.as_str() {
                "t3" => "T3",
                "inbox" => "INBOX",
                "task" => "TASK",
                _ => "手動",
            };
            out.push_str(&format!("  - [{src}][{}] {}\n", item.project, item.title));
            let mut meta = vec![format!("status={}", item.status)];
            if let Some(state) = &item.inbox_state {
                meta.push(format!("inbox={state}"));
                if state == "unprocessed" {
                    meta.push("自動通知（未検証）".to_string());
                } else if state == "verified" {
                    meta.push("検証済み".to_string());
                }
            }
            if let Some(has_summary) = item.watcher_summary {
                meta.push(format!("watcherSummary={}", if has_summary { "あり" } else { "なし" }));
            }
            if let Some(model) = &item.model {
                meta.push(format!("model={model}"));
            }
            if let Some(owner) = &item.owner {
                meta.push(format!("owner={owner}"));
            }
            if let Some(age) = item.age_seconds {
                meta.push(format!("更新={}前", format_age(age)));
            } else if item.updated_at.is_none() {
                meta.push("更新=不明".to_string());
            }
            if item.stale {
                if let Some(days) = item.stale_after_days {
                    meta.push(format!("STALE(>={days}日)"));
                } else {
                    meta.push(format!("STALE(>{}分)", dash.stale_minutes));
                }
            }
            if item.archived {
                meta.push("ARCHIVED".to_string());
            }
            if item.archive_candidate {
                meta.push(format!(
                    "ARCHIVE候補(>{}日)",
                    task_store::ARCHIVE_CANDIDATE_DAYS
                ));
            }
            out.push_str(&format!("      {}\n", meta.join(" / ")));
            if !item.constraints.is_empty() {
                out.push_str(&format!("      制約: {}\n", item.constraints.join(" / ")));
            }
            if let Some(note) = &item.note {
                out.push_str(&format!("      note: {note}\n"));
            }
            if let Some(summary) = &item.summary {
                out.push_str(&format!("      自動要約（未検証）: {}\n", summary.replace('\n', " ")));
            }
            if let Some(link) = &item.link {
                out.push_str(&format!("      link: {link}\n"));
            }
            if let Some(tid) = &item.thread_id {
                out.push_str(&format!("      threadId: {tid}\n"));
            }
        }
        out.push('\n');
    }

    if !dash.cron_jobs.is_empty() {
        let enabled: Vec<&CronJobView> = dash.cron_jobs.iter().filter(|j| j.enabled).collect();
        let paused = dash.cron_jobs.len() - enabled.len();
        out.push_str(&format!(
            "■ 自動化・監視 (Hermes cron): 有効 {} / 一時停止 {}\n",
            enabled.len(),
            paused
        ));
        for job in enabled {
            let progress = match (job.completed, job.times) {
                (Some(c), Some(t)) => format!(" [{c}/{t}]"),
                (Some(c), None) => format!(" [{c}]"),
                _ => String::new(),
            };
            out.push_str(&format!(
                "  - {} ({}) state={} id={}{}\n",
                job.name, job.schedule, job.state, job.id, progress
            ));
        }
        out.push('\n');
    }
    out
}

fn html_escape(input: &str) -> String {
    let mut s = String::with_capacity(input.len());
    for c in input.chars() {
        match c {
            '&' => s.push_str("&amp;"),
            '<' => s.push_str("&lt;"),
            '>' => s.push_str("&gt;"),
            '"' => s.push_str("&quot;"),
            '\'' => s.push_str("&#39;"),
            _ => s.push(c),
        }
    }
    s
}

fn render_html(dash: &Dashboard) -> String {
    let mut body = String::new();
    for group in GROUP_ORDER {
        body.push_str(&format!(
            "<section><h2>{} <span class=\"count\">{}</span></h2>",
            group_label(group),
            dash.items.iter().filter(|i| i.group == group).count()
        ));
        let list: Vec<&DashboardItem> = dash.items.iter().filter(|i| i.group == group).collect();
        if list.is_empty() {
            body.push_str("<p class=\"empty\">なし</p>");
        }
        for item in list {
            let title = html_escape(&item.title);
            body.push_str("<article class=\"item\">");
            body.push_str(&format!(
                "<div class=\"title\">{}<span class=\"badge project\">{}</span><span class=\"badge src\">{}</span>{}{}{}</div>",
                title,
                html_escape(&item.project),
                match item.source.as_str() {
                    "t3" => "T3",
                    "inbox" => "INBOX",
                    "task" => "TASK",
                    _ => "手動",
                },
                if item.stale { "<span class=\"badge stale\">STALE</span>" } else { "" },
                if item.archived { "<span class=\"badge stale\">ARCHIVED</span>" } else { "" },
                if item.archive_candidate { "<span class=\"badge stale\">ARCHIVE候補</span>" } else { "" }
            ));
            if let Some(state) = &item.inbox_state {
                let label = if state == "unprocessed" { "自動通知（未検証）" } else { "検証済み" };
                body.push_str(&format!(
                    "<div class=\"meta\">inbox={} / {}</div>",
                    html_escape(state),
                    label
                ));
            }
            body.push_str("<div class=\"meta\">");
            body.push_str(&format!("status={} ", html_escape(&item.status)));
            if let Some(m) = &item.model {
                body.push_str(&format!("model={} ", html_escape(m)));
            }
            if let Some(owner) = &item.owner {
                body.push_str(&format!("owner={} ", html_escape(owner)));
            }
            if let Some(age) = item.age_seconds {
                body.push_str(&format!("更新={}前 ", format_age(age)));
            }
            if item.stale {
                body.push_str("STALE ");
            }
            body.push_str("</div>");
            if let Some(note) = &item.note {
                body.push_str(&format!("<div class=\"note\">{}</div>", html_escape(note)));
            }
            if let Some(summary) = &item.summary {
                body.push_str(&format!(
                    "<div class=\"note\">自動要約（未検証）: {}</div>",
                    html_escape(summary)
                ));
            }
            if let Some(link) = &item.link {
                body.push_str(&format!(
                    "<div class=\"link\"><a href=\"{}\">{}</a></div>",
                    html_escape(link),
                    html_escape(link)
                ));
            }
            if let Some(tid) = &item.thread_id {
                body.push_str(&format!(
                    "<div class=\"id\">threadId: {}</div>",
                    html_escape(tid)
                ));
            }
            body.push_str("</article>");
        }
        body.push_str("</section>");
    }
    let t3_note = html_escape(&format!(
        "T3: {} / threads={} / fetchedAt={}",
        dash.t3.source,
        dash.t3.thread_count,
        dash.t3.fetched_at.as_deref().unwrap_or("-")
    ));
    let error_html = dash
        .t3
        .error
        .as_ref()
        .map(|e| format!("<p class=\"error\">{}</p>", html_escape(e)))
        .unwrap_or_default();
    let enabled = dash.cron_jobs.iter().filter(|j| j.enabled).count();
    let paused = dash.cron_jobs.len() - enabled;
    let cron_html = if dash.cron_jobs.is_empty() {
        String::new()
    } else {
        let mut c = format!(
            "<section><h2>自動化・監視 (Hermes cron)</h2><p>有効 {enabled} / 一時停止 {paused}</p><ul>"
        );
        for job in dash.cron_jobs.iter().filter(|j| j.enabled) {
            c.push_str(&format!(
                "<li>{} <span class=\"id\">({}) id={}</span></li>",
                html_escape(&job.name),
                html_escape(&job.schedule),
                html_escape(&job.id)
            ));
        }
        c.push_str("</ul></section>");
        c
    };
    format!(
        "<!doctype html><html lang=\"ja\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Muse TODO</title><style>body{{font-family:system-ui,sans-serif;max-width:980px;margin:0 auto;padding:16px;background:#111;color:#eee}}h1{{font-size:1.4rem}}h2{{font-size:1.1rem;border-bottom:1px solid #333;padding-bottom:4px;margin-top:24px}}.count{{color:#888;font-size:.9rem}}.item{{background:#1c1c1c;border:1px solid #2a2a2a;border-radius:8px;padding:10px;margin:8px 0}}.title{{font-weight:600}}.badge{{display:inline-block;font-size:.75rem;padding:1px 6px;border-radius:999px;margin-left:6px;background:#333}}.stale{{background:#7a2e1d}}.meta{{color:#aaa;font-size:.85rem;margin-top:4px}}.note,.link,.id{{font-size:.82rem;color:#bbb;margin-top:3px;word-break:break-all}}.empty{{color:#666}}.error{{color:#f88}}</style></head><body><h1>Muse TODO ダッシュボード</h1><p>{generated} / {t3_note} / stale閾値 {stale}分</p>{error_html}{body}{cron_html}</body></html>",
        generated = html_escape(&dash.generated_at),
        t3_note = t3_note,
        stale = dash.stale_minutes,
        error_html = error_html,
        body = body,
        cron_html = cron_html
    )
}

pub fn run(args: &Args) -> i32 {
    match args.action.as_ref() {
        Some(Action::Add { .. }) | Some(Action::Done { .. }) | Some(Action::Reopen { .. }) => {
            match handle_action(args) {
                Ok(()) => 0,
                Err(err) => {
                    eprintln!("error: {err}");
                    1
                }
            }
        }
        _ => {
            let dash = build_dashboard(args);
            if args.json {
                match serde_json::to_string_pretty(&dash) {
                    Ok(s) => {
                        println!("{s}");
                        0
                    }
                    Err(err) => {
                        eprintln!("error: failed to serialize dashboard: {err}");
                        1
                    }
                }
            } else if args.html {
                println!("{}", render_html(&dash));
                0
            } else {
                print!("{}", render_human(&dash));
                0
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rfc3339_handles_z_fraction_and_offset() {
        assert_eq!(parse_rfc3339_epoch("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_epoch("1970-01-01T00:00:00.000Z"),
            Some(0)
        );
        assert_eq!(
            parse_rfc3339_epoch("1970-01-02T00:00:00+09:00"),
            Some(86_400 - 9 * 3600)
        );
        assert_eq!(
            parse_rfc3339_epoch("2024-01-01T00:00:00Z"),
            Some(1_704_067_200)
        );
        assert!(parse_rfc3339_epoch("not a timestamp").is_none());
    }

    #[test]
    fn parse_threads_accepts_array_and_wrapped_shape() {
        let arr = r#"[{"threadId":"t1","projectId":"p1","title":"A","status":"running","model":"m","settled":false,"updatedAt":"2026-01-01T00:00:00Z"}]"#;
        let threads = parse_threads(arr).unwrap();
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].thread_id, "t1");
        assert_eq!(threads[0].status, "running");
        assert!(!threads[0].settled);

        let wrapped = format!(r#"{{"threads":{arr}}}"#);
        assert_eq!(parse_threads(&wrapped).unwrap().len(), 1);
        assert!(parse_threads("{}").is_err());
        assert!(parse_threads("not json").is_err());
    }

    #[test]
    fn classification_covers_groups_and_stale() {
        let make = |status: &str, settled: bool, waiting: bool, updated: &str| ThreadEntry {
            thread_id: "t".into(),
            project_id: "p".into(),
            project: "proj".into(),
            title: "T".into(),
            status: status.into(),
            model: "m".into(),
            link: "l".into(),
            settled,
            settled_at: None,
            updated_at: updated.into(),
            created_at: updated.into(),
            waiting_for_input: waiting,
            blocked_on_thread_wait: false,
            snoozed: false,
            parent_thread_id: None,
            item_count: None,
            pending_background_tasks: 0,
        };
        let now = 10_000i64; // arbitrary
        let running = make("running", false, false, "");
        assert_eq!(classify_t3_thread(&running), "running");
        assert!(thread_to_item(&running, now, 30).stale == false);

        let old_ts = now - 31 * 60;
        let stale_updated = format_timestamp_for_test(old_ts);
        let stale = make("running", false, false, &stale_updated);
        let item = thread_to_item(&stale, now, 30);
        assert_eq!(item.group, "running");
        assert!(item.stale);

        let waiting = make("running", false, true, "");
        assert_eq!(classify_t3_thread(&waiting), "waiting");
        let completed = make("completed", false, false, "");
        assert_eq!(classify_t3_thread(&completed), "review");
        let failed = make("failed", false, false, "");
        assert_eq!(classify_t3_thread(&failed), "review");
        let settled = make("completed", true, false, "");
        assert_eq!(classify_t3_thread(&settled), "done");
        assert_eq!(classify_manual_status("active"), "running");
        assert_eq!(classify_manual_status("blocked"), "waiting");
        assert_eq!(classify_manual_status("waiting"), "waiting");
        assert_eq!(classify_manual_status("backlog"), "backlog");
        assert_eq!(classify_manual_status("done"), "done");
    }

    fn format_timestamp_for_test(epoch: i64) -> String {
        // Inverse of days_from_civil for UTC.
        let days = epoch.div_euclid(86_400);
        let rem = epoch.rem_euclid(86_400);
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
            rem / 3600,
            (rem % 3600) / 60,
            rem % 60
        )
    }

    #[test]
    fn manual_store_load_save_and_accepts_bare_array() {
        let dir = std::env::temp_dir().join(format!(
            "muse-ops-todo-unit-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("todo.json");
        assert!(load_manual_store(&path).unwrap().tasks.is_empty());

        let store = ManualStore {
            tasks: vec![Task {
                id: "a1".into(),
                title: "Task".into(),
                project: "proj".into(),
                status: "active".into(),
                owner: "muse".into(),
                note: "n".into(),
                link: "https://example.test".into(),
                updated_at: "2026-01-01T00:00:00Z".into(),
            }],
        };
        save_manual_store(&path, &store).unwrap();
        let loaded = load_manual_store(&path).unwrap();
        assert_eq!(loaded.tasks.len(), 1);
        assert_eq!(loaded.tasks[0].title, "Task");
        assert_eq!(loaded.tasks[0].status, "active");

        fs::write(
            &path,
            r#"[{"id":"b2","title":"Bare array","status":"waiting"}]"#,
        )
        .unwrap();
        let loaded = load_manual_store(&path).unwrap();
        assert_eq!(loaded.tasks[0].id, "b2");
        assert_eq!(loaded.tasks[0].project, "");

        fs::write(&path, "{broken").unwrap();
        assert!(load_manual_store(&path).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn project_filter_matches_name_id_and_substring() {
        assert!(project_matches("haribote-muse", "id-1", "haribote-muse"));
        assert!(project_matches("haribote-muse", "id-1", "HARIBOTE"));
        assert!(project_matches("No project", "2a8dd", "2a8dd"));
        assert!(!project_matches("haribote-muse", "id-1", "fuwarig"));
    }
}
