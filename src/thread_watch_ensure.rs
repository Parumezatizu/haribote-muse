use std::fs;
use std::path::Path;
use std::time::Duration;

use clap::Args as ClapArgs;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::thread_watch::resolve_bin;
use crate::util::{expand_tilde, hermes_home, nonempty_env, run_command_timeout};

const DEFAULT_SCHEDULE: &str = "every 1m";
const DEFAULT_REPEAT: u32 = 1440;

#[derive(ClapArgs, Debug, Default, Clone)]
pub struct Args {
    /// T3 Code thread ID to ensure a watcher cron job for (overrides THREAD_ID)
    #[arg(long)]
    pub thread_id: Option<String>,
    /// Optional human-readable thread title for the cron job name
    #[arg(long)]
    pub title: Option<String>,
    /// Delivery target for Hermes cron (overrides THREAD_WATCH_DELIVER; auto-detected if omitted)
    #[arg(long)]
    pub deliver: Option<String>,
    /// Cron schedule (overrides THREAD_WATCH_SCHEDULE; default: "every 1m")
    #[arg(long)]
    pub schedule: Option<String>,
    /// Cron repeat count (overrides THREAD_WATCH_REPEAT; default: 1440)
    #[arg(long)]
    pub repeat: Option<u32>,
    /// Remove completion marker and resume an existing paused watcher (use on new turns / t3_thread_send)
    #[arg(long)]
    pub rearm: bool,
    /// Hermes home directory (overrides HERMES_HOME)
    #[arg(long)]
    pub hermes_home: Option<String>,
    /// Path or command name for the Hermes CLI (overrides HERMES_BIN)
    #[arg(long)]
    pub hermes_bin: Option<String>,
    /// Directory for completion marker files (overrides STATE_DIR)
    #[arg(long)]
    pub state_dir: Option<String>,
    /// Print planned action without modifying scripts or cron jobs
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Clone)]
struct CronJobEntry {
    id: String,
    script: String,
    enabled: bool,
    state: String,
    schedule_display: String,
    repeat_times: Option<u64>,
    deliver: Option<String>,
}

pub(crate) fn thread_hash_12(thread_id: &str) -> String {
    let digest = Sha256::digest(thread_id.as_bytes());
    hex::encode(&digest[..6])
}

pub(crate) fn auto_script_name(thread_id: &str) -> String {
    format!("t3_watch_auto_{}.sh", thread_hash_12(thread_id))
}

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn build_job_name(thread_id: &str, title: Option<&str>) -> String {
    let hash8 = &thread_hash_12(thread_id)[..8];
    if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
        let slug: String = t
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else if c == '-' || c == '_' || c.is_whitespace() {
                    '-'
                } else {
                    '-'
                }
            })
            .collect();
        let collapsed: String = slug
            .split('-')
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join("-");
        let short: String = collapsed.chars().take(28).collect();
        if !short.is_empty() {
            return format!("t3-watch-{short}-{hash8}");
        }
    }
    format!("t3-watch-{hash8}")
}

