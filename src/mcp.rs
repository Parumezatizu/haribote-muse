use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use clap::Args as ClapArgs;
use serde_json::{json, Map, Value};

use crate::events;
use crate::task_store;
use crate::todo;
use crate::util::{expand_tilde, nonempty_env, now_iso8601};

const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
const BRIEF_MAX_BYTES: usize = 32 * 1024;
const CRON_PROMPT_MAX_CHARS: usize = 500;
const TASK_LIST_DEFAULT_LIMIT: usize = 50;
const TASK_LIST_MAX_LIMIT: usize = 500;
const INBOX_LIST_DEFAULT_LIMIT: usize = 20;
const INBOX_LIST_MAX_LIMIT: usize = 200;
const TASK_GET_DEFAULT_LOG_LIMIT: usize = 50;

#[derive(ClapArgs, Debug, Clone)]
pub struct Args {
    /// Expose only read-only tools and reject write tool calls
    #[arg(long)]
    pub read_only: bool,
    /// Task store root (default: ~/.local/share/muse-ops/tasks; overrides MUSE_OPS_TASKS_DIR)
    #[arg(long)]
    pub tasks_dir: Option<String>,
    /// Manual task store (default: ~/.config/muse-ops/todo.json; overrides MUSE_OPS_TODO_FILE)
    #[arg(long)]
    pub todo_file: Option<String>,
    /// Path to completion events JSONL (overrides MUSE_OPS_EVENTS_FILE)
    #[arg(long)]
    pub events_file: Option<String>,
    /// Hermes home directory for cron inspection (default: ~/.hermes)
    #[arg(long)]
    pub hermes_home: Option<String>,
    /// Only expose the listed tools (comma-separated or repeatable; --enable-tool is an alias)
    #[arg(
        long = "allow-tools",
        visible_alias = "enable-tool",
        value_delimiter = ','
    )]
    pub allow_tools: Vec<String>,
}

struct Ctx {
    tasks_dir: PathBuf,
    todo_file: PathBuf,
    events_path: PathBuf,
    hermes_home: PathBuf,
    read_only: bool,
    allowed: Option<BTreeSet<String>>,
    mirror_legacy: bool,
}

struct ToolDef {
    name: &'static str,
    description: &'static str,
    input_schema: Value,
    write: bool,
}

