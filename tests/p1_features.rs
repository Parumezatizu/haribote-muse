use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
        "muse-ops-p1-test-{name}-{}-{nanos}",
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

fn create_full_db(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE orchestration_v2_projection_threads (
            thread_id TEXT PRIMARY KEY,
            project_id TEXT,
            title TEXT,
            created_at TEXT,
            updated_at TEXT,
            archived_at TEXT,
            deleted_at TEXT,
            payload_json TEXT
        );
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
        CREATE TABLE orchestration_v2_projection_runtime_requests (
            runtime_request_id TEXT,
            thread_id TEXT,
            node_id TEXT,
            provider_turn_id TEXT,
            kind TEXT,
            status TEXT,
            created_at TEXT,
            resolved_at TEXT,
            payload_json TEXT
        );
        CREATE TABLE orchestration_v2_projection_subagents (
            subagent_id TEXT,
            thread_id TEXT,
            run_id TEXT,
            parent_node_id TEXT,
            provider TEXT,
            provider_thread_id TEXT,
            child_thread_id TEXT,
            origin TEXT,
            status TEXT,
            started_at TEXT,
            completed_at TEXT,
            updated_at TEXT,
            payload_json TEXT
        );
        CREATE TABLE orchestration_v2_projection_turn_items (
            turn_item_id TEXT,
            thread_id TEXT,
            run_id TEXT,
            node_id TEXT,
            provider_thread_id TEXT,
            provider_turn_id TEXT,
            parent_item_id TEXT,
            ordinal INTEGER,
            type TEXT,
            status TEXT,
            updated_at TEXT,
            payload_json TEXT,
            inline_work_output INTEGER DEFAULT 0
        );
        CREATE TABLE orchestration_v2_projection_messages (
            message_id TEXT,
            thread_id TEXT,
            run_id TEXT,
            node_id TEXT,
            role TEXT,
            streaming INTEGER,
            created_at TEXT,
            updated_at TEXT,
            payload_json TEXT,
            search_text TEXT,
            cjk_bigrams TEXT
        );
        "#,
    )
    .unwrap();
}

fn insert_thread(db: &Path, tid: &str, title: &str, payload: serde_json::Value, created_at: &str) {
    let conn = Connection::open(db).unwrap();
    conn.execute(
        "INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title, created_at, updated_at, archived_at, deleted_at, payload_json)
         VALUES (?1, 'p1', ?2, ?3, ?3, NULL, NULL, ?4)",
        rusqlite::params![tid, title, created_at, payload.to_string()],
    )
    .unwrap();
}

fn insert_run(
    db: &Path,
    tid: &str,
    ordinal: i64,
    status: &str,
    requested_at: &str,
    completed_at: Option<&str>,
    model: &str,
) {
    let conn = Connection::open(db).unwrap();
    let payload = serde_json::json!({
        "id": format!("run:{tid}:{ordinal}"),
        "threadId": tid,
        "ordinal": ordinal,
        "modelSelection": {"model": model}
    });
    conn.execute(
        "INSERT INTO orchestration_v2_projection_runs (run_id, thread_id, ordinal, provider, status, requested_at, completed_at, payload_json)
         VALUES (?1, ?2, ?3, 'pi', ?4, ?5, ?6, ?7)",
        rusqlite::params![
            format!("run:{tid}:{ordinal}"),
            tid,
            ordinal,
            status,
            requested_at,
            completed_at,
            payload.to_string()
        ],
    )
    .unwrap();
}

fn insert_item(
    db: &Path,
    tid: &str,
    run_id: Option<&str>,
    ordinal: i64,
    item_type: &str,
    updated_at: &str,
    payload: serde_json::Value,
) {
    let conn = Connection::open(db).unwrap();
    conn.execute(
        "INSERT INTO orchestration_v2_projection_turn_items (turn_item_id, thread_id, run_id, ordinal, type, status, updated_at, payload_json)
         VALUES (?1, ?2, ?3, ?4, ?5, 'completed', ?6, ?7)",
        rusqlite::params![
            format!("ti:{tid}:{ordinal}"),
            tid,
            run_id,
            ordinal,
            item_type,
            updated_at,
            payload.to_string()
        ],
    )
    .unwrap();
}

