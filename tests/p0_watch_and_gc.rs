use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use sha2::{Digest, Sha256};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_muse-ops")
}

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "muse-ops-p0-test-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_executable(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn auto_script_name(thread_id: &str) -> String {
    let digest = Sha256::digest(thread_id.as_bytes());
    format!("t3_watch_auto_{}.sh", hex::encode(&digest[..6]))
}

fn touch_old(path: &Path) {
    let status = Command::new("touch")
        .args(["-d", "2026-12-01T00:00:00Z", path.to_str().unwrap()])
        .status()
        .unwrap();
    assert!(status.success());
}

fn make_fake_t3(dir: &Path, json_path: &Path) -> PathBuf {
    let t3 = dir.join("fake-t3");
    write_executable(&t3, "#!/bin/sh\ncat \"$FAKE_T3_JSON\"\n");
    fs::write(json_path, "{}").unwrap();
    t3
}

fn base_thread_watch_cmd(dir: &Path, t3: &Path, json_path: &Path, state_dir: &Path) -> Command {
    let mut cmd = Command::new(bin());
    cmd.arg("thread-watch")
        .env("THREAD_ID", "thread-wait")
        .env("JOB_ID", "job-1")
        .env("T3_BIN", t3)
        .env("HERMES_BIN", dir.join("fake-hermes"))
        .env("STATE_DIR", state_dir)
        .env("HERMES_ENV_PATH", dir.join("nonexistent.env"))
        .env_remove("OPENCODE_GO_API_KEY")
        .env_remove("T3_DB_PATH")
        .env("FAKE_T3_JSON", json_path)
        .env("MUSE_OPS_EVENTS_FILE", dir.join("events.jsonl"))
        .env("MUSE_OPS_TASKS_DIR", dir.join("tasks"));
    cmd
}

#[test]
fn p0_3_approval_wait_notifies_once_without_pausing_and_clears_marker() {
    let dir = temp_dir("approval");
    let json_path = dir.join("thread.json");
    let t3 = make_fake_t3(&dir, &json_path);
    let hermes_log = dir.join("hermes.log");
    write_executable(
        &dir.join("fake-hermes"),
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$FAKE_HERMES_LOG\"\n",
    );
    let state_dir = dir.join("state");
    let events_path = dir.join("events.jsonl");
    let wait_marker = state_dir.join("t3_watch_wait_thread-wait.marker");

    // 1) waitingForInput=true -> one needs_approval event, wait marker, no cron pause.
    fs::write(
        &json_path,
        r#"{"thread":{"status":"waiting","title":"Approval Task","link":"https://example.test/t/w","pendingRequestCount":1,"waitingForInput":true},"messages":[{"role":"assistant","text":"Please approve"}]}"#,
    )
    .unwrap();
    let run = || {
        let mut cmd = base_thread_watch_cmd(&dir, &t3, &json_path, &state_dir);
        cmd.env("FAKE_HERMES_LOG", &hermes_log);
        cmd.output().unwrap()
    };
    let first = run();
    assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));
    assert!(first.stdout.is_empty());
    let events: Vec<serde_json::Value> = fs::read_to_string(&events_path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["status"], "needs_approval");
    assert_eq!(events[0]["threadId"], "thread-wait");
    assert_eq!(events[0]["state"], "unprocessed");
    assert!(wait_marker.exists());
    assert!(!state_dir.join("t3_watch_done_thread-wait.marker").exists());
    assert!(!hermes_log.exists(), "approval wait must not pause cron");

    // 2) same wait state -> no duplicate event and no duplicate marker writes.
    let second = run();
    assert!(second.status.success());
    let count = fs::read_to_string(&events_path).unwrap().lines().count();
    assert_eq!(count, 1);
    assert!(!hermes_log.exists());

    // 3) wait resolved (running) -> wait marker cleared, no completion event.
    fs::write(
        &json_path,
        r#"{"thread":{"status":"running","title":"Approval Task"},"messages":[{"role":"assistant","text":"working"}]}"#,
    )
    .unwrap();
    let third = run();
    assert!(third.status.success());
    assert!(!wait_marker.exists());
    assert_eq!(
        fs::read_to_string(&events_path).unwrap().lines().count(),
        1
    );
}

