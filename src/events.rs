use std::fs;
use std::path::{Path, PathBuf};

use clap::{Args as ClapArgs, Subcommand};
use serde::{Deserialize, Serialize};

use sha2::{Digest, Sha256};

use crate::task_store;
use crate::util::{atomic_write_0600, expand_tilde, nonempty_env, now_iso8601, with_file_lock};

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CompletionEvent {
    #[serde(default)]
    pub event_id: String,
    pub thread_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default = "default_event_status")]
    pub status: String,
    #[serde(default)]
    pub completed_at: String,
    #[serde(default)]
    pub link: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub project: String,
    #[serde(default)]
    pub project_id: String,
    #[serde(default)]
    pub watcher_summary: bool,
    #[serde(default)]
    pub summary: Option<String>,
    /// watcher | manual | plugin | ...
    #[serde(default = "default_event_source")]
    pub source: String,
    /// Whether the gateway plugin has already accepted this event into the wake queue.
    #[serde(default)]
    pub injected: bool,
    #[serde(default)]
    pub injected_at: Option<String>,
    #[serde(default)]
    pub injection_attempts: u64,
    #[serde(default)]
    pub last_injection_error: Option<String>,
    /// unprocessed | verified | dismissed
    #[serde(default = "default_event_state")]
    pub state: String,
    #[serde(default)]
    pub processed: bool,
    #[serde(default)]
    pub verified: bool,
    #[serde(default)]
    pub verified_at: Option<String>,
    #[serde(default)]
    pub dismissed_at: Option<String>,
    #[serde(default)]
    pub dismiss_reason: Option<String>,
    #[serde(default)]
    pub updated_at: String,
}

fn default_event_status() -> String {
    "completed".to_string()
}

fn default_event_state() -> String {
    "unprocessed".to_string()
}

fn default_event_source() -> String {
    "manual".to_string()
}

pub fn make_event_id(thread_id: &str, completed_at: &str, status: &str) -> String {
    let digest = Sha256::digest(format!("{thread_id}\n{completed_at}\n{status}").as_bytes());
    format!("evt_{}", hex::encode(&digest[..16]))
}

impl CompletionEvent {
    #[allow(clippy::too_many_arguments)]
    pub fn new_record(
        thread_id: &str,
        title: &str,
        status: &str,
        link: &str,
        model: &str,
        project: &str,
        project_id: &str,
        watcher_summary: bool,
        summary: Option<String>,
        completed_at: Option<String>,
        event_id: Option<&str>,
        source: &str,
    ) -> Self {
        let now = now_iso8601();
        let thread_id = thread_id.trim().to_string();
        let status = if status.trim().is_empty() {
            "completed".to_string()
        } else {
            status.trim().to_string()
        };
        let completed_at = completed_at
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| now.clone());
        let event_id = event_id
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| make_event_id(&thread_id, &completed_at, &status));
        let source = if source.trim().is_empty() {
            "manual".to_string()
        } else {
            source.trim().to_string()
        };
        Self {
            event_id,
            thread_id: thread_id.clone(),
            title: if title.trim().is_empty() {
                thread_id
            } else {
                title.trim().to_string()
            },
            status,
            completed_at,
            link: link.trim().to_string(),
            model: model.trim().to_string(),
            project: project.trim().to_string(),
            project_id: project_id.trim().to_string(),
            watcher_summary,
            summary,
            source,
            injected: false,
            injected_at: None,
            injection_attempts: 0,
            last_injection_error: None,
            state: "unprocessed".to_string(),
            processed: false,
            verified: false,
            verified_at: None,
            dismissed_at: None,
            dismiss_reason: None,
            updated_at: now,
        }
    }

    pub fn is_unprocessed(&self) -> bool {
        self.state == "unprocessed"
    }

    pub fn is_verified(&self) -> bool {
        self.state == "verified"
    }

    pub fn state_label(&self) -> &'static str {
        match self.state.as_str() {
            "unprocessed" => "未処理",
            "verified" => "検証済み",
            "dismissed" => "却下",
            _ => "不明",
        }
    }
}

pub fn default_events_path() -> PathBuf {
    let xdg = nonempty_env("XDG_DATA_HOME")
        .map(|v| PathBuf::from(expand_tilde(&v)))
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".local/share")
        });
    xdg.join("muse-ops/events.jsonl")
}