#[test]
fn p1_1_error_watch_active_scans_running_and_waiting_and_records_inbox_and_task_log() {
    let dir = temp_dir("error-watch-active");
    let db = dir.join("state.sqlite");
    create_full_db(&db);
    insert_thread(&db, "t1", "Running 503", serde_json::json!({"link": "https://example.test/t/1"}), "2026-12-25T09:00:00Z");
    insert_thread(&db, "t2", "Waiting 429", serde_json::json!({}), "2026-12-25T09:00:00Z");
    insert_thread(&db, "t3", "Finished 503", serde_json::json!({}), "2026-12-25T09:00:00Z");
    insert_run(&db, "t1", 1, "running", "2026-12-25T09:00:00Z", None, "m");
    insert_run(&db, "t2", 1, "waiting", "2026-12-25T09:00:00Z", None, "m");
    insert_run(&db, "t3", 1, "completed", "2026-12-25T09:00:00Z", Some("2026-12-25T09:10:00Z"), "m");
    // t2 also has an unresolved runtime request.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_runtime_requests (runtime_request_id, thread_id, node_id, kind, status, created_at, resolved_at, payload_json)
             VALUES ('rr1', 't2', 'n1', 'approval', 'pending', '2026-12-25T09:01:00Z', NULL, '{}')",
            [],
        )
        .unwrap();
    }
    insert_item(&db, "t1", Some("run:t1:1"), 10, "error", "2026-12-25T09:05:00Z", serde_json::json!({"failure":{"message":"HTTP 503 Service Unavailable"}}));
    insert_item(&db, "t2", Some("run:t2:1"), 10, "terminal_failure", "2026-12-25T09:06:00Z", serde_json::json!({"message":"Model endpoint returned HTTP 429"}));
    insert_item(&db, "t3", Some("run:t3:1"), 10, "error", "2026-12-25T09:07:00Z", serde_json::json!({"failure":{"message":"HTTP 503 Service Unavailable"}}));

    let events_path = dir.join("events.jsonl");
    let tasks_dir = dir.join("tasks");
    let state_file = dir.join("watch-state.json");
    let task_new = Command::new(bin())
        .args([
            "task",
            "--tasks-dir",
            tasks_dir.to_str().unwrap(),
            "new",
            "Running Task",
            "--thread",
            "t1",
            "--id",
            "t1task",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(task_new.status.success(), "{}", String::from_utf8_lossy(&task_new.stderr));

    let run = || {
        Command::new(bin())
            .arg("error-watch")
            .args(["--t3-db", db.to_str().unwrap()])
            .args(["--active", "--to-inbox", "--json"])
            .args(["--events-file", events_path.to_str().unwrap()])
            .args(["--tasks-dir", tasks_dir.to_str().unwrap()])
            .args(["--state-file", state_file.to_str().unwrap()])
            .output()
            .unwrap()
    };
    let out = run();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let detections = json["detections"].as_array().unwrap();
    assert_eq!(detections.len(), 2, "{}", String::from_utf8_lossy(&out.stdout));
    let ids: Vec<&str> = detections
        .iter()
        .map(|d| d["threadId"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"t1"));
    assert!(ids.contains(&"t2"));
    assert!(!ids.contains(&"t3"));

    let events: Vec<serde_json::Value> = fs::read_to_string(&events_path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(events.len(), 2);
    for ev in &events {
        assert_eq!(ev["source"], "error-watch");
        assert_eq!(ev["status"], "provider_error");
        assert_eq!(ev["state"], "unprocessed");
    }
    assert!(events.iter().any(|e| e["threadId"] == "t1"));
    assert!(events.iter().any(|e| e["threadId"] == "t2"));

    let log_path = tasks_dir.join("t1task/log.jsonl");
    let log_lines: Vec<serde_json::Value> = fs::read_to_string(&log_path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(log_lines.iter().any(|l| l["kind"] == "event_recorded" && l["threadId"] == "t1"));

    // Second scan suppresses duplicates.
    let out2 = run();
    assert!(out2.status.success());
    assert!(out2.stdout.is_empty(), "{}", String::from_utf8_lossy(&out2.stdout));
    assert_eq!(fs::read_to_string(&events_path).unwrap().lines().count(), 2);
    assert_eq!(fs::read_to_string(&log_path).unwrap().lines().count(), log_lines.len());
}

struct HttpMock {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl HttpMock {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let handle = thread::spawn(move || {
            use std::io::{Read, Write};
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 1024];
                        let _ = stream.read(&mut buf);
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        );
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for HttpMock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn p1_2_service_watch_multi_config_transitions_and_target_cli() {
    let dir = temp_dir("service-multi");
    let http = HttpMock::start();
    let fake_systemctl = dir.join("fake-systemctl");
    write_executable(
        &fake_systemctl,
        "#!/bin/sh\nif [ \"$3\" = \"svc-a.service\" ]; then echo active; else cat \"$FAKE_B_STATE\"; fi\n",
    );
    let b_state = dir.join("b-state");
    fs::write(&b_state, "inactive\n").unwrap();
    let state_path = dir.join("multi-state.json");
    let config_path = dir.join("services.json");
    let url = format!("http://127.0.0.1:{}/health", http.port);
    fs::write(
        &config_path,
        serde_json::json!({
            "services": [
                {"name": "svc-a", "unit": "svc-a.service", "url": url},
                {"name": "svc-b", "unit": "svc-b.service", "url": url}
            ]
        })
        .to_string(),
    )
    .unwrap();

    let run = || {
        Command::new(bin())
            .arg("service-watch")
            .args(["--config", config_path.to_str().unwrap()])
            .args(["--state-path", state_path.to_str().unwrap()])
            .args(["--systemctl-bin", fake_systemctl.to_str().unwrap()])
            .env("FAKE_B_STATE", &b_state)
            .output()
            .unwrap()
    };

    // First run: svc-a healthy (silent), svc-b down (reported once).
    let first = run();
    assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));
    let stdout = String::from_utf8_lossy(&first.stdout);
    assert!(stdout.contains("⚠️ svc-b がダウンしています"), "{stdout}");
    assert!(!stdout.contains("svc-a"), "{stdout}");
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(state["targets"]["svc-a"]["healthy"], true);
    assert_eq!(state["targets"]["svc-b"]["healthy"], false);
    assert_eq!(state["targets"]["svc-b"]["service"], "inactive");

    // Still down -> silent.
    let second = run();
    assert!(second.status.success());
    assert!(second.stdout.is_empty(), "{}", String::from_utf8_lossy(&second.stdout));

    // Recovery of svc-b -> reported once.
    fs::write(&b_state, "active\n").unwrap();
    let third = run();
    assert!(third.status.success());
    let stdout = String::from_utf8_lossy(&third.stdout);
    assert!(stdout.contains("✅ svc-b が復旧しました"), "{stdout}");
    let fourth = run();
    assert!(fourth.status.success());
    assert!(fourth.stdout.is_empty());

    // CLI --target mode (http-only target, unit empty) writes one state JSON and stays silent when healthy.
    let target_state = dir.join("target-state.json");
    let out = Command::new(bin())
        .arg("service-watch")
        .args(["--target", &format!("web::{}", url)])
        .args(["--state-path", target_state.to_str().unwrap()])
        .args(["--systemctl-bin", fake_systemctl.to_str().unwrap()])
        .env("FAKE_B_STATE", &b_state)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.stdout.is_empty());
    let tstate: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&target_state).unwrap()).unwrap();
    assert_eq!(tstate["targets"]["web"]["healthy"], true);
    assert_eq!(tstate["targets"]["web"]["service"], "skipped");
    assert_eq!(tstate["targets"]["web"]["http"], "HTTP 200");
}