fn tool_defs() -> Vec<ToolDef> {
    let status_list_schema = |desc: &str| {
        json!({
            "oneOf": [
                {"type": "string"},
                {"type": "array", "items": {"type": "string"}}
            ],
            "description": desc
        })
    };
    vec![
        ToolDef {
            name: "muse_todo_list",
            description: "List manual TODO tasks from the task store. `project` matches partially (case-insensitive substring of project/projectId). Archived tasks are excluded unless includeArchived is true.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "status": status_list_schema("Filter by status (backlog|active|waiting|blocked|done); may be a string or an array of strings"),
                    "project": {"type": "string", "description": "Case-insensitive partial match against project name or projectId"},
                    "includeArchived": {"type": "boolean", "description": "Include archived tasks (default false)"}
                },
                "additionalProperties": false
            }),
            write: false,
        },
        ToolDef {
            name: "muse_tasks_list",
            description: "List tasks in task_store, including T3-synced tasks. `project` matches partially (case-insensitive substring of project/projectId).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "status": status_list_schema("Filter by status (backlog|active|waiting|blocked|done|archived); may be a string or an array of strings"),
                    "source": {"type": "string", "enum": ["manual", "t3"], "description": "Filter by task source"},
                    "project": {"type": "string", "description": "Case-insensitive partial match against project name or projectId"},
                    "limit": {"type": "integer", "minimum": 0, "description": "Maximum number of tasks to return (default 50, max 500)"},
                    "includeArchived": {"type": "boolean", "description": "Include archived tasks (default false)"}
                },
                "additionalProperties": false
            }),
            write: false,
        },
        ToolDef {
            name: "muse_task_get",
            description: "Get one task with its artifacts, the last log entries (default 50), and the beginning of brief.md (up to 32KB).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "Task id"},
                    "logLimit": {"type": "integer", "minimum": 0, "description": "Number of most recent log entries to return (default 50)"}
                },
                "required": ["id"],
                "additionalProperties": false
            }),
            write: false,
        },
        ToolDef {
            name: "muse_inbox_list",
            description: "List completion inbox events, sorted by completedAt descending (empty completedAt is treated as newest/tail).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "state": {"type": "string", "enum": ["unprocessed", "verified", "dismissed"], "description": "Filter by event state"},
                    "status": {"type": "string", "description": "Filter by status (completed|failed|interrupted, ...)"},
                    "limit": {"type": "integer", "minimum": 0, "description": "Maximum number of events to return (default 20, max 200)"}
                },
                "additionalProperties": false
            }),
            write: false,
        },
        ToolDef {
            name: "muse_cron_list",
            description: "List Hermes cron jobs from <hermes_home>/cron/jobs.json. Returns an empty list with a note when the file is missing.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "includeDisabled": {"type": "boolean", "description": "Include disabled jobs (default true)"},
                    "enabledOnly": {"type": "boolean", "description": "Only return enabled jobs (default false)"}
                },
                "additionalProperties": false
            }),
            write: false,
        },
        ToolDef {
            name: "muse_todo_create",
            description: "Create a manual TODO task in task_store and mirror it into legacy todo.json when applicable.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string", "description": "Task title (required, non-empty)"},
                    "status": {"type": "string", "enum": ["backlog", "active", "waiting", "blocked", "done"], "description": "Task status (default backlog)"},
                    "project": {"type": "string", "description": "Project name (default general)"},
                    "note": {"type": "string", "description": "Task note"},
                    "link": {"type": "string", "description": "Task link URL"},
                    "owner": {"type": "string", "description": "Task owner"}
                },
                "required": ["title"],
                "additionalProperties": false
            }),
            write: true,
        },
        ToolDef {
            name: "muse_todo_update",
            description: "Update a manual TODO task status and/or note. At least one of status or note (non-empty) is required.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "Task id"},
                    "status": {"type": "string", "enum": ["backlog", "active", "waiting", "blocked", "done"], "description": "New status"},
                    "note": {"type": "string", "description": "New note (empty string is ignored)"}
                },
                "required": ["id"],
                "additionalProperties": false
            }),
            write: true,
        },
        ToolDef {
            name: "muse_task_note",
            description: "Append/replace the note on a task via task_store::append_note.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "Task id"},
                    "text": {"type": "string", "description": "Note text (required, non-empty)"}
                },
                "required": ["id", "text"],
                "additionalProperties": false
            }),
            write: true,
        },
        ToolDef {
            name: "muse_inbox_verify",
            description: "Mark a completion inbox event as verified. Only call after verifying actual artifacts/threads yourself; this records that the parent verified them.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "thread_id": {"type": "string", "description": "T3 thread id of the event"}
                },
                "required": ["thread_id"],
                "additionalProperties": false
            }),
            write: true,
        },
        ToolDef {
            name: "muse_inbox_dismiss",
            description: "Dismiss a completion inbox event with a non-empty reason.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "thread_id": {"type": "string", "description": "T3 thread id of the event"},
                    "reason": {"type": "string", "description": "Dismiss reason (required, non-empty)"}
                },
                "required": ["thread_id", "reason"],
                "additionalProperties": false
            }),
            write: true,
        },
    ]
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn resolve_path(cli: Option<&str>, env_name: &str, default: PathBuf) -> PathBuf {
    if let Some(v) = cli.filter(|s| !s.trim().is_empty()) {
        return expand_tilde(v);
    }
    if let Some(v) = nonempty_env(env_name) {
        return expand_tilde(&v);
    }
    default
}

fn todo_file_path(args: &Args) -> PathBuf {
    let xdg = nonempty_env("XDG_CONFIG_HOME")
        .map(|v| expand_tilde(&v))
        .unwrap_or_else(|| home_dir().join(".config"));
    resolve_path(
        args.todo_file.as_deref(),
        "MUSE_OPS_TODO_FILE",
        xdg.join("muse-ops/todo.json"),
    )
}