#[test]
fn p0_3_pending_background_tasks_prevents_false_completion() {
    let dir = temp_dir("pending-bg");
    let json_path = dir.join("thread.json");
    let t3 = make_fake_t3(&dir, &json_path);
    let hermes_log = dir.join("hermes.log");
    write_executable(
        &dir.join("fake-hermes"),
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$FAKE_HERMES_LOG\"\n",
    );
    let state_dir = dir.join("state");
    let events_path = dir.join("events.jsonl");
    let done_marker = state_dir.join("t3_watch_done_thread-wait.marker");

    // Parent says completed but 2 background tasks still running -> no completion notification.
    fs::write(
        &json_path,
        r#"{"thread":{"status":"completed","title":"BG Task","pendingBackgroundTasks":2},"messages":[{"role":"assistant","text":"waiting for subagents"}]}"#,
    )
    .unwrap();
    let mut cmd = base_thread_watch_cmd(&dir, &t3, &json_path, &state_dir);
    cmd.env("FAKE_HERMES_LOG", &hermes_log);
    let out = cmd.output().unwrap();
    assert!(out.status.success());
    assert!(!events_path.exists());
    assert!(!done_marker.exists());
    assert!(!hermes_log.exists());

    // Background tasks finished -> completion event recorded and cron paused once.
    fs::write(
        &json_path,
        r#"{"thread":{"status":"completed","title":"BG Task","pendingBackgroundTasks":0},"messages":[{"role":"assistant","text":"all done"}]}"#,
    )
    .unwrap();
    let mut cmd = base_thread_watch_cmd(&dir, &t3, &json_path, &state_dir);
    cmd.env("FAKE_HERMES_LOG", &hermes_log);
    let out = cmd.output().unwrap();
    assert!(out.status.success());
    let events: Vec<serde_json::Value> = fs::read_to_string(&events_path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["status"], "completed");
    assert!(done_marker.exists());
    assert_eq!(fs::read_to_string(&hermes_log).unwrap().trim(), "cron pause job-1");
}