pub fn resolve_events_path(cli: Option<&str>) -> PathBuf {
    if let Some(v) = cli.filter(|s| !s.is_empty()) {
        return expand_tilde(v);
    }
    if let Some(v) = nonempty_env("MUSE_OPS_EVENTS_FILE") {
        return expand_tilde(&v);
    }
    default_events_path()
}

pub fn load_events(path: &Path) -> Result<Vec<CompletionEvent>, String> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let mut events = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut event: CompletionEvent = serde_json::from_str(trimmed)
            .map_err(|e| format!("invalid event JSON at {}:{}: {e}", path.display(), idx + 1))?;
        if event.event_id.trim().is_empty() {
            event.event_id = make_event_id(&event.thread_id, &event.completed_at, &event.status);
        }
        events.push(event);
    }
    Ok(events)
}

fn save_events_unlocked(path: &Path, events: &[CompletionEvent]) -> Result<(), String> {
    let mut content = String::new();
    for event in events {
        let line = serde_json::to_string(event)
            .map_err(|e| format!("failed to serialize event: {e}"))?;
        content.push_str(&line);
        content.push('\n');
    }
    atomic_write_0600(path, content.as_bytes())
}

#[allow(dead_code)]
pub fn save_events(path: &Path, events: &[CompletionEvent]) -> Result<(), String> {
    with_file_lock(path, || save_events_unlocked(path, events))
}

/// Insert or replace the event for `event.thread_id`, resetting it to unprocessed.
pub fn upsert_event(path: &Path, event: CompletionEvent) -> Result<CompletionEvent, String> {
    if event.thread_id.trim().is_empty() {
        return Err("thread id must not be empty".to_string());
    }
    with_file_lock(path, || {
        let mut events = load_events(path)?;
        if let Some(existing) = events.iter_mut().find(|e| e.thread_id == event.thread_id) {
            *existing = event.clone();
        } else {
            events.push(event.clone());
        }
        save_events_unlocked(path, &events)?;
        Ok(event)
    })
}

pub fn verify_event(path: &Path, thread_id: &str) -> Result<CompletionEvent, String> {
    with_file_lock(path, || {
        let mut events = load_events(path)?;
        let event = events
            .iter_mut()
            .find(|e| e.thread_id == thread_id)
            .ok_or_else(|| format!("event for thread '{thread_id}' not found"))?;
        let now = now_iso8601();
        event.state = "verified".to_string();
        event.processed = true;
        event.verified = true;
        event.verified_at = Some(now.clone());
        event.dismissed_at = None;
        event.dismiss_reason = None;
        event.updated_at = now;
        let result = event.clone();
        save_events_unlocked(path, &events)?;
        Ok(result)
    })
}

pub fn dismiss_event(
    path: &Path,
    thread_id: &str,
    reason: &str,
) -> Result<CompletionEvent, String> {
    with_file_lock(path, || {
        let mut events = load_events(path)?;
        let event = events
            .iter_mut()
            .find(|e| e.thread_id == thread_id)
            .ok_or_else(|| format!("event for thread '{thread_id}' not found"))?;
        let now = now_iso8601();
        event.state = "dismissed".to_string();
        event.processed = true;
        event.verified = false;
        event.verified_at = None;
        event.dismissed_at = Some(now.clone());
        event.dismiss_reason = Some(reason.to_string());
        event.updated_at = now;
        let result = event.clone();
        save_events_unlocked(path, &events)?;
        Ok(result)
    })
}

pub fn mark_injected(path: &Path, event_id: &str) -> Result<CompletionEvent, String> {
    with_file_lock(path, || {
        let mut events = load_events(path)?;
        let event = events
            .iter_mut()
            .find(|e| e.event_id == event_id)
            .ok_or_else(|| format!("event '{event_id}' not found"))?;
        let now = now_iso8601();
        event.injected = true;
        event.injected_at = Some(now.clone());
        event.injection_attempts = event.injection_attempts.saturating_add(1);
        event.last_injection_error = None;
        event.updated_at = now;
        let result = event.clone();
        save_events_unlocked(path, &events)?;
        Ok(result)
    })
}