fn hermes_home_path(args: &Args) -> PathBuf {
    if let Some(v) = args.hermes_home.as_deref().filter(|s| !s.trim().is_empty()) {
        return expand_tilde(v);
    }
    if let Some(v) = nonempty_env("MUSE_OPS_HERMES_HOME") {
        return expand_tilde(&v);
    }
    if let Some(v) = nonempty_env("HERMES_HOME") {
        return expand_tilde(&v);
    }
    home_dir().join(".hermes")
}

fn should_mirror_legacy(args: &Args, todo_path: &Path) -> bool {
    if todo_path.exists() {
        return true;
    }
    let explicit_todo = args
        .todo_file
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
        || nonempty_env("MUSE_OPS_TODO_FILE").is_some();
    if explicit_todo {
        return true;
    }
    let explicit_tasks = args
        .tasks_dir
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
        || nonempty_env("MUSE_OPS_TASKS_DIR").is_some();
    !explicit_tasks
}

fn tool_available(ctx: &Ctx, def: &ToolDef) -> bool {
    if ctx.read_only && def.write {
        return false;
    }
    if let Some(allowed) = &ctx.allowed {
        return allowed.contains(def.name);
    }
    true
}

fn tool_error(message: &str) -> Value {
    json!({
        "content": [{"type": "text", "text": format!("error: {message}")}],
        "isError": true
    })
}

fn tool_result(value: Value) -> Value {
    let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| "null".to_string());
    json!({
        "content": [{"type": "text", "text": text}],
        "structuredContent": value,
        "isError": false
    })
}

fn write_message<W: Write>(out: &mut W, value: &Value) {
    if let Ok(line) = serde_json::to_string(value) {
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

fn write_error<W: Write>(out: &mut W, id: Value, code: i64, message: &str) {
    write_message(
        out,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message}
        }),
    );
}

// ---- argument helpers ----

fn parse_args(arguments: Option<&Value>) -> Result<Map<String, Value>, String> {
    match arguments {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map.clone()),
        Some(_) => Err("arguments must be a JSON object".to_string()),
    }
}

fn arg_str_opt(args: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("argument '{key}' must be a string")),
    }
}

fn arg_str_required(args: &Map<String, Value>, key: &str) -> Result<String, String> {
    let value =
        arg_str_opt(args, key)?.ok_or_else(|| format!("missing required argument '{key}'"))?;
    if value.trim().is_empty() {
        return Err(format!("argument '{key}' must not be empty"));
    }
    Ok(value.trim().to_string())
}

fn arg_bool_opt(args: &Map<String, Value>, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("argument '{key}' must be a boolean")),
    }
}

fn arg_usize_opt(args: &Map<String, Value>, key: &str) -> Result<Option<usize>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(|v| Some(v as usize))
            .ok_or_else(|| format!("argument '{key}' must be a non-negative integer")),
        Some(_) => Err(format!("argument '{key}' must be a non-negative integer")),
    }
}

fn arg_string_list(args: &Map<String, Value>, key: &str) -> Result<Option<Vec<String>>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(Some(Vec::new()))
            } else {
                Ok(Some(vec![trimmed.to_string()]))
            }
        }
        Some(Value::Array(items)) => {
            let mut out = Vec::new();
            for item in items {
                let s = item
                    .as_str()
                    .ok_or_else(|| format!("argument '{key}' must contain only strings"))?;
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
            }
            Ok(Some(out))
        }
        Some(_) => Err(format!(
            "argument '{key}' must be a string or an array of strings"
        )),
    }
}

fn is_archived(task: &task_store::TaskRecord) -> bool {
    task.status == "archived" || task.archived_at.is_some()
}