fn git(wt: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(wt)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .output()
        .unwrap()
}

fn init_git_repo(wt: &Path) -> String {
    fs::create_dir_all(wt).unwrap();
    assert!(git(wt, &["init", "-q"]).status.success());
    fs::write(wt.join("README.md"), "hello\n").unwrap();
    assert!(git(wt, &["add", "README.md"]).status.success());
    let commit = git(wt, &["commit", "-q", "-m", "initial"]);
    assert!(commit.status.success(), "{}", String::from_utf8_lossy(&commit.stderr));
    let out = git(wt, &["rev-parse", "HEAD"]);
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn p1_3_verify_thread_pass_false_report_linux_violation_and_record() {
    let dir = temp_dir("verify-thread");
    let db = dir.join("state.sqlite");
    create_full_db(&db);
    let wt = dir.join("worktree");
    let sha = init_git_repo(&wt);
    let artifact = wt.join("artifact.txt");
    fs::write(&artifact, "verified artifact\n").unwrap();

    // Normal thread: 2 file_change, 3 command_execution, 1 error.
    insert_thread(
        &db,
        "t1",
        "Normal Thread",
        serde_json::json!({"worktreePath": wt.to_string_lossy(), "status": "completed"}),
        "2026-01-01T00:00:00Z",
    );
    insert_run(&db, "t1", 1, "completed", "2026-01-01T00:00:00Z", Some("2026-01-01T00:10:00Z"), "m");
    for i in 0..2 {
        insert_item(&db, "t1", Some("run:t1:1"), 10 + i, "file_change", "2026-01-01T00:01:00Z", serde_json::json!({"path":"a.txt"}));
    }
    for i in 0..3 {
        insert_item(&db, "t1", Some("run:t1:1"), 20 + i, "command_execution", "2026-01-01T00:02:00Z", serde_json::json!({"command":"cargo test"}));
    }
    insert_item(&db, "t1", Some("run:t1:1"), 30, "error", "2026-01-01T00:03:00Z", serde_json::json!({"message":"minor warning"}));

    // False-report thread: zero file_change and zero command_execution.
    insert_thread(
        &db,
        "t2",
        "Fake Thread",
        serde_json::json!({"worktreePath": wt.to_string_lossy(), "status": "completed"}),
        "2026-01-01T00:00:00Z",
    );

    // Windows violation thread.
    let tailnet_ip = format!("100.64.{}.{}", 10, 20);
    insert_thread(
        &db,
        "t3",
        "Windows Thread",
        serde_json::json!({"worktreePath": wt.to_string_lossy(), "status": "completed"}),
        "2026-01-01T00:00:00Z",
    );
    insert_item(&db, "t3", Some("run:t3:1"), 1, "file_change", "2026-01-01T00:01:00Z", serde_json::json!({"path":"x"}));
    insert_item(
        &db,
        "t3",
        Some("run:t3:1"),
        2,
        "command_execution",
        "2026-01-01T00:02:00Z",
        serde_json::json!({"command": r"C:\Users\demo\run.bat"}),
    );
    insert_item(
        &db,
        "t3",
        Some("run:t3:1"),
        3,
        "command_execution",
        "2026-01-01T00:03:00Z",
        serde_json::json!({"command": format!("ssh {} powershell", tailnet_ip)}),
    );

    let tasks_dir = dir.join("tasks");

    // 1) PASS with path + commit checks.
    let pass = Command::new(bin())
        .arg("verify-thread")
        .arg("t1")
        .args(["--t3-db", db.to_str().unwrap()])
        .args(["--check-path", artifact.to_str().unwrap()])
        .args(["--check-commit", &sha])
        .args(["--tasks-dir", tasks_dir.to_str().unwrap()])
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(pass.status.code(), Some(0), "{}", String::from_utf8_lossy(&pass.stdout));
    let report: serde_json::Value = serde_json::from_slice(&pass.stdout).unwrap();
    assert_eq!(report["verdict"], "PASS");
    assert_eq!(report["fileChangeCount"], 2);
    assert_eq!(report["commandExecutionCount"], 3);
    assert_eq!(report["errorCount"], 1);
    assert_eq!(report["suspectFalseReport"], false);
    assert_eq!(report["executionStartedAt"], "2026-01-01T00:00:00Z");
    let p = &report["checks"]["paths"][0];
    assert_eq!(p["exists"], true);
    assert_eq!(p["ok"], true);
    assert!(p["sizeBytes"].as_u64().unwrap() > 0);
    assert_eq!(p["sha256"].as_str().unwrap().len(), 64);
    let c = &report["checks"]["commits"][0];
    assert_eq!(c["ok"], true);
    assert_eq!(c["objectType"], "commit");
    assert!(report["checks"]["gitStatusShort"].as_str().unwrap().contains("artifact.txt"));

    // 1b) Missing path makes verdict FAIL.
    let missing = Command::new(bin())
        .arg("verify-thread")
        .arg("t1")
        .args(["--t3-db", db.to_str().unwrap()])
        .args(["--check-path", wt.join("does-not-exist.txt").to_str().unwrap()])
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(1));
    let mreport: serde_json::Value = serde_json::from_slice(&missing.stdout).unwrap();
    assert_eq!(mreport["verdict"], "FAIL");

    // 2) SUSPECT_FALSE_REPORT when no file_change and no command_execution.
    let fake = Command::new(bin())
        .arg("verify-thread")
        .arg("t2")
        .args(["--t3-db", db.to_str().unwrap()])
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(fake.status.code(), Some(1));
    let freport: serde_json::Value = serde_json::from_slice(&fake.stdout).unwrap();
    assert_eq!(freport["verdict"], "SUSPECT_FALSE_REPORT");
    assert_eq!(freport["suspectFalseReport"], true);
    assert_eq!(freport["fileChangeCount"], 0);
    assert_eq!(freport["commandExecutionCount"], 0);

    // 3) --linux-only catches C:\ and SSH to tailnet IP.
    let win = Command::new(bin())
        .arg("verify-thread")
        .arg("t3")
        .args(["--t3-db", db.to_str().unwrap()])
        .arg("--linux-only")
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(win.status.code(), Some(1));
    let wreport: serde_json::Value = serde_json::from_slice(&win.stdout).unwrap();
    assert_eq!(wreport["verdict"], "FAIL");
    assert_eq!(wreport["linuxOnly"]["enabled"], true);
    let kinds: Vec<&str> = wreport["linuxOnly"]["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"windows_drive_path"), "{kinds:?}");
    assert!(kinds.contains(&"windows_ssh_tailnet"), "{kinds:?}");
    assert!(!wreport["violations"].as_array().unwrap().is_empty());

    // 4) --record updates linked task artifacts.json and log.jsonl.
    let new_task = Command::new(bin())
        .args([
            "task",
            "--tasks-dir",
            tasks_dir.to_str().unwrap(),
            "new",
            "Verify Task",
            "--thread",
            "t1",
            "--id",
            "vt1",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(new_task.status.success(), "{}", String::from_utf8_lossy(&new_task.stderr));
    let rec = Command::new(bin())
        .arg("verify-thread")
        .arg("t1")
        .args(["--t3-db", db.to_str().unwrap()])
        .args(["--check-path", artifact.to_str().unwrap()])
        .args(["--check-commit", &sha])
        .args(["--tasks-dir", tasks_dir.to_str().unwrap()])
        .arg("--record")
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(rec.status.code(), Some(0), "{}", String::from_utf8_lossy(&rec.stdout));
    let rreport: serde_json::Value = serde_json::from_slice(&rec.stdout).unwrap();
    assert_eq!(rreport["recordedTasks"][0], "vt1");
    let artifacts: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(tasks_dir.join("vt1/artifacts.json")).unwrap(),
    )
    .unwrap();
    let arr = artifacts.as_array().unwrap();
    assert!(arr.iter().any(|a| a["path"] == artifact.to_string_lossy().as_ref() && a["verdict"] == "pass"));
    assert!(arr.iter().any(|a| a["path"] == format!("git:{sha}") && a["verdict"] == "pass"));
    let log: Vec<serde_json::Value> = fs::read_to_string(tasks_dir.join("vt1/log.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(log.iter().any(|l| l["kind"] == "verify_thread" && l["threadId"] == "t1"));
}

#[allow(dead_code)]
fn unused_stream(_s: TcpStream) {}