pub fn mark_injection_failed(
    path: &Path,
    event_id: &str,
    error: &str,
) -> Result<CompletionEvent, String> {
    with_file_lock(path, || {
        let mut events = load_events(path)?;
        let event = events
            .iter_mut()
            .find(|e| e.event_id == event_id)
            .ok_or_else(|| format!("event '{event_id}' not found"))?;
        let now = now_iso8601();
        event.injection_attempts = event.injection_attempts.saturating_add(1);
        event.last_injection_error = Some(error.to_string());
        event.updated_at = now;
        let result = event.clone();
        save_events_unlocked(path, &events)?;
        Ok(result)
    })
}

#[derive(ClapArgs, Debug, Clone)]
pub struct EventArgs {
    #[command(subcommand)]
    pub action: EventAction,
    /// Path to events.jsonl (overrides MUSE_OPS_EVENTS_FILE)
    #[arg(long, global = true)]
    pub events_file: Option<String>,
    /// Task store root (default ~/.local/share/muse-ops/tasks; overrides MUSE_OPS_TASKS_DIR)
    #[arg(long, global = true)]
    pub tasks_dir: Option<String>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum EventAction {
    /// Record a T3 completion event into the persistent inbox
    Record {
        /// T3 thread id
        #[arg(long)]
        thread: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long, default_value = "completed")]
        status: String,
        #[arg(long)]
        link: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        project_id: Option<String>,
        /// Watcher summary text (implies watcherSummary=true)
        #[arg(long)]
        summary: Option<String>,
        /// Mark that a watcher summary exists even without storing text
        #[arg(long)]
        has_summary: bool,
        /// Override completion timestamp (defaults to now)
        #[arg(long)]
        completed_at: Option<String>,
        /// Explicit event id (defaults to deterministic hash of thread/completedAt/status)
        #[arg(long)]
        event_id: Option<String>,
        /// Event source label (e.g. watcher, manual)
        #[arg(long, default_value = "manual")]
        source: String,
        #[arg(long)]
        json: bool,
    },
}

pub fn run_event(args: &EventArgs) -> i32 {
    let path = resolve_events_path(args.events_file.as_deref());
    match &args.action {
        EventAction::Record {
            thread,
            title,
            status,
            link,
            model,
            project,
            project_id,
            summary,
            has_summary,
            completed_at,
            event_id,
            source,
            json,
        } => {
            let watcher_summary = summary.is_some() || *has_summary;
            let event = CompletionEvent::new_record(
                thread,
                title.as_deref().unwrap_or(""),
                status,
                link.as_deref().unwrap_or(""),
                model.as_deref().unwrap_or(""),
                project.as_deref().unwrap_or(""),
                project_id.as_deref().unwrap_or(""),
                watcher_summary,
                summary.clone(),
                completed_at.clone(),
                event_id.as_deref(),
                source,
            );
            match upsert_event(&path, event) {
                Ok(saved) => {
                    let tasks_dir = task_store::resolve_tasks_dir(args.tasks_dir.as_deref());
                    if let Err(err) = task_store::record_completion_event(&tasks_dir, &saved) {
                        eprintln!("warning: failed to update linked task for thread {}: {err}", saved.thread_id);
                    }
                    if *json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&saved).unwrap_or_default()
                        );
                    } else {
                        println!(
                            "イベントを記録しました: thread={} status={} state={} (自動通知・未検証)",
                            saved.thread_id, saved.status, saved.state
                        );
                    }
                    0
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    1
                }
            }
        }
    }
}

#[derive(ClapArgs, Debug, Clone)]
pub struct InboxArgs {
    #[command(subcommand)]
    pub action: Option<InboxAction>,
    /// Path to events.jsonl (overrides MUSE_OPS_EVENTS_FILE)
    #[arg(long, global = true)]
    pub events_file: Option<String>,
    /// Task store root (default ~/.local/share/muse-ops/tasks; overrides MUSE_OPS_TASKS_DIR)
    #[arg(long, global = true)]
    pub tasks_dir: Option<String>,
    /// Include verified/dismissed events (default only unprocessed)
    #[arg(long, global = true)]
    pub all: bool,
    /// Machine-readable JSON output
    #[arg(long, global = true)]
    pub json: bool,
}