fn project_matches(task: &task_store::TaskRecord, filter: &str) -> bool {
    let f = filter.trim().to_lowercase();
    if f.is_empty() {
        return true;
    }
    let project = task.project.to_lowercase();
    let project_id = task.project_id.to_lowercase();
    project.contains(&f) || project_id.contains(&f)
}

// ---- tool implementations ----

fn run_tool(ctx: &Ctx, name: &str, arguments: Option<&Value>) -> Result<Value, String> {
    let args = parse_args(arguments)?;
    match name {
        "muse_todo_list" => tool_todo_list(ctx, &args),
        "muse_tasks_list" => tool_tasks_list(ctx, &args),
        "muse_task_get" => tool_task_get(ctx, &args),
        "muse_inbox_list" => tool_inbox_list(ctx, &args),
        "muse_cron_list" => tool_cron_list(ctx, &args),
        "muse_todo_create" => tool_todo_create(ctx, &args),
        "muse_todo_update" => tool_todo_update(ctx, &args),
        "muse_task_note" => tool_task_note(ctx, &args),
        "muse_inbox_verify" => tool_inbox_verify(ctx, &args),
        "muse_inbox_dismiss" => tool_inbox_dismiss(ctx, &args),
        other => Err(format!("unknown tool '{other}'")),
    }
}

fn tool_todo_list(ctx: &Ctx, args: &Map<String, Value>) -> Result<Value, String> {
    let statuses = arg_string_list(args, "status")?;
    if let Some(list) = &statuses {
        for status in list {
            if !todo::valid_manual_status(status) && status != "archived" {
                return Err(format!(
                    "invalid status '{status}' (expected backlog|active|waiting|blocked|done)"
                ));
            }
        }
    }
    let status_set: Option<HashSet<String>> = statuses
        .filter(|v| !v.is_empty())
        .map(|v| v.into_iter().collect());
    let project = arg_str_opt(args, "project")?;
    let include_archived = arg_bool_opt(args, "includeArchived")?.unwrap_or(false);

    let mut tasks = task_store::load_all(&ctx.tasks_dir)?;
    tasks.retain(|t| {
        t.source == "manual"
            && (include_archived || !is_archived(t))
            && status_set
                .as_ref()
                .map(|set| set.contains(&t.status))
                .unwrap_or(true)
            && project
                .as_deref()
                .map(|f| project_matches(t, f))
                .unwrap_or(true)
    });
    let items: Vec<Value> = tasks
        .iter()
        .map(|t| {
            json!({
                "id": t.id,
                "title": t.title,
                "project": if t.project.trim().is_empty() { "general" } else { t.project.as_str() },
                "status": t.status,
                "owner": t.owner,
                "note": t.note,
                "links": t.links,
                "updatedAt": t.updated_at,
                "createdAt": t.created_at,
                "closedAt": t.closed_at,
                "archivedAt": t.archived_at,
                "threadIds": t.thread_ids,
                "source": t.source
            })
        })
        .collect();
    Ok(json!({"count": items.len(), "tasks": items}))
}

fn tool_tasks_list(ctx: &Ctx, args: &Map<String, Value>) -> Result<Value, String> {
    let statuses = arg_string_list(args, "status")?;
    if let Some(list) = &statuses {
        for status in list {
            if !task_store::valid_task_status(status) {
                return Err(format!(
                    "invalid status '{status}' (expected backlog|active|waiting|blocked|done|archived)"
                ));
            }
        }
    }
    let status_set: Option<HashSet<String>> = statuses
        .filter(|v| !v.is_empty())
        .map(|v| v.into_iter().collect());
    let source = arg_str_opt(args, "source")?;
    if let Some(source) = source.as_deref() {
        if source != "manual" && source != "t3" {
            return Err(format!("invalid source '{source}' (expected manual|t3)"));
        }
    }
    let project = arg_str_opt(args, "project")?;
    let include_archived = arg_bool_opt(args, "includeArchived")?.unwrap_or(false);
    let limit = arg_usize_opt(args, "limit")?
        .unwrap_or(TASK_LIST_DEFAULT_LIMIT)
        .min(TASK_LIST_MAX_LIMIT);

    let mut tasks = task_store::load_all(&ctx.tasks_dir)?;
    tasks.retain(|t| {
        (include_archived || !is_archived(t))
            && status_set
                .as_ref()
                .map(|set| set.contains(&t.status))
                .unwrap_or(true)
            && source.as_deref().map(|s| t.source == s).unwrap_or(true)
            && project
                .as_deref()
                .map(|f| project_matches(t, f))
                .unwrap_or(true)
    });
    tasks.truncate(limit);
    let count = tasks.len();
    let list: Vec<Value> = tasks
        .iter()
        .map(|t| serde_json::to_value(t).unwrap_or(Value::Null))
        .collect();
    Ok(json!({"count": count, "tasks": list}))
}