fn read_cron_jobs(jobs_path: &Path) -> Vec<CronJobEntry> {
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
        let Some(id) = job.get("id").and_then(Value::as_str) else {
            continue;
        };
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
        let schedule_display = job
            .get("schedule_display")
            .and_then(Value::as_str)
            .or_else(|| {
                job.get("schedule")
                    .and_then(|s| s.get("display"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("")
            .to_string();
        let repeat_times = job
            .get("repeat")
            .and_then(|r| r.get("times"))
            .and_then(Value::as_u64);
        let deliver = job
            .get("deliver")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        out.push(CronJobEntry {
            id: id.to_string(),
            script,
            enabled,
            state,
            schedule_display,
            repeat_times,
            deliver,
        });
    }
    out
}

fn script_matches_thread(scripts_dir: &Path, script_name: &str, thread_id: &str) -> bool {
    if script_name.is_empty() {
        return false;
    }
    let path = scripts_dir.join(script_name);
    let Ok(content) = fs::read_to_string(&path) else {
        return false;
    };
    let patterns = [
        format!("THREAD_ID=\"{thread_id}\""),
        format!("THREAD_ID='{thread_id}'"),
        format!("THREAD_ID={thread_id}"),
    ];
    patterns.iter().any(|p| content.contains(p))
}

fn find_existing_job<'a>(
    jobs: &'a [CronJobEntry],
    scripts_dir: &Path,
    thread_id: &str,
    expected_script: &str,
) -> Option<&'a CronJobEntry> {
    if let Some(job) = jobs.iter().find(|j| j.script == expected_script) {
        return Some(job);
    }
    jobs.iter()
        .find(|j| script_matches_thread(scripts_dir, &j.script, thread_id))
}

fn detect_deliver_target(
    cli_deliver: Option<&str>,
    jobs: &[CronJobEntry],
    sessions_json: &Path,
) -> Option<String> {
    if let Some(d) = cli_deliver.filter(|v| !v.is_empty()) {
        return Some(d.to_string());
    }
    if let Some(d) = nonempty_env("THREAD_WATCH_DELIVER") {
        return Some(d);
    }
    for job in jobs {
        if let Some(d) = &job.deliver {
            if d.starts_with("discord:") {
                return Some(d.clone());
            }
        }
    }
    if let Ok(text) = fs::read_to_string(sessions_json) {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) {
            let mut best: Option<(&str, String)> = None;
            for (key, entry) in &map {
                let is_discord = key.to_ascii_lowercase().contains("discord")
                    || entry
                        .get("origin")
                        .and_then(|o| o.get("platform"))
                        .and_then(Value::as_str)
                        == Some("discord");
                if !is_discord {
                    continue;
                }
                let chat_id = entry
                    .get("origin")
                    .and_then(|o| o.get("chat_id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                if let Some(cid) = chat_id {
                    let updated = entry
                        .get("updated_at")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if best.as_ref().map(|(u, _)| updated >= *u).unwrap_or(true) {
                        best = Some((updated, format!("discord:{cid}")));
                    }
                }
            }
            if let Some((_, target)) = best {
                return Some(target);
            }
        }
    }
    None
}

fn write_wrapper_script(
    script_path: &Path,
    hermes_home_dir: &Path,
    thread_id: &str,
    job_id: &str,
) -> Result<(), String> {
    if let Some(parent) = script_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("failed to create scripts dir: {e}"))?;
    }
    let wrapper_target = hermes_home_dir.join("scripts/muse-ops-thread-watch.sh");
    let content = format!(
        "#!/usr/bin/env bash\nset -euo pipefail\nexport THREAD_ID={}\nexport JOB_ID={}\nexec {}\n",
        shell_single_quote(thread_id),
        shell_single_quote(job_id),
        shell_single_quote(&wrapper_target.to_string_lossy()),
    );
    fs::write(script_path, content).map_err(|e| format!("failed to write wrapper script: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(script_path, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("failed to chmod wrapper script: {e}"))?;
    }
    Ok(())
}

fn extract_job_id_from_output(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(idx) = lower.find("id:") {
            let candidate = line[idx + 3..].trim().split_whitespace().next().unwrap_or("");
            let cleaned = candidate.trim_matches(|c: char| !c.is_ascii_alphanumeric());
            if cleaned.len() >= 8 {
                return Some(cleaned.to_string());
            }
        }
    }
    None
}

