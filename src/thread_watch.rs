use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;

use crate::util::{
    expand_tilde, json_truthy, nonempty_env, run_command_timeout, which,
};

const FINISHED: [&str; 5] = [
    "completed",
    "failed",
    "cancelled",
    "interrupted",
    "rolled_back",
];
const MAX_BODY_CHARS: usize = 4000;

fn resolve_t3_bin() -> String {
    if let Some(bin) = nonempty_env("T3_BIN") {
        return bin;
    }
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        let candidates = [
            home.join(".local/bin/t3"),
            home.join(".t3/runtime/versions/0.1.17/t3"),
        ];
        for candidate in candidates {
            if candidate.exists() {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    which("t3")
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "t3".to_string())
}

fn resolve_hermes_bin() -> String {
    if let Some(bin) = nonempty_env("HERMES_BIN") {
        return bin;
    }
    which("hermes")
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "hermes".to_string())
}

fn truncate_body(text: &str) -> String {
    if text.chars().count() <= MAX_BODY_CHARS {
        return text.to_string();
    }
    let mut out: String = text.chars().take(MAX_BODY_CHARS).collect();
    out.push_str("\n…（続きはスレッド参照）");
    out
}

fn build_report(data: &Value, thread_id: &str) -> Option<String> {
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
    let body = truncate_body(last_text.unwrap_or("(最終メッセージなし)"));
    let title = thread
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(thread_id);
    let link = thread.get("link").and_then(Value::as_str).unwrap_or("");
    let icon = if status == "completed" { "✅" } else { "⚠️" };

    let mut report = format!(
        "{icon} T3 Code「{title}」が終了しました（status: {status}）\n"
    );
    if !link.is_empty() {
        report.push_str(link);
        report.push('\n');
    }
    report.push('\n');
    report.push_str(&body);
    report.push('\n');
    Some(report)
}

/// Entry point for `muse-ops thread-watch`. Always exits 0 on transient errors.
pub fn run() -> i32 {
    let thread_id = nonempty_env("THREAD_ID").unwrap_or_default();
    if thread_id.is_empty() {
        return 0;
    }
    let job_id = nonempty_env("JOB_ID").unwrap_or_default();
    let state_dir = expand_tilde(
        &std::env::var("STATE_DIR").unwrap_or_else(|_| "~/.hermes/cache".to_string()),
    );
    let marker = state_dir.join(format!("t3_watch_done_{thread_id}.marker"));
    if marker.exists() {
        return 0;
    }

    let t3_bin = resolve_t3_bin();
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
    let Some(report) = build_report(&data, &thread_id) else {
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
    // Mark before printing so a retry cannot duplicate the notification.
    if fs::write(&marker, format!("{status}\n")).is_err() {
        return 0;
    }

    print!("{report}");

    if !job_id.is_empty() {
        let hermes_bin = resolve_hermes_bin();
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