fn read_brief_preview(tasks_dir: &Path, id: &str) -> Result<Value, String> {
    let path = task_store::brief_path(tasks_dir, id)?;
    if !path.is_file() {
        return Ok(Value::Null);
    }
    let bytes =
        fs::read(&path).map_err(|e| format!("failed to read brief {}: {e}", path.display()))?;
    let slice = if bytes.len() > BRIEF_MAX_BYTES {
        &bytes[..BRIEF_MAX_BYTES]
    } else {
        &bytes[..]
    };
    Ok(Value::String(String::from_utf8_lossy(slice).into_owned()))
}

fn tool_task_get(ctx: &Ctx, args: &Map<String, Value>) -> Result<Value, String> {
    let id = arg_str_required(args, "id")?;
    let log_limit = arg_usize_opt(args, "logLimit")?.unwrap_or(TASK_GET_DEFAULT_LOG_LIMIT);
    let task = task_store::load_task(&ctx.tasks_dir, &id)?;
    let artifacts = task_store::load_artifacts(&ctx.tasks_dir, &id)?;
    let mut logs = task_store::load_log(&ctx.tasks_dir, &id)?;
    if log_limit == 0 {
        logs.clear();
    } else if logs.len() > log_limit {
        let skip = logs.len() - log_limit;
        logs = logs.split_off(skip);
    }
    let brief = read_brief_preview(&ctx.tasks_dir, &id)?;
    Ok(json!({
        "task": serde_json::to_value(&task).unwrap_or(Value::Null),
        "artifacts": serde_json::to_value(&artifacts).unwrap_or(Value::Null),
        "logs": serde_json::to_value(&logs).unwrap_or(Value::Null),
        "brief": brief
    }))
}

fn tool_inbox_list(ctx: &Ctx, args: &Map<String, Value>) -> Result<Value, String> {
    let state = arg_str_opt(args, "state")?;
    if let Some(state) = state.as_deref() {
        if !matches!(state, "unprocessed" | "verified" | "dismissed") {
            return Err(format!(
                "invalid state '{state}' (expected unprocessed|verified|dismissed)"
            ));
        }
    }
    let statuses = arg_string_list(args, "status")?;
    let status_set: Option<HashSet<String>> = statuses
        .filter(|v| !v.is_empty())
        .map(|v| v.into_iter().collect());
    let limit = arg_usize_opt(args, "limit")?
        .unwrap_or(INBOX_LIST_DEFAULT_LIMIT)
        .min(INBOX_LIST_MAX_LIMIT);

    let mut events = events::load_events(&ctx.events_path)?;
    let mut indexed: Vec<(usize, events::CompletionEvent)> = events
        .drain(..)
        .enumerate()
        .filter(|(_, e)| {
            state.as_deref().map(|s| e.state == s).unwrap_or(true)
                && status_set
                    .as_ref()
                    .map(|set| set.contains(&e.status))
                    .unwrap_or(true)
        })
        .collect();
    // Descending by completedAt; ties and empty timestamps use tail order (newer) first.
    indexed
        .sort_by(|(ia, a), (ib, b)| b.completed_at.cmp(&a.completed_at).then_with(|| ib.cmp(ia)));
    let list: Vec<Value> = indexed
        .into_iter()
        .take(limit)
        .map(|(_, e)| serde_json::to_value(&e).unwrap_or(Value::Null))
        .collect();
    Ok(json!({"count": list.len(), "events": list}))
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    input.chars().take(max_chars).collect()
}

