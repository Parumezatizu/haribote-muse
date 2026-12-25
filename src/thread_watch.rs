use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Args as ClapArgs;
use serde_json::{json, Value};

use crate::events::{self, CompletionEvent};
use crate::util::{
    expand_tilde, hermes_home, json_truthy, nonempty_env, run_command_timeout, which,
};

const FINISHED: [&str; 5] = [
    "completed",
    "failed",
    "cancelled",
    "interrupted",
    "rolled_back",
];
const MAX_BODY_CHARS: usize = 4000;
const FALLBACK_BODY_CHARS: usize = 1200;
const MAX_SUMMARY_CHARS: usize = 1200;
const DEFAULT_OPENCODE_CHAT_URL: &str = "https://opencode.ai/zen/go/v1/chat/completions";
const DEFAULT_SUMMARY_MODEL: &str = "deepseek-v4.1-flash";
const DEFAULT_SUMMARY_TIMEOUT_SECS: u64 = 20;

const SUMMARY_SYSTEM_PROMPT: &str = "あなたは開発タスク完了通知の要約者です。与えられた最終応答を日本語で3〜6行（600〜1000文字以内）に簡潔に要約してください。出力は「何をしたか」「結果」「未解決事項・注意点」のみを含め、前置き（「以下が要約です」等）や生ログの列挙は省いてください。";

#[derive(ClapArgs, Debug, Default, Clone)]
pub struct Args {
    /// T3 Code thread ID to watch (overrides THREAD_ID)
    #[arg(long)]
    pub thread_id: Option<String>,
    /// Hermes cron job ID to pause after reporting (overrides JOB_ID)
    #[arg(long)]
    pub job_id: Option<String>,
    /// Path or command name for the T3 CLI (overrides T3_BIN)
    #[arg(long)]
    pub t3_bin: Option<String>,
    /// Path or command name for the Hermes CLI (overrides HERMES_BIN)
    #[arg(long)]
    pub hermes_bin: Option<String>,
    /// Hermes home directory used for default STATE_DIR and .env fallback (overrides HERMES_HOME)
    #[arg(long)]
    pub hermes_home: Option<String>,
    /// Path to Hermes .env file for OPENCODE_GO_API_KEY fallback (overrides HERMES_ENV_PATH)
    #[arg(long)]
    pub env_path: Option<String>,
    /// Directory for completion marker files (overrides STATE_DIR)
    #[arg(long)]
    pub state_dir: Option<String>,
    /// OpenAI-compatible Chat Completions URL for summarization (overrides OPENCODE_GO_CHAT_URL / OPENCODE_GO_BASE_URL)
    #[arg(long)]
    pub summarize_url: Option<String>,
    /// Model name for summarization (overrides THREAD_WATCH_SUMMARY_MODEL)
    #[arg(long)]
    pub summary_model: Option<String>,
    /// HTTP timeout in seconds for summarization (overrides THREAD_WATCH_SUMMARY_TIMEOUT_SECS)
    #[arg(long)]
    pub summary_timeout_secs: Option<u64>,
    /// Disable LLM summarization and use truncated raw message fallback (overrides THREAD_WATCH_SUMMARIZE=0|false)
    #[arg(long)]
    pub no_summarize: bool,
    /// Opt in to LLM summarization stored in the event (off by default; thread-watch is detection-only)
    #[arg(long)]
    pub summarize: bool,
    /// Path to the persistent completion events JSONL (overrides MUSE_OPS_EVENTS_FILE)
    #[arg(long)]
    pub events_file: Option<String>,
    /// Task store root (default ~/.local/share/muse-ops/tasks; overrides MUSE_OPS_TASKS_DIR)
    #[arg(long)]
    pub tasks_dir: Option<String>,
}

pub fn resolve_bin(cli_override: Option<&str>, env_name: &str, cmd_name: &str) -> String {
    if let Some(bin) = cli_override.filter(|v| !v.is_empty()) {
        return expand_tilde(bin).to_string_lossy().into_owned();
    }
    if let Some(bin) = nonempty_env(env_name) {
        return expand_tilde(&bin).to_string_lossy().into_owned();
    }
    if let Some(found) = which(cmd_name) {
        return found.to_string_lossy().into_owned();
    }
    if let Some(home) = std::env::var_os("HOME") {
        let local_bin = PathBuf::from(home).join(".local/bin").join(cmd_name);
        if local_bin.is_file() {
            return local_bin.to_string_lossy().into_owned();
        }
    }
    cmd_name.to_string()
}

