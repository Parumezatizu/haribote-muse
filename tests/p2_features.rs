use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_muse-ops")
}

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "muse-ops-p2-test-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn create_capacity_db(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE orchestration_v2_projection_threads (
            thread_id TEXT PRIMARY KEY,
            title TEXT,
            payload_json TEXT,
            archived_at TEXT,
            deleted_at TEXT
        );
        CREATE TABLE orchestration_v2_projection_runs (
            thread_id TEXT,
            ordinal INTEGER,
            status TEXT,
            provider TEXT,
            payload_json TEXT
        );
        CREATE TABLE orchestration_v2_projection_subagents (
            thread_id TEXT,
            status TEXT,
            completed_at TEXT
        );
        CREATE TABLE orchestration_v2_projection_runtime_requests (
            thread_id TEXT,
            status TEXT,
            resolved_at TEXT
        );
        "#,
    )
    .unwrap();
}

fn add_active_thread(
    db: &Path,
    tid: &str,
    title: &str,
    status: &str,
    model: &str,
    provider: &str,
) {
    let conn = Connection::open(db).unwrap();
    let payload = serde_json::json!({
        "modelSelection": {"model": model},
        "providerInstanceId": provider
    });
    conn.execute(
        "INSERT INTO orchestration_v2_projection_threads (thread_id, title, payload_json, archived_at, deleted_at)
         VALUES (?1, ?2, ?3, NULL, NULL)",
        rusqlite::params![tid, title, payload.to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO orchestration_v2_projection_runs (thread_id, ordinal, status, provider, payload_json)
         VALUES (?1, 1, ?2, ?3, ?4)",
        rusqlite::params![tid, status, provider, payload.to_string()],
    )
    .unwrap();
}

fn write_snapshot(path: &Path, gemini_remaining: f64) {
    let snap = serde_json::json!({
        "version": 1,
        "fetchedAt": 1798198434121u64,
        "providers": {
            "gemini-web": {
                "id": "gemini-web",
                "status": "ok",
                "windows": [
                    {"id": "gemini_web_five_hour", "label": "5-hour", "usedPercent": 100.0 - gemini_remaining, "remainingPercent": gemini_remaining, "resetAt": 1798200000000u64}
                ]
            },
            "opencode-go": {
                "id": "opencode-go",
                "status": "ok",
                "windows": [
                    {"id": "opencode_go_weekly", "label": "Weekly", "usedPercent": 30.0, "remainingPercent": 70.0}
                ]
            }
        }
    });
    fs::write(path, serde_json::to_string_pretty(&snap).unwrap()).unwrap();
}

fn run_capacity(db: &Path, snapshot: &Path, extra: &[&str]) -> serde_json::Value {
    let mut cmd = Command::new(bin());
    cmd.arg("capacity")
        .args(["--t3-db", db.to_str().unwrap()])
        .args(["--quota-snapshot", snapshot.to_str().unwrap()])
        .arg("--json")
        .args(extra);
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn p2_2_capacity_reports_active_threads_subagents_and_quota_guardrails() {
    let dir = temp_dir("capacity");
    let snapshot = dir.join("snapshot.json");
    write_snapshot(&snapshot, 80.0);

    // 1) Safe to run in parallel: no active Gemini threads.
    let db_ok = dir.join("ok.sqlite");
    create_capacity_db(&db_ok);
    add_active_thread(&db_ok, "d1", "DeepSeek Task", "running", "deepseek-v4.1-flash", "opencode-go");
    {
        let conn = Connection::open(&db_ok).unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_subagents (thread_id, status, completed_at) VALUES ('d1', 'running', NULL)",
            [],
        )
        .unwrap();
    }
    let report = run_capacity(&db_ok, &snapshot, &["--max-parallel", "2"]);
    assert_eq!(report["allowParallel"], true);
    assert_eq!(report["activeThreads"], 1);
    assert_eq!(report["activeGeminiThreads"], 0);
    assert_eq!(report["activeSubagents"], 1);
    assert_eq!(report["activeSubagentThreads"], 1);
    assert_eq!(report["geminiMinRemainingPercent"], 80.0);
    assert_eq!(report["recommended"]["action"], "proceed");
    assert_eq!(report["quota"]["available"], true);
    assert_eq!(report["quota"]["providers"]["gemini-web"]["minRemainingPercent"], 80.0);

    // 2) Parallel limit reached: 2 active Gemini threads with maxParallel=2.
    let db_limit = dir.join("limit.sqlite");
    create_capacity_db(&db_limit);
    add_active_thread(&db_limit, "g1", "Gemini 1", "running", "gemini-4-carbon", "pi");
    add_active_thread(&db_limit, "g2", "Gemini 2", "waiting", "gemini-web-local/gemini-helium-task", "pi");
    let report = run_capacity(&db_limit, &snapshot, &["--max-parallel", "2"]);
    assert_eq!(report["allowParallel"], false);
    assert_eq!(report["activeGeminiThreads"], 2);
    let reasons = report["reasons"].as_array().unwrap();
    assert!(reasons.iter().any(|r| r.as_str().unwrap().contains("parallel_limit")));
    assert_eq!(report["recommended"]["action"], "serialize");
    assert_eq!(report["recommended"]["fallbackModel"], "opencode-go/deepseek-v4.1-flash");

    // 3) Low quota: even with zero active Gemini threads, remaining 5% disables parallel.
    let snapshot_low = dir.join("snapshot-low.json");
    write_snapshot(&snapshot_low, 5.0);
    let report = run_capacity(&db_ok, &snapshot_low, &["--max-parallel", "2"]);
    assert_eq!(report["allowParallel"], false);
    assert_eq!(report["geminiMinRemainingPercent"], 5.0);
    let reasons = report["reasons"].as_array().unwrap();
    assert!(reasons.iter().any(|r| r.as_str().unwrap().contains("gemini_quota_low")));
    assert_eq!(report["recommended"]["action"], "fallback_deepseek");

    // 4) Missing snapshot does not crash; quota unavailable is reported and parallel stays allowed if DB is fine.
    let report = run_capacity(&db_ok, &dir.join("does-not-exist.json"), &["--max-parallel", "2"]);
    assert_eq!(report["allowParallel"], true);
    assert_eq!(report["quota"]["available"], false);
    assert!(report["quota"]["warnings"].as_array().unwrap().iter().any(|w| {
        w.as_str().unwrap().contains("snapshot not found")
    }));
}

#[test]
fn p2_3_stats_aggregates_events_tasks_and_t3_models_within_window() {
    let dir = temp_dir("stats");
    let events_path = dir.join("events.jsonl");
    let tasks_dir = dir.join("tasks");
    let db = dir.join("state.sqlite");

    let events = [
        serde_json::json!({
            "eventId": "evt_verified", "threadId": "ta", "title": "Verified", "status": "completed",
            "completedAt": "2026-12-24T00:00:00Z", "source": "watcher", "state": "verified",
            "processed": true, "verified": true, "verifiedAt": "2026-12-24T00:10:00Z",
            "updatedAt": "2026-12-24T00:10:00Z"
        }),
        serde_json::json!({
            "eventId": "evt_dismissed", "threadId": "tb", "title": "Dismissed", "status": "failed",
            "completedAt": "2026-12-24T01:00:00Z", "source": "watcher", "state": "dismissed",
            "processed": true, "verified": false, "dismissedAt": "2026-12-24T01:05:00Z",
            "updatedAt": "2026-12-24T01:05:00Z"
        }),
        serde_json::json!({
            "eventId": "evt_wait", "threadId": "tc", "title": "Needs Approval", "status": "needs_approval",
            "completedAt": "2026-12-24T02:00:00Z", "source": "watcher", "state": "unprocessed",
            "processed": false, "verified": false, "updatedAt": "2026-12-24T02:00:00Z"
        }),
        serde_json::json!({
            "eventId": "evt_old", "threadId": "old", "title": "Old", "status": "completed",
            "completedAt": "2026-12-01T00:00:00Z", "source": "watcher", "state": "verified",
            "processed": true, "verified": true, "verifiedAt": "2026-12-01T00:05:00Z",
            "updatedAt": "2026-12-01T00:05:00Z"
        }),
    ];
    let mut ev_text = String::new();
    for e in events {
        ev_text.push_str(&serde_json::to_string(&e).unwrap());
        ev_text.push('\n');
    }
    fs::write(&events_path, ev_text).unwrap();

    // Task store fixture via CLI.
    let new_task = Command::new(bin())
        .args([
            "task",
            "--tasks-dir",
            tasks_dir.to_str().unwrap(),
            "new",
            "Stats Task",
            "--id",
            "st1",
            "--status",
            "blocked",
            "--acceptance",
            "ac1",
            "--acceptance",
            "ac2",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(new_task.status.success(), "{}", String::from_utf8_lossy(&new_task.stderr));
    let upd = Command::new(bin())
        .args([
            "task",
            "--tasks-dir",
            tasks_dir.to_str().unwrap(),
            "update",
            "st1",
            "--acceptance-status",
            "ac-1=pass",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(upd.status.success(), "{}", String::from_utf8_lossy(&upd.stderr));
    let ver = Command::new(bin())
        .args([
            "task",
            "--tasks-dir",
            tasks_dir.to_str().unwrap(),
            "verify",
            "st1",
            "--path",
            "/tmp/synthetic-artifact",
            "--verdict",
            "pass",
            "--sha256",
            "abc123",
            "--size-bytes",
            "1",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(ver.status.success(), "{}", String::from_utf8_lossy(&ver.stderr));

    // T3 SQLite fixture.
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE orchestration_v2_projection_runs (
            run_id TEXT,
            thread_id TEXT,
            ordinal INTEGER,
            provider TEXT,
            status TEXT,
            requested_at TEXT,
            completed_at TEXT,
            payload_json TEXT
        );
        CREATE TABLE orchestration_v2_projection_turn_items (
            thread_id TEXT,
            run_id TEXT,
            type TEXT,
            updated_at TEXT,
            payload_json TEXT
        );
        "#,
    )
    .unwrap();
    let runs = [
        ("run:t:a1", "ta", 1, "completed", "2026-12-20T00:00:00Z", Some("2026-12-20T00:02:00Z"), "alpha"),
        ("run:t:a2", "ta", 2, "failed", "2026-12-20T01:00:00Z", Some("2026-12-20T01:01:00Z"), "alpha"),
        ("run:t:b1", "tb", 1, "completed", "2026-12-21T00:00:00Z", Some("2026-12-21T00:00:30Z"), "beta"),
        ("run:t:b2", "tb", 2, "completed", "2026-12-01T00:00:00Z", Some("2026-12-01T00:00:10Z"), "beta"),
    ];
    for (rid, tid, ordinal, status, req, comp, model) in runs {
        let payload = serde_json::json!({"modelSelection": {"model": model}});
        conn.execute(
            "INSERT INTO orchestration_v2_projection_runs (run_id, thread_id, ordinal, provider, status, requested_at, completed_at, payload_json)
             VALUES (?1, ?2, ?3, 'pi', ?4, ?5, ?6, ?7)",
            rusqlite::params![rid, tid, ordinal, status, req, comp, payload.to_string()],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO orchestration_v2_projection_turn_items (thread_id, run_id, type, updated_at, payload_json)
         VALUES ('ta', 'run:t:a2', 'error', '2026-12-20T01:01:00Z', ?1)",
        [serde_json::json!({"failure":{"message":"HTTP 503 Service Unavailable"}}).to_string()],
    )
    .unwrap();
    drop(conn);

    let out = Command::new(bin())
        .args([
            "stats",
            "--days",
            "7",
            "--now",
            "2026-12-25T00:00:00Z",
            "--events-file",
            events_path.to_str().unwrap(),
            "--tasks-dir",
            tasks_dir.to_str().unwrap(),
            "--t3-db",
            db.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["days"], 7);
    assert_eq!(report["windowStart"], "2026-12-18T00:00:00Z");

    assert_eq!(report["events"]["total"], 3);
    assert_eq!(report["events"]["verified"], 1);
    assert_eq!(report["events"]["dismissed"], 1);
    assert_eq!(report["events"]["unprocessed"], 1);
    assert_eq!(report["events"]["needsApproval"], 1);
    assert_eq!(report["events"]["verifiedRatePct"], 33.33);
    assert_eq!(report["events"]["dismissRatePct"], 33.33);
    assert_eq!(report["events"]["avgTimeToVerifySeconds"], 600.0);
    assert_eq!(report["events"]["oldestUnprocessedAgeSeconds"], 79200);

    assert_eq!(report["tasks"]["total"], 1);
    assert_eq!(report["tasks"]["blocked"], 1);
    assert_eq!(report["tasks"]["acceptanceTotal"], 2);
    assert_eq!(report["tasks"]["acceptancePassed"], 1);
    assert_eq!(report["tasks"]["artifactsTotal"], 1);

    assert_eq!(report["t3"]["totalRuns"], 3);
    assert_eq!(report["t3"]["completed"], 2);
    assert_eq!(report["t3"]["failed"], 1);
    assert_eq!(report["t3"]["overallCompletionRatePct"], 66.67);
    assert_eq!(report["t3"]["error503429"], 1);
    assert_eq!(report["t3"]["overall503429RatePct"], 33.33);
    assert_eq!(report["t3"]["avgDurationSeconds"], 70.0);

    let alpha = &report["t3"]["models"]["alpha"];
    assert_eq!(alpha["totalRuns"], 2);
    assert_eq!(alpha["completed"], 1);
    assert_eq!(alpha["completionRatePct"], 50.0);
    assert_eq!(alpha["error503429"], 1);
    assert_eq!(alpha["error503429RatePct"], 50.0);
    assert_eq!(alpha["avgDurationSeconds"], 90.0);
    let beta = &report["t3"]["models"]["beta"];
    assert_eq!(beta["totalRuns"], 1);
    assert_eq!(beta["completionRatePct"], 100.0);
    assert_eq!(beta["error503429RatePct"], 0.0);
}