fn tool_cron_list(ctx: &Ctx, args: &Map<String, Value>) -> Result<Value, String> {
    let include_disabled = arg_bool_opt(args, "includeDisabled")?.unwrap_or(true);
    let enabled_only = arg_bool_opt(args, "enabledOnly")?.unwrap_or(false);
    let only_enabled = enabled_only || !include_disabled;

    let path = ctx.hermes_home.join("cron").join("jobs.json");
    if !path.exists() {
        return Ok(json!({
            "count": 0,
            "jobs": [],
            "note": format!("cron jobs file not found: {}", path.display())
        }));
    }
    let text =
        fs::read_to_string(&path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| format!("invalid cron jobs JSON in {}: {e}", path.display()))?;
    let jobs_value = if let Some(arr) = value.as_array() {
        arr.clone()
    } else if let Some(arr) = value.get("jobs").and_then(Value::as_array) {
        arr.clone()
    } else {
        return Err(format!(
            "unexpected cron jobs JSON shape in {} (expected array or {{jobs:[...]}})",
            path.display()
        ));
    };

    let mut jobs = Vec::new();
    for job in jobs_value {
        let enabled = job.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        if only_enabled && !enabled {
            continue;
        }
        let schedule = match job.get("schedule") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Object(obj)) => obj
                .get("display")
                .and_then(Value::as_str)
                .or_else(|| obj.get("cron").and_then(Value::as_str))
                .or_else(|| obj.get("expr").and_then(Value::as_str))
                .unwrap_or("")
                .to_string(),
            _ => job
                .get("schedule_display")
                .or_else(|| job.get("scheduleDisplay"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        };
        let prompt = job
            .get("prompt")
            .and_then(Value::as_str)
            .map(|p| truncate_chars(p, CRON_PROMPT_MAX_CHARS));
        let next_run_at = job
            .get("next_run_at")
            .or_else(|| job.get("nextRunAt"))
            .cloned()
            .unwrap_or(Value::Null);
        let last_run_at = job
            .get("last_run_at")
            .or_else(|| job.get("lastRunAt"))
            .cloned()
            .unwrap_or(Value::Null);
        jobs.push(json!({
            "id": job.get("id").cloned().unwrap_or(Value::Null),
            "name": job.get("name").cloned().unwrap_or(Value::Null),
            "enabled": enabled,
            "state": job.get("state").cloned().unwrap_or(Value::Null),
            "schedule": schedule,
            "script": job.get("script").cloned().unwrap_or(Value::Null),
            "prompt": prompt,
            "next_run_at": next_run_at,
            "last_run_at": last_run_at,
            "repeat": job.get("repeat").cloned().unwrap_or(Value::Null)
        }));
    }
    Ok(json!({"count": jobs.len(), "jobs": jobs}))
}

fn tool_todo_create(ctx: &Ctx, args: &Map<String, Value>) -> Result<Value, String> {
    let title = arg_str_required(args, "title")?;
    let status = arg_str_opt(args, "status")?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "backlog".to_string());
    if !todo::valid_manual_status(&status) {
        return Err(format!(
            "invalid status '{status}' (expected backlog|active|waiting|blocked|done)"
        ));
    }
    let project = arg_str_opt(args, "project")?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "general".to_string());
    let note = arg_str_opt(args, "note")?.unwrap_or_default();
    let link = arg_str_opt(args, "link")?.unwrap_or_default();
    let owner = arg_str_opt(args, "owner")?.unwrap_or_default();

    let now = now_iso8601();
    let record = task_store::create_task(
        &ctx.tasks_dir,
        task_store::NewTaskInput {
            id: None,
            title,
            project,
            status,
            brief: note.clone(),
            acceptance: Vec::new(),
            constraints: Vec::new(),
            thread_ids: Vec::new(),
            links: if link.trim().is_empty() {
                Vec::new()
            } else {
                vec![link.clone()]
            },
            stale_after_days: None,
            owner,
            note,
        },
        Some(now),
    )?;
    if ctx.mirror_legacy || ctx.todo_file.exists() {
        todo::mirror_add_manual_task(&ctx.todo_file, &record)?;
    }
    Ok(serde_json::to_value(&record).unwrap_or(Value::Null))
}