fn resolve_t3_bin(cli_override: Option<&str>) -> String {
    resolve_bin(cli_override, "T3_BIN", "t3")
}

fn resolve_hermes_bin(cli_override: Option<&str>) -> String {
    resolve_bin(cli_override, "HERMES_BIN", "hermes")
}

fn dotenv_value(path: &Path, key: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let trimmed = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
        let Some((k, raw_value)) = trimmed.split_once('=') else {
            continue;
        };
        if k.trim() != key {
            continue;
        }
        let mut value = raw_value.trim().to_string();
        if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            value = value[1..value.len() - 1].to_string();
        }
        if !value.is_empty() {
            return Some(value);
        }
    }
    None
}

fn resolve_api_key(args: &Args) -> Option<String> {
    if let Some(val) = nonempty_env("OPENCODE_GO_API_KEY") {
        let trimmed = val.trim().to_string();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    let env_path = args
        .env_path
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(expand_tilde)
        .or_else(|| nonempty_env("HERMES_ENV_PATH").map(|v| expand_tilde(&v)))
        .unwrap_or_else(|| hermes_home(args.hermes_home.as_deref()).join(".env"));
    dotenv_value(&env_path, "OPENCODE_GO_API_KEY")
}

fn resolve_summarize_url(args: &Args) -> String {
    if let Some(url) = args.summarize_url.as_deref().filter(|v| !v.is_empty()) {
        return url.to_string();
    }
    if let Some(url) = nonempty_env("OPENCODE_GO_CHAT_URL") {
        return url;
    }
    if let Some(base) = nonempty_env("OPENCODE_GO_BASE_URL") {
        return format!("{}/chat/completions", base.trim_end_matches('/'));
    }
    DEFAULT_OPENCODE_CHAT_URL.to_string()
}

fn resolve_summary_model(args: &Args) -> String {
    args.summary_model
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| nonempty_env("THREAD_WATCH_SUMMARY_MODEL"))
        .unwrap_or_else(|| DEFAULT_SUMMARY_MODEL.to_string())
}

fn resolve_summary_timeout(args: &Args) -> Duration {
    let secs = args
        .summary_timeout_secs
        .filter(|&s| s > 0)
        .or_else(|| {
            nonempty_env("THREAD_WATCH_SUMMARY_TIMEOUT_SECS")
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|&s| s > 0)
        })
        .unwrap_or(DEFAULT_SUMMARY_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

fn should_summarize(args: &Args) -> bool {
    if args.no_summarize {
        return false;
    }
    if args.summarize {
        return true;
    }
    if let Some(raw) = nonempty_env("THREAD_WATCH_SUMMARIZE") {
        let lower = raw.trim().to_ascii_lowercase();
        return matches!(lower.as_str(), "1" | "true" | "yes" | "on");
    }
    // Detection-only by default: no LLM call unless explicitly opted in.
    false
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("\n…（続きはスレッド参照）");
    out
}

#[cfg(test)]
fn truncate_body(text: &str) -> String {
    truncate_chars(text, MAX_BODY_CHARS)
}

fn opencode_session_id(thread_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(thread_id.as_bytes());
    format!("muse-ops-watch-{}", hex::encode(&digest[..8]))
}

fn summarize_with_deepseek(
    url: &str,
    model: &str,
    api_key: &str,
    timeout: Duration,
    thread_id: &str,
    title: &str,
    status: &str,
    raw_message: &str,
) -> Option<String> {
    let input = truncate_chars(raw_message, MAX_BODY_CHARS);
    let user_prompt = format!("タイトル: {title}\nステータス: {status}\n\n最終応答:\n{input}");
    let payload = json!({
        "model": model,
        "messages": [
            {"role": "system", "content": SUMMARY_SYSTEM_PROMPT},
            {"role": "user", "content": user_prompt}
        ],
        "max_tokens": 600,
        "temperature": 0.2
    });
    let session_id = opencode_session_id(thread_id);
    let agent = ureq::AgentBuilder::new().timeout(timeout).build();
    let resp = agent
        .post(url)
        .set("Authorization", &format!("Bearer {api_key}"))
        .set("Content-Type", "application/json")
        .set("Accept", "application/json")
        .set("User-Agent", "muse-ops/0.1")
        .set("x-opencode-session", &session_id)
        .send_json(payload)
        .ok()?;
    let text = resp.into_string().ok()?;
    let body: Value = serde_json::from_str(&text).ok()?;
    let content = body
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)?;
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(truncate_chars(trimmed, MAX_SUMMARY_CHARS))
}