pub fn run(args: &Args) -> i32 {
    let thread_id = args
        .thread_id
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| nonempty_env("THREAD_ID"))
        .unwrap_or_default();
    if thread_id.is_empty() {
        eprintln!("error: --thread-id (or THREAD_ID) is required");
        return 2;
    }

    let home = hermes_home(args.hermes_home.as_deref());
    let scripts_dir = home.join("scripts");
    let jobs_path = home.join("cron/jobs.json");
    let sessions_json = home.join("sessions/sessions.json");
    let state_dir = args
        .state_dir
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(expand_tilde)
        .or_else(|| nonempty_env("STATE_DIR").map(|v| expand_tilde(&v)))
        .unwrap_or_else(|| home.join("cache"));
    let schedule = args
        .schedule
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| nonempty_env("THREAD_WATCH_SCHEDULE"))
        .unwrap_or_else(|| DEFAULT_SCHEDULE.to_string());
    let repeat = args
        .repeat
        .filter(|&r| r > 0)
        .or_else(|| {
            nonempty_env("THREAD_WATCH_REPEAT")
                .and_then(|v| v.trim().parse::<u32>().ok())
                .filter(|&r| r > 0)
        })
        .unwrap_or(DEFAULT_REPEAT);
    let hermes_bin = resolve_bin(args.hermes_bin.as_deref(), "HERMES_BIN", "hermes");

    let expected_script = auto_script_name(&thread_id);
    let jobs = read_cron_jobs(&jobs_path);
    let marker = state_dir.join(format!("t3_watch_done_{thread_id}.marker"));
    let wait_marker = state_dir.join(format!("t3_watch_wait_{thread_id}.marker"));

    if let Some(existing) = find_existing_job(&jobs, &scripts_dir, &thread_id, &expected_script) {
        let needs_edit = existing.schedule_display != schedule
            || existing.repeat_times != Some(repeat as u64);
        let is_paused = !existing.enabled || existing.state == "paused";
        let needs_resume = args.rearm && is_paused;
        let needs_marker_clear = args.rearm && (marker.exists() || wait_marker.exists());

        if args.dry_run {
            println!(
                "dry-run: existing job {} (script={}, edit={}, resume={}, clear_marker={})",
                existing.id, existing.script, needs_edit, needs_resume, needs_marker_clear
            );
            return 0;
        }

        if needs_marker_clear {
            let _ = fs::remove_file(&marker);
            let _ = fs::remove_file(&wait_marker);
        }
        if needs_edit {
            let repeat_str = repeat.to_string();
            let res = run_command_timeout(
                &hermes_bin,
                &[
                    "cron",
                    "edit",
                    &existing.id,
                    "--schedule",
                    &schedule,
                    "--repeat",
                    &repeat_str,
                ],
                Duration::from_secs(20),
            );
            if let Err(err) = res {
                eprintln!("error: failed to edit cron job {}: {err}", existing.id);
                return 1;
            }
        }
        if needs_resume {
            let res = run_command_timeout(
                &hermes_bin,
                &["cron", "resume", &existing.id],
                Duration::from_secs(20),
            );
            if let Err(err) = res {
                eprintln!("error: failed to resume cron job {}: {err}", existing.id);
                return 1;
            }
        }
        println!(
            "ensured: existing job {} (script={}, rearmed={}, resumed={})",
            existing.id, existing.script, needs_marker_clear, needs_resume
        );
        return 0;
    }

    let Some(deliver) = detect_deliver_target(args.deliver.as_deref(), &jobs, &sessions_json)
    else {
        eprintln!("error: could not determine delivery target; pass --deliver or set THREAD_WATCH_DELIVER");
        return 1;
    };
    let job_name = build_job_name(&thread_id, args.title.as_deref());
    let script_path = scripts_dir.join(&expected_script);

    if args.dry_run {
        println!(
            "dry-run: create job name={job_name} script={expected_script} schedule=\"{schedule}\" repeat={repeat} deliver={deliver}"
        );
        return 0;
    }

    if marker.exists() {
        let _ = fs::remove_file(&marker);
    }
    if wait_marker.exists() {
        let _ = fs::remove_file(&wait_marker);
    }

    if let Err(err) = write_wrapper_script(&script_path, &home, &thread_id, "") {
        eprintln!("error: {err}");
        return 1;
    }

    let repeat_str = repeat.to_string();
    let output = match run_command_timeout(
        &hermes_bin,
        &[
            "cron",
            "create",
            &schedule,
            "--name",
            &job_name,
            "--no-agent",
            "--script",
            &expected_script,
            "--deliver",
            &deliver,
            "--no-wrap-response",
            "--catch-up",
            "off",
            "--repeat",
            &repeat_str,
        ],
        Duration::from_secs(20),
    ) {
        Ok(out) => out,
        Err(err) => {
            eprintln!("error: failed to run hermes cron create: {err}");
            return 1;
        }
    };
    if !output.success {
        eprintln!("error: hermes cron create failed");
        return 1;
    }

    let jobs_after = read_cron_jobs(&jobs_path);
    let created_id = jobs_after
        .iter()
        .find(|j| j.script == expected_script)
        .map(|j| j.id.clone())
        .or_else(|| extract_job_id_from_output(&output.stdout))
        .unwrap_or_default();

    if !created_id.is_empty() {
        if let Err(err) = write_wrapper_script(&script_path, &home, &thread_id, &created_id) {
            eprintln!("warning: failed to update JOB_ID in script: {err}");
        }
    }

    println!("ensured: created job {created_id} (script={expected_script})");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_deterministic_script_and_job_name() {
        let s1 = auto_script_name("mcp:launch:abc123");
        let s2 = auto_script_name("mcp:launch:abc123");
        assert_eq!(s1, s2);
        assert!(s1.starts_with("t3_watch_auto_"));
        assert!(s1.ends_with(".sh"));

        let name = build_job_name("mcp:launch:abc123", Some("Fix Discord Profile!"));
        assert!(name.starts_with("t3-watch-fix-discord-profile-"));
    }

    #[test]
    fn single_quotes_escape_safely() {
        assert_eq!(shell_single_quote("abc"), "'abc'");
        assert_eq!(shell_single_quote("a'b"), "'a'\\''b'");
    }
}