fn tool_todo_update(ctx: &Ctx, args: &Map<String, Value>) -> Result<Value, String> {
    let id = arg_str_required(args, "id")?;
    let status = arg_str_opt(args, "status")?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(status) = status.as_deref() {
        if !todo::valid_manual_status(status) {
            return Err(format!(
                "invalid status '{status}' (expected backlog|active|waiting|blocked|done)"
            ));
        }
    }
    let note = arg_str_opt(args, "note")?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if status.is_none() && note.is_none() {
        return Err("at least one of 'status' or 'note' (non-empty) is required".to_string());
    }

    let (record, now) = task_store::with_task_lock(&ctx.tasks_dir, &id, || {
        let mut record = task_store::load_task(&ctx.tasks_dir, &id)?;
        let now = now_iso8601();
        record.updated_at = now.clone();
        record.last_activity_at = now.clone();
        if let Some(status) = status.as_deref() {
            record.status = status.to_string();
            if status == "done" {
                record.closed_at = Some(now.clone());
            } else {
                record.closed_at = None;
                if status == "backlog" {
                    record.archived_at = None;
                }
            }
        }
        if let Some(note) = note.as_deref() {
            record.note = note.to_string();
        }
        task_store::save_task(&ctx.tasks_dir, &record)?;
        if let Some(status) = status.as_deref() {
            task_store::append_log(
                &ctx.tasks_dir,
                &record.id,
                &task_store::LogEntry {
                    timestamp: now.clone(),
                    kind: "status".to_string(),
                    message: format!("status changed to {status} via muse-ops mcp"),
                    thread_id: None,
                    details: None,
                },
            )?;
        }
        if let Some(note) = note.as_deref() {
            task_store::append_log(
                &ctx.tasks_dir,
                &record.id,
                &task_store::LogEntry {
                    timestamp: now.clone(),
                    kind: "note".to_string(),
                    message: note.to_string(),
                    thread_id: None,
                    details: None,
                },
            )?;
        }
        Ok((record, now))
    })?;
    if ctx.mirror_legacy || ctx.todo_file.exists() {
        todo::mirror_update_manual_task(
            &ctx.todo_file,
            &record.id,
            status.as_deref(),
            note.as_deref(),
            &now,
        )?;
    }
    Ok(serde_json::to_value(&record).unwrap_or(Value::Null))
}

fn tool_task_note(ctx: &Ctx, args: &Map<String, Value>) -> Result<Value, String> {
    let id = arg_str_required(args, "id")?;
    let text = arg_str_required(args, "text")?;
    let record = task_store::append_note(&ctx.tasks_dir, &id, &text)?;
    if ctx.mirror_legacy || ctx.todo_file.exists() {
        let _ = todo::mirror_update_manual_task(
            &ctx.todo_file,
            &record.id,
            None,
            Some(record.note.as_str()),
            &record.updated_at,
        );
    }
    Ok(serde_json::to_value(&record).unwrap_or(Value::Null))
}

fn tool_inbox_verify(ctx: &Ctx, args: &Map<String, Value>) -> Result<Value, String> {
    let thread_id = arg_str_required(args, "thread_id")?;
    let event = events::verify_event(&ctx.events_path, &thread_id)?;
    Ok(serde_json::to_value(&event).unwrap_or(Value::Null))
}

fn tool_inbox_dismiss(ctx: &Ctx, args: &Map<String, Value>) -> Result<Value, String> {
    let thread_id = arg_str_required(args, "thread_id")?;
    let reason = arg_str_required(args, "reason")?;
    let event = events::dismiss_event(&ctx.events_path, &thread_id, &reason)?;
    Ok(serde_json::to_value(&event).unwrap_or(Value::Null))
}