struct TerminalThreadInfo<'a> {
    status: &'a str,
    title: &'a str,
    link: &'a str,
    last_message: Option<&'a str>,
}

fn extract_terminal_info<'a>(
    data: &'a Value,
    thread_id: &'a str,
) -> Option<TerminalThreadInfo<'a>> {
    let thread = data.get("thread").and_then(Value::as_object)?;
    let status = thread
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !FINISHED.contains(&status) {
        return None;
    }
    if json_truthy(thread.get("pendingRequestCount"))
        || json_truthy(thread.get("waitingForInput"))
    {
        return None;
    }

    let messages = data
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut last_text: Option<&str> = None;
    for message in messages {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "assistant" {
            continue;
        }
        if let Some(text) = message.get("text").and_then(Value::as_str) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                last_text = Some(trimmed);
            }
        }
    }
    let title = thread
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(thread_id);
    let link = thread.get("link").and_then(Value::as_str).unwrap_or("");
    Some(TerminalThreadInfo {
        status,
        title,
        link,
        last_message: last_text,
    })
}

#[allow(dead_code)]
fn format_report(info: &TerminalThreadInfo<'_>, body: &str) -> String {
    let icon = if info.status == "completed" { "✅" } else { "⚠️" };
    let mut report = format!(
        "{icon} T3 Code「{}」が終了しました（status: {}）\n",
        info.title, info.status
    );
    if !info.link.is_empty() {
        report.push_str(info.link);
        report.push('\n');
    }
    report.push('\n');
    report.push_str(body);
    report.push('\n');
    report
}

#[cfg(test)]
fn build_report(data: &Value, thread_id: &str) -> Option<String> {
    let info = extract_terminal_info(data, thread_id)?;
    let body = truncate_body(info.last_message.unwrap_or("(最終メッセージなし)"));
    Some(format_report(&info, &body))
}

struct ReportParts {
    body: String,
    watcher_summary: bool,
}

fn build_report_parts(data: &Value, thread_id: &str, args: &Args) -> Option<ReportParts> {
    let info = extract_terminal_info(data, thread_id)?;
    let mut watcher_summary = false;
    let body = match info.last_message {
        None => "(最終メッセージなし)".to_string(),
        Some(raw) => {
            let summarized = if should_summarize(args) {
                resolve_api_key(args).and_then(|api_key| {
                    let url = resolve_summarize_url(args);
                    let model = resolve_summary_model(args);
                    let timeout = resolve_summary_timeout(args);
                    summarize_with_deepseek(
                        &url,
                        &model,
                        &api_key,
                        timeout,
                        thread_id,
                        info.title,
                        info.status,
                        raw,
                    )
                })
            } else {
                None
            };
            watcher_summary = summarized.is_some();
            summarized.unwrap_or_else(|| truncate_chars(raw, FALLBACK_BODY_CHARS))
        }
    };
    Some(ReportParts {
        body,
        watcher_summary,
    })
}

