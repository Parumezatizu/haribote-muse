use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread;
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
        "muse-ops-concurrency-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_executable(path: &Path, contents: &str) {
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn concurrent_event_record_and_inbox_mark_injected_have_zero_loss_or_corruption() {
    let dir = temp_dir("events-flock");
    let events_dir = dir.join("store");
    let events_path = events_dir.join("events.jsonl");
    let tasks_dir = dir.join("tasks");

    // Pre-populate 40 unprocessed events (each with an explicit event_id) to mark-injected,
    // plus 5 to verify and 5 to dismiss concurrently while 40 brand-new events are recorded.
    let pre_inject_count = 40usize;
    let new_record_count = 40usize;
    let pre_verify_count = 5usize;
    let pre_dismiss_count = 5usize;

    for i in 0..pre_inject_count {
        let out = Command::new(bin())
            .args([
                "event",
                "--events-file",
                events_path.to_str().unwrap(),
                "--tasks-dir",
                tasks_dir.to_str().unwrap(),
                "record",
                "--thread",
                &format!("pre-inject-{i}"),
                "--title",
                &format!("Pre Inject {i}"),
                "--event-id",
                &format!("evt_pre_{i}"),
                "--source",
                "watcher",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "seed pre-inject-{i} failed");
    }
    for i in 0..pre_verify_count {
        let out = Command::new(bin())
            .args([
                "event",
                "--events-file",
                events_path.to_str().unwrap(),
                "--tasks-dir",
                tasks_dir.to_str().unwrap(),
                "record",
                "--thread",
                &format!("pre-verify-{i}"),
                "--title",
                &format!("Pre Verify {i}"),
                "--event-id",
                &format!("evt_ver_{i}"),
                "--source",
                "watcher",
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
    }
    for i in 0..pre_dismiss_count {
        let out = Command::new(bin())
            .args([
                "event",
                "--events-file",
                events_path.to_str().unwrap(),
                "--tasks-dir",
                tasks_dir.to_str().unwrap(),
                "record",
                "--thread",
                &format!("pre-dismiss-{i}"),
                "--title",
                &format!("Pre Dismiss {i}"),
                "--event-id",
                &format!("evt_dis_{i}"),
                "--source",
                "watcher",
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
    }

    // Build an interleaved work queue of 90 operations executed concurrently across 12 worker threads.
    #[derive(Clone)]
    enum Op {
        Record(usize),
        MarkInjected(usize),
        Verify(usize),
        Dismiss(usize),
    }

    let mut ops = Vec::new();
    for i in 0..new_record_count {
        ops.push(Op::Record(i));
        ops.push(Op::MarkInjected(i));
        if i < pre_verify_count {
            ops.push(Op::Verify(i));
        }
        if i < pre_dismiss_count {
            ops.push(Op::Dismiss(i));
        }
    }
    let ops = Arc::new(ops);
    let idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let mut handles = Vec::new();
    for _ in 0..12 {
        let ops = Arc::clone(&ops);
        let idx = Arc::clone(&idx);
        let events_path = events_path.clone();
        let tasks_dir = tasks_dir.clone();
        handles.push(thread::spawn(move || {
            loop {
                let pos = idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if pos >= ops.len() {
                    break;
                }
                let out = match ops[pos] {
                    Op::Record(i) => Command::new(bin())
                        .args([
                            "event",
                            "--events-file",
                            events_path.to_str().unwrap(),
                            "--tasks-dir",
                            tasks_dir.to_str().unwrap(),
                            "record",
                            "--thread",
                            &format!("new-thread-{i}"),
                            "--title",
                            &format!("New Concurrent {i}"),
                            "--status",
                            "completed",
                            "--source",
                            "watcher",
                        ])
                        .output()
                        .unwrap(),
                    Op::MarkInjected(i) => Command::new(bin())
                        .args([
                            "inbox",
                            "--events-file",
                            events_path.to_str().unwrap(),
                            "--tasks-dir",
                            tasks_dir.to_str().unwrap(),
                            "mark-injected",
                            &format!("evt_pre_{i}"),
                        ])
                        .output()
                        .unwrap(),
                    Op::Verify(i) => Command::new(bin())
                        .args([
                            "inbox",
                            "--events-file",
                            events_path.to_str().unwrap(),
                            "--tasks-dir",
                            tasks_dir.to_str().unwrap(),
                            "verify",
                            &format!("pre-verify-{i}"),
                        ])
                        .output()
                        .unwrap(),
                    Op::Dismiss(i) => Command::new(bin())
                        .args([
                            "inbox",
                            "--events-file",
                            events_path.to_str().unwrap(),
                            "--tasks-dir",
                            tasks_dir.to_str().unwrap(),
                            "dismiss",
                            &format!("pre-dismiss-{i}"),
                            "--reason",
                            "concurrent test",
                        ])
                        .output()
                        .unwrap(),
                };
                assert!(
                    out.status.success(),
                    "concurrent op failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let raw = fs::read_to_string(&events_path).unwrap();
    let mut parsed: Vec<serde_json::Value> = Vec::new();
    for (line_no, line) in raw.lines().enumerate() {
        assert!(!line.trim().is_empty());
        let val: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("corrupted JSON on line {}: {e}: {line}", line_no + 1));
        parsed.push(val);
    }

    let expected_total = pre_inject_count + new_record_count + pre_verify_count + pre_dismiss_count;
    assert_eq!(parsed.len(), expected_total, "expected zero lost events");

    for i in 0..new_record_count {
        let tid = format!("new-thread-{i}");
        let ev = parsed
            .iter()
            .find(|e| e["threadId"] == tid)
            .unwrap_or_else(|| panic!("missing recorded event {tid}"));
        assert_eq!(ev["state"], "unprocessed");
        assert_eq!(ev["injected"], false);
    }
    for i in 0..pre_inject_count {
        let eid = format!("evt_pre_{i}");
        let ev = parsed
            .iter()
            .find(|e| e["eventId"] == eid)
            .unwrap_or_else(|| panic!("missing pre event {eid}"));
        assert_eq!(ev["injected"], true, "lost mark-injected for {eid}");
        assert_eq!(ev["injectionAttempts"], 1);
    }
    for i in 0..pre_verify_count {
        let tid = format!("pre-verify-{i}");
        let ev = parsed.iter().find(|e| e["threadId"] == tid).unwrap();
        assert_eq!(ev["state"], "verified");
    }
    for i in 0..pre_dismiss_count {
        let tid = format!("pre-dismiss-{i}");
        let ev = parsed.iter().find(|e| e["threadId"] == tid).unwrap();
        assert_eq!(ev["state"], "dismissed");
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn state_directories_are_0700_and_files_are_0600_across_subcommands() {
    let dir = temp_dir("perms");
    let events_dir = dir.join("data/muse-ops");
    let events_file = events_dir.join("events.jsonl");
    let cache_file = events_dir.join("todo-cache.json");
    let tasks_dir = events_dir.join("tasks");
    let todo_dir = dir.join("config/muse-ops");
    let todo_file = todo_dir.join("todo.json");
    let service_dir = dir.join("hermes/cache");
    let service_state = service_dir.join("t3_service_watch_state.json");
    let error_dir = dir.join("error-watch");
    let error_state = error_dir.join("watch.json");

    // 1) event record
    let out = Command::new(bin())
        .args([
            "event",
            "--events-file",
            events_file.to_str().unwrap(),
            "--tasks-dir",
            tasks_dir.to_str().unwrap(),
            "record",
            "--thread",
            "t-perm-1",
            "--title",
            "Perm Test",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    // 2) todo add + todo list (with fake t3 to write todo-cache.json)
    let fake_t3 = dir.join("fake-t3");
    write_executable(
        &fake_t3,
        r#"#!/bin/sh
echo '[{"threadId":"t-cache-1","projectId":"p1","title":"Cached","status":"running","model":"m","settled":false,"updatedAt":"2026-12-25T00:00:00Z"}]'
"#,
    );
    let out = Command::new(bin())
        .args([
            "todo",
            "--todo-file",
            todo_file.to_str().unwrap(),
            "--tasks-dir",
            tasks_dir.to_str().unwrap(),
            "add",
            "Manual Perm Task",
            "--id",
            "perm-task-1",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    let out = Command::new(bin())
        .args([
            "todo",
            "--todo-file",
            todo_file.to_str().unwrap(),
            "--tasks-dir",
            tasks_dir.to_str().unwrap(),
            "--cache-file",
            cache_file.to_str().unwrap(),
            "--events-file",
            events_file.to_str().unwrap(),
            "--t3-bin",
            fake_t3.to_str().unwrap(),
            "--t3-db",
            dir.join("missing.sqlite").to_str().unwrap(),
            "--no-sync",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    // 3) service-watch
    let fake_systemctl = dir.join("fake-systemctl");
    write_executable(&fake_systemctl, "#!/bin/sh\necho inactive\n");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let out = Command::new(bin())
        .args([
            "service-watch",
            "--systemctl-bin",
            fake_systemctl.to_str().unwrap(),
            "--health-url",
            &format!("http://127.0.0.1:{port}/"),
            "--state-path",
            service_state.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    // 4) error-watch
    let db_path = dir.join("t3.sqlite");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE orchestration_v2_projection_turn_items (
                thread_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                type TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                payload_json TEXT NOT NULL
            );
            CREATE TABLE orchestration_v2_projection_threads (
                thread_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                payload_json TEXT NOT NULL
            );
            INSERT INTO orchestration_v2_projection_threads VALUES ('t-err', 'Err', '{}');
            INSERT INTO orchestration_v2_projection_turn_items VALUES (
                't-err', 1, 'error', '2026-12-25T10:00:00Z', '{"message":"HTTP 503 Service Unavailable"}'
            );
            "#,
        )
        .unwrap();
    }
    let out = Command::new(bin())
        .args([
            "error-watch",
            "--t3-db",
            db_path.to_str().unwrap(),
            "--thread-id",
            "t-err",
            "--state-file",
            error_state.to_str().unwrap(),
            "--once",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    for d in [
        &events_dir,
        &todo_dir,
        &tasks_dir,
        &tasks_dir.join("perm-task-1"),
        &service_dir,
        &error_dir,
    ] {
        let mode = fs::metadata(d).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode,
            0o700,
            "expected dir 0700 on {}, got {:o}",
            d.display(),
            mode
        );
    }

    for f in [
        &events_file,
        &todo_file,
        &cache_file,
        &tasks_dir.join("perm-task-1/task.json"),
        &tasks_dir.join("perm-task-1/brief.md"),
        &tasks_dir.join("perm-task-1/log.jsonl"),
        &tasks_dir.join("perm-task-1/artifacts.json"),
        &service_state,
        &error_state,
    ] {
        let mode = fs::metadata(f).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode,
            0o600,
            "expected file 0600 on {}, got {:o}",
            f.display(),
            mode
        );
    }

    let _ = fs::remove_dir_all(&dir);
}