// ---- MCP protocol ----

fn handle_message<W: Write>(ctx: &Ctx, message: Value, out: &mut W) {
    let Some(obj) = message.as_object() else {
        write_error(out, Value::Null, -32600, "Invalid Request");
        return;
    };
    let has_id = obj.contains_key("id");
    let id = obj.get("id").cloned().unwrap_or(Value::Null);
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        if has_id {
            write_error(out, id, -32600, "Invalid Request");
        }
        return;
    };
    if !has_id {
        // Notifications (e.g. notifications/initialized) never receive a response.
        return;
    }
    let params = obj.get("params");

    match method {
        "initialize" => {
            let protocol_version = params
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str)
                .unwrap_or(MCP_PROTOCOL_VERSION)
                .to_string();
            write_message(
                out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": protocol_version,
                        "capabilities": {"tools": {"listChanged": false}},
                        "serverInfo": {
                            "name": "muse-ops",
                            "version": env!("CARGO_PKG_VERSION")
                        }
                    }
                }),
            );
        }
        "ping" => {
            write_message(out, &json!({"jsonrpc": "2.0", "id": id, "result": {}}));
        }
        "tools/list" => {
            let tools: Vec<Value> = tool_defs()
                .into_iter()
                .filter(|def| tool_available(ctx, def))
                .map(|def| {
                    json!({
                        "name": def.name,
                        "description": def.description,
                        "inputSchema": def.input_schema
                    })
                })
                .collect();
            write_message(
                out,
                &json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools}}),
            );
        }
        "tools/call" => {
            let Some(params_obj) = params.and_then(Value::as_object) else {
                write_message(
                    out,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": tool_error("params must be an object with 'name'")
                    }),
                );
                return;
            };
            let Some(name) = params_obj.get("name").and_then(Value::as_str) else {
                write_message(
                    out,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": tool_error("missing tool name")
                    }),
                );
                return;
            };
            let def = tool_defs().into_iter().find(|d| d.name == name);
            let result = match def {
                None => tool_error(&format!("unknown tool '{name}'")),
                Some(def) if !tool_available(ctx, &def) => {
                    if ctx.read_only && def.write {
                        tool_error(&format!("tool '{name}' is disabled in read-only mode"))
                    } else {
                        tool_error(&format!("tool '{name}' is not enabled"))
                    }
                }
                Some(_) => match run_tool(ctx, name, params_obj.get("arguments")) {
                    Ok(value) => tool_result(value),
                    Err(err) => tool_error(&err),
                },
            };
            write_message(out, &json!({"jsonrpc": "2.0", "id": id, "result": result}));
        }
        other => {
            write_error(out, id, -32601, &format!("Method not found: {other}"));
        }
    }
}

pub fn run(args: &Args) -> i32 {
    let known: BTreeSet<&'static str> = tool_defs().iter().map(|d| d.name).collect();
    let mut allowed = BTreeSet::new();
    for name in &args.allow_tools {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !known.contains(trimmed) {
            eprintln!("error: unknown tool '{trimmed}' in --allow-tools");
            return 2;
        }
        allowed.insert(trimmed.to_string());
    }
    let allowed = if allowed.is_empty() {
        None
    } else {
        Some(allowed)
    };

    let todo_file = todo_file_path(args);
    let ctx = Ctx {
        tasks_dir: task_store::resolve_tasks_dir(args.tasks_dir.as_deref()),
        mirror_legacy: should_mirror_legacy(args, &todo_file),
        todo_file,
        events_path: events::resolve_events_path(args.events_file.as_deref()),
        hermes_home: hermes_home_path(args),
        read_only: args.read_only,
        allowed,
    };

    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) => {
                eprintln!("error: failed to read MCP input: {err}");
                return 1;
            }
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => {
                write_error(&mut out, Value::Null, -32700, "Parse error");
                continue;
            }
        };
        handle_message(&ctx, message, &mut out);
    }
    0
}