/// Entry point for `muse-ops thread-watch`. Always exits 0 on transient errors.
pub fn run(args: &Args) -> i32 {
    let thread_id = args
        .thread_id
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| nonempty_env("THREAD_ID"))
        .unwrap_or_default();
    if thread_id.is_empty() {
        return 0;
    }
    let job_id = args
        .job_id
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| nonempty_env("JOB_ID"))
        .unwrap_or_default();
    let state_dir = args
        .state_dir
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(expand_tilde)
        .or_else(|| nonempty_env("STATE_DIR").map(|v| expand_tilde(&v)))
        .unwrap_or_else(|| hermes_home(args.hermes_home.as_deref()).join("cache"));
    let marker = state_dir.join(format!("t3_watch_done_{thread_id}.marker"));
    if marker.exists() {
        return 0;
    }

    let t3_bin = resolve_t3_bin(args.t3_bin.as_deref());
    let output = match run_command_timeout(
        &t3_bin,
        &["thread", "show", &thread_id, "--json", "--messages", "10"],
        Duration::from_secs(30),
    ) {
        Ok(output) => output,
        Err(_) => return 0,
    };
    let data: Value = match serde_json::from_str(&output.stdout) {
        Ok(data) => data,
        Err(_) => return 0,
    };
    let Some(parts) = build_report_parts(&data, &thread_id, args) else {
        return 0;
    };

    if fs::create_dir_all(&state_dir).is_err() {
        return 0;
    }
    let status = data
        .get("thread")
        .and_then(|t| t.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("");

    // Detection-only: record into the persistent inbox and never print a Discord
    // report on stdout. The gateway plugin wakes Muse from the inbox instead.
    let thread = data.get("thread");
    let title = thread
        .and_then(|t| t.get("title"))
        .and_then(Value::as_str)
        .unwrap_or(&thread_id);
    let link = thread
        .and_then(|t| t.get("link"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let model = thread
        .and_then(|t| t.get("model"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let project_id = thread
        .and_then(|t| t.get("projectId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let event = CompletionEvent::new_record(
        &thread_id,
        title,
        status,
        link,
        model,
        "",
        project_id,
        parts.watcher_summary,
        Some(parts.body.clone()),
        None,
        None,
        "watcher",
    );
    let events_path = events::resolve_events_path(args.events_file.as_deref());
    let saved_event = match events::upsert_event(&events_path, event) {
        Ok(saved) => saved,
        Err(err) => {
            // Leave no marker so the next cron tick retries recording the event.
            eprintln!("warning: failed to record completion event: {err}");
            return 0;
        }
    };
    let tasks_dir = crate::task_store::resolve_tasks_dir(args.tasks_dir.as_deref());
    if let Err(err) = crate::task_store::record_completion_event(&tasks_dir, &saved_event) {
        eprintln!("warning: failed to update linked task: {err}");
    }

    // Mark after the event is durable so a retry cannot duplicate the notification
    // without leaving the event in the inbox.
    if fs::write(&marker, format!("{status}\n")).is_err() {
        return 0;
    }

    if !job_id.is_empty() {
        let hermes_bin = resolve_hermes_bin(args.hermes_bin.as_deref());
        let _ = run_command_timeout(
            &hermes_bin,
            &["cron", "pause", &job_id],
            Duration::from_secs(20),
        );
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn truncates_at_4000_chars_with_suffix() {
        let long = "あ".repeat(4001);
        let out = truncate_body(&long);
        let (head, suffix) = out.split_once('\n').unwrap();
        assert_eq!(head.chars().count(), 4000);
        assert_eq!(suffix, "…（続きはスレッド参照）");
        assert_eq!(truncate_body("short"), "short");
    }

    #[test]
    fn report_requires_terminal_status_and_not_waiting() {
        let data = json!({
            "thread": {"status": "running", "title": "T"},
            "messages": [{"role": "assistant", "text": "hi"}]
        });
        assert!(build_report(&data, "tid").is_none());

        let waiting = json!({
            "thread": {"status": "completed", "pendingRequestCount": 1},
            "messages": [{"role": "assistant", "text": "hi"}]
        });
        assert!(build_report(&waiting, "tid").is_none());

        let waiting_input = json!({
            "thread": {"status": "failed", "waitingForInput": true},
            "messages": [{"role": "assistant", "text": "hi"}]
        });
        assert!(build_report(&waiting_input, "tid").is_none());
    }

    #[test]
    fn report_uses_last_nonempty_assistant_message() {
        let data = json!({
            "thread": {"status": "completed", "title": "My Title", "link": "https://example.test/t/1"},
            "messages": [
                {"role": "assistant", "text": "first"},
                {"role": "user", "text": "user text"},
                {"role": "assistant", "text": "  final answer  "},
                {"role": "assistant", "text": "   "}
            ]
        });
        let report = build_report(&data, "tid").unwrap();
        assert_eq!(
            report,
            "✅ T3 Code「My Title」が終了しました（status: completed）\nhttps://example.test/t/1\n\nfinal answer\n"
        );
    }

    #[test]
    fn report_falls_back_to_thread_id_and_no_message() {
        let data = json!({
            "thread": {"status": "rolled_back"},
            "messages": []
        });
        let report = build_report(&data, "fallback-id").unwrap();
        assert!(report.starts_with("⚠️ T3 Code「fallback-id」が終了しました（status: rolled_back）\n\n"));
        assert!(report.contains("(最終メッセージなし)"));
    }
}