#[test]
fn p0_4_watcher_gc_dry_run_removes_only_old_paused_and_protects_active_inbox_and_t3() {
    let dir = temp_dir("gc");
    let hermes_home = dir.join("hermes");
    let scripts_dir = hermes_home.join("scripts");
    let cron_dir = hermes_home.join("cron");
    let cache_dir = hermes_home.join("cache");
    fs::create_dir_all(&scripts_dir).unwrap();
    fs::create_dir_all(&cron_dir).unwrap();
    fs::create_dir_all(&cache_dir).unwrap();

    let old_tid = "thread-old";
    let recent_tid = "thread-recent";
    let inbox_tid = "thread-inbox";
    let active_tid = "thread-active";
    let live_tid = "thread-live";

    let old_script = auto_script_name(old_tid);
    let recent_script = auto_script_name(recent_tid);
    let inbox_script = auto_script_name(inbox_tid);
    let active_script = auto_script_name(active_tid);
    let live_script = auto_script_name(live_tid);
    for (name, tid) in [
        (&old_script, old_tid),
        (&recent_script, recent_tid),
        (&inbox_script, inbox_tid),
        (&active_script, active_tid),
        (&live_script, live_tid),
    ] {
        fs::write(
            scripts_dir.join(name),
            format!("#!/bin/sh\nexport THREAD_ID='{tid}'\n"),
        )
        .unwrap();
    }
    // Old orphan script/marker (no cron job) should also be removed.
    let orphan_tid = "thread-orphan";
    let orphan_script = auto_script_name(orphan_tid);
    let orphan_script_path = scripts_dir.join(&orphan_script);
    fs::write(
        &orphan_script_path,
        format!("#!/bin/sh\nexport THREAD_ID='{orphan_tid}'\n"),
    )
    .unwrap();
    touch_old(&orphan_script_path);
    let orphan_marker = cache_dir.join(format!("t3_watch_done_{orphan_tid}.marker"));
    fs::write(&orphan_marker, "completed\n").unwrap();
    touch_old(&orphan_marker);

    // Markers for old paused job (removed with its cron job).
    let old_done_marker = cache_dir.join(format!("t3_watch_done_{old_tid}.marker"));
    let old_wait_marker = cache_dir.join(format!("t3_watch_wait_{old_tid}.marker"));
    fs::write(&old_done_marker, "completed\n").unwrap();
    fs::write(&old_wait_marker, "pending=1\n").unwrap();
    // Protected markers.
    let inbox_marker = cache_dir.join(format!("t3_watch_done_{inbox_tid}.marker"));
    fs::write(&inbox_marker, "completed\n").unwrap();
    touch_old(&inbox_marker);

    let jobs = serde_json::json!({
        "jobs": [
            {"id":"j-old","name":"t3-watch-old","script":old_script,"enabled":false,"state":"paused","paused_at":"2026-12-01T00:00:00Z","last_run_at":"2026-12-01T00:00:00Z"},
            {"id":"j-recent","name":"t3-watch-recent","script":recent_script,"enabled":false,"state":"paused","paused_at":"2026-12-24T00:00:00Z"},
            {"id":"j-inbox","name":"t3-watch-inbox","script":inbox_script,"enabled":false,"state":"paused","paused_at":"2026-12-01T00:00:00Z"},
            {"id":"j-active","name":"t3-watch-active","script":active_script,"enabled":false,"state":"paused","paused_at":"2026-12-01T00:00:00Z"},
            {"id":"j-live","name":"t3-watch-live","script":live_script,"enabled":true,"state":"scheduled","paused_at":null}
        ]
    });
    fs::write(cron_dir.join("jobs.json"), serde_json::to_string_pretty(&jobs).unwrap()).unwrap();

    // Unprocessed inbox event protects inbox_tid.
    let events_path = dir.join("events.jsonl");
    let ev = serde_json::json!({
        "eventId":"evt_1","threadId":inbox_tid,"title":"Inbox","status":"completed",
        "completedAt":"2026-12-20T00:00:00Z","link":"","source":"watcher","injected":false,"state":"unprocessed","processed":false,"verified":false
    });
    fs::write(&events_path, format!("{ev}\n")).unwrap();

    // T3 DB marks active_tid as running.
    let db = dir.join("state.sqlite");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE orchestration_v2_projection_threads (
            thread_id TEXT PRIMARY KEY, title TEXT, payload_json TEXT, archived_at TEXT, deleted_at TEXT
        );
        CREATE TABLE orchestration_v2_projection_runs (
            thread_id TEXT, status TEXT, ordinal INTEGER, requested_at TEXT, completed_at TEXT, payload_json TEXT
        );
        CREATE TABLE orchestration_v2_projection_runtime_requests (
            thread_id TEXT, status TEXT, resolved_at TEXT
        );
        CREATE TABLE orchestration_v2_projection_subagents (
            thread_id TEXT, status TEXT, completed_at TEXT
        );
        "#,
    )
    .unwrap();
    conn.execute(
        "INSERT INTO orchestration_v2_projection_threads (thread_id, title, payload_json, archived_at, deleted_at) VALUES (?1, 'Active', ?2, NULL, NULL)",
        rusqlite::params![active_tid, r#"{"worktreePath":"/tmp/wt"}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO orchestration_v2_projection_runs (thread_id, status, ordinal, requested_at, completed_at, payload_json) VALUES (?1, 'running', 1, '2026-12-25T00:00:00Z', NULL, '{}')",
        rusqlite::params![active_tid],
    )
    .unwrap();
    drop(conn);

    let hermes_log = dir.join("hermes.log");
    let fake_hermes = dir.join("fake-hermes");
    write_executable(
        &fake_hermes,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$FAKE_HERMES_LOG\"\n",
    );
    let run_gc = |dry_run: bool| {
        let mut cmd = Command::new(bin());
        cmd.arg("thread-watch-gc")
            .args(["--older-than-days", "7"])
            .args(["--now", "2026-12-25T00:00:00Z"])
            .args(["--hermes-home", hermes_home.to_str().unwrap()])
            .args(["--hermes-bin", fake_hermes.to_str().unwrap()])
            .args(["--events-file", events_path.to_str().unwrap()])
            .args(["--t3-db", db.to_str().unwrap()])
            .arg("--json")
            .env("FAKE_HERMES_LOG", &hermes_log);
        if dry_run {
            cmd.arg("--dry-run");
        }
        cmd.output().unwrap()
    };

    let dry = run_gc(true);
    assert!(dry.status.success(), "{}", String::from_utf8_lossy(&dry.stderr));
    let report: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(report["dryRun"], true);
    let removed_jobs: Vec<String> = report["removedCronJobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(removed_jobs, vec!["j-old".to_string()]);
    let removed_scripts: Vec<String> = report["removedScripts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(removed_scripts.contains(&old_script));
    assert!(removed_scripts.contains(&orphan_script));
    assert!(!removed_scripts.contains(&recent_script));
    assert!(!removed_scripts.contains(&inbox_script));
    assert!(!removed_scripts.contains(&active_script));
    assert!(!removed_scripts.contains(&live_script));
    let removed_markers: Vec<String> = report["removedMarkers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(removed_markers.contains(&format!("t3_watch_done_{old_tid}.marker")));
    assert!(removed_markers.contains(&format!("t3_watch_wait_{old_tid}.marker")));
    assert!(removed_markers.contains(&format!("t3_watch_done_{orphan_tid}.marker")));
    let protected = report["skippedProtected"].as_array().unwrap();
    let reasons: Vec<(String, String)> = protected
        .iter()
        .map(|p| {
            (
                p["target"].as_str().unwrap_or("").to_string(),
                p["reason"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    assert!(reasons.iter().any(|(t, r)| t == "j-inbox" && r == "unprocessed_inbox_event"));
    assert!(reasons.iter().any(|(t, r)| t == "j-active" && r == "active_t3_thread"));
    assert!(reasons.iter().any(|(t, r)| t == "j-live" && r == "active_watcher_cron"));
    assert!(reasons.iter().any(|(t, r)| t == "j-inbox" && r == "unprocessed_inbox_event"));
    // dry-run must not delete any real files or invoke hermes
    assert!(scripts_dir.join(&old_script).is_file());
    assert!(old_done_marker.is_file());
    assert!(!hermes_log.exists());

    let real = run_gc(false);
    assert!(real.status.success(), "{}", String::from_utf8_lossy(&real.stderr));
    let report2: serde_json::Value = serde_json::from_slice(&real.stdout).unwrap();
    assert_eq!(report2["dryRun"], false);
    assert!(!scripts_dir.join(&old_script).exists());
    assert!(!old_done_marker.exists());
    assert!(!old_wait_marker.exists());
    assert!(!orphan_script_path.exists());
    assert!(!orphan_marker.exists());
    // Protected/recent survive.
    assert!(scripts_dir.join(&recent_script).is_file());
    assert!(scripts_dir.join(&inbox_script).is_file());
    assert!(scripts_dir.join(&active_script).is_file());
    assert!(scripts_dir.join(&live_script).is_file());
    assert!(inbox_marker.is_file());
    let hermes_calls = fs::read_to_string(&hermes_log).unwrap();
    assert!(hermes_calls.contains("cron remove j-old"), "{hermes_calls}");
    assert!(!hermes_calls.contains("j-live"));
}