#[derive(Subcommand, Debug, Clone)]
pub enum InboxAction {
    /// List inbox events (default: unprocessed only)
    List,
    /// List unprocessed events that have not been injected into a session yet
    Pending {
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Mark an event as accepted by the gateway wake injector
    MarkInjected {
        event_id: String,
    },
    /// Record a failed injection attempt; the event stays pending for retry
    MarkInjectionFailed {
        event_id: String,
        #[arg(long)]
        error: String,
    },
    /// Mark an event as verified after checking the real thread/artifacts
    Verify {
        thread_id: String,
        /// Optional local artifact path to verify and hash into linked task artifacts.json
        #[arg(long)]
        artifact: Option<String>,
        /// Optional verification note recorded in linked task log/artifacts
        #[arg(long)]
        note: Option<String>,
    },
    /// Dismiss an event with a reason
    Dismiss {
        thread_id: String,
        #[arg(long)]
        reason: String,
    },
}

fn event_to_json(event: &CompletionEvent) -> serde_json::Value {
    serde_json::json!({
        "eventId": event.event_id,
        "threadId": event.thread_id,
        "title": event.title,
        "status": event.status,
        "completedAt": event.completed_at,
        "link": event.link,
        "model": event.model,
        "project": event.project,
        "projectId": event.project_id,
        "watcherSummary": event.watcher_summary,
        "summary": event.summary,
        "source": event.source,
        "injected": event.injected,
        "injectedAt": event.injected_at,
        "injectionAttempts": event.injection_attempts,
        "lastInjectionError": event.last_injection_error,
        "state": event.state,
        "processed": event.processed,
        "verified": event.verified,
        "verifiedAt": event.verified_at,
        "dismissedAt": event.dismissed_at,
        "dismissReason": event.dismiss_reason,
        "updatedAt": event.updated_at,
        "autoNotificationUnverified": event.state == "unprocessed"
    })
}

pub fn run_inbox(args: &InboxArgs) -> i32 {
    let path = resolve_events_path(args.events_file.as_deref());
    if let Some(action) = &args.action {
        match action {
            InboxAction::Pending { limit } => {
                let mut events = match load_events(&path) {
                    Ok(events) => events,
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 1;
                    }
                };
                events.retain(|e| e.state == "unprocessed" && !e.injected);
                events.sort_by(|a, b| a.completed_at.cmp(&b.completed_at));
                if let Some(n) = limit {
                    events.truncate(*n);
                }
                if args.json {
                    let list: Vec<serde_json::Value> =
                        events.iter().map(event_to_json).collect();
                    let out = serde_json::json!({
                        "generatedAt": now_iso8601(),
                        "eventsPath": path.to_string_lossy(),
                        "count": list.len(),
                        "events": list
                    });
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&out).unwrap_or_default()
                    );
                } else {
                    println!("=== Pending Wake Events ({}) ===", events.len());
                    for ev in &events {
                        println!(
                            "- {} thread={} title={} link={}",
                            ev.event_id, ev.thread_id, ev.title, ev.link
                        );
                    }
                }
                return 0;
            }
            InboxAction::MarkInjected { event_id } => {
                return match mark_injected(&path, event_id) {
                    Ok(ev) => {
                        if args.json {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&event_to_json(&ev))
                                    .unwrap_or_default()
                            );
                        } else {
                            println!("投入済みにしました: {} {}", ev.event_id, ev.thread_id);
                        }
                        0
                    }
                    Err(err) => {
                        eprintln!("error: {err}");
                        1
                    }
                };
            }
            InboxAction::MarkInjectionFailed { event_id, error } => {
                return match mark_injection_failed(&path, event_id, error) {
                    Ok(ev) => {
                        if args.json {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&event_to_json(&ev))
                                    .unwrap_or_default()
                            );
                        } else {
                            println!(
                                "投入失敗を記録しました: {} attempts={} error={}",
                                ev.event_id, ev.injection_attempts, error
                            );
                        }
                        0
                    }
                    Err(err) => {
                        eprintln!("error: {err}");
                        1
                    }
                };
            }
            InboxAction::Verify {
                thread_id,
                artifact,
                note,
            } => {
                let tasks_dir = task_store::resolve_tasks_dir(args.tasks_dir.as_deref());
                return match verify_event(&path, thread_id) {
                    Ok(ev) => {
                        let updated_tasks = match task_store::record_inbox_event(
                            &tasks_dir,
                            thread_id,
                            "inbox_verified",
                            &ev,
                            note.as_deref(),
                            artifact.as_deref(),
                        ) {
                            Ok(ids) => ids,
                            Err(err) => {
                                eprintln!("warning: failed to update linked task: {err}");
                                Vec::new()
                            }
                        };
                        if args.json {
                            let mut out = event_to_json(&ev);
                            if let Some(obj) = out.as_object_mut() {
                                obj.insert(
                                    "updatedTasks".to_string(),
                                    serde_json::to_value(&updated_tasks)
                                        .unwrap_or(serde_json::Value::Null),
                                );
                            }
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&out).unwrap_or_default()
                            );
                        } else if updated_tasks.is_empty() {
                            println!(
                                "検証済みにしました: {} {} (state=verified)",
                                ev.thread_id, ev.title
                            );
                        } else {
                            println!(
                                "検証済みにしました: {} {} (state=verified, linkedTasks={})",
                                ev.thread_id,
                                ev.title,
                                updated_tasks.join(",")
                            );
                        }
                        0
                    }
                    Err(err) => {
                        eprintln!("error: {err}");
                        1
                    }
                };
            }
            InboxAction::Dismiss { thread_id, reason } => {
                if reason.trim().is_empty() {
                    eprintln!("error: --reason must not be empty");
                    return 1;
                }
                let tasks_dir = task_store::resolve_tasks_dir(args.tasks_dir.as_deref());
                return match dismiss_event(&path, thread_id, reason) {
                    Ok(ev) => {
                        let updated_tasks = match task_store::record_inbox_event(
                            &tasks_dir,
                            thread_id,
                            "inbox_dismissed",
                            &ev,
                            Some(reason.as_str()),
                            None,
                        ) {
                            Ok(ids) => ids,
                            Err(err) => {
                                eprintln!("warning: failed to update linked task: {err}");
                                Vec::new()
                            }
                        };
                        if args.json {
                            let mut out = event_to_json(&ev);
                            if let Some(obj) = out.as_object_mut() {
                                obj.insert(
                                    "updatedTasks".to_string(),
                                    serde_json::to_value(&updated_tasks)
                                        .unwrap_or(serde_json::Value::Null),
                                );
                            }
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&out).unwrap_or_default()
                            );
                        } else if updated_tasks.is_empty() {
                            println!(
                                "却下しました: {} {} (reason={})",
                                ev.thread_id, ev.title, reason
                            );
                        } else {
                            println!(
                                "却下しました: {} {} (reason={}, linkedTasks={})",
                                ev.thread_id,
                                ev.title,
                                reason,
                                updated_tasks.join(",")
                            );
                        }
                        0
                    }
                    Err(err) => {
                        eprintln!("error: {err}");
                        1
                    }
                };
            }
            InboxAction::List => {}
        }
    }

    let mut events = match load_events(&path) {
        Ok(events) => events,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };
    if !args.all {
        events.retain(|e| e.is_unprocessed());
    }
    events.sort_by(|a, b| b.completed_at.cmp(&a.completed_at));
    if args.json {
        let list: Vec<serde_json::Value> = events.iter().map(event_to_json).collect();
        let out = serde_json::json!({
            "generatedAt": now_iso8601(),
            "eventsPath": path.to_string_lossy(),
            "all": args.all,
            "count": list.len(),
            "unprocessedCount": events.iter().filter(|e| e.is_unprocessed()).count(),
            "events": list
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        return 0;
    }
    let unprocessed = events.iter().filter(|e| e.is_unprocessed()).count();
    println!("=== Muse Ops Inbox ===");
    println!("イベントストア: {}", path.display());
    println!("表示: {}件 (未処理 {})", events.len(), unprocessed);
    if events.is_empty() {
        println!("(対象イベントなし)");
        return 0;
    }
    for ev in &events {
        let auto = if ev.is_unprocessed() {
            "自動通知（未検証）"
        } else if ev.is_verified() {
            "検証済み"
        } else {
            "却下"
        };
        println!(
            "- [{}] {} (thread: {})",
            ev.state_label(),
            ev.title,
            ev.thread_id
        );
        println!(
            "    state={} / {} / status={} / completedAt={}",
            ev.state, auto, ev.status, ev.completed_at
        );
        if !ev.model.is_empty() {
            println!("    model={}", ev.model);
        }
        if !ev.link.is_empty() {
            println!("    link={}", ev.link);
        }
        if let Some(reason) = &ev.dismiss_reason {
            println!("    reason={reason}");
        }
        if let Some(summary) = &ev.summary {
            let one_line = summary.replace('\n', " ");
            println!("    watcherSummary: {one_line}");
        }
    }
    0
}
