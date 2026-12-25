use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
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
        "muse-ops-error-watch-test-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn create_db(path: &Path) {
    let conn = Connection::open(path).unwrap();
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
        "#,
    )
    .unwrap();
}

fn insert_thread(path: &Path, thread_id: &str, title: &str, link: Option<&str>) {
    let conn = Connection::open(path).unwrap();
    let payload = match link {
        Some(link) => serde_json::json!({ "link": link }),
        None => serde_json::json!({}),
    };
    conn.execute(
        "INSERT OR REPLACE INTO orchestration_v2_projection_threads (thread_id, title, payload_json) VALUES (?1, ?2, ?3)",
        rusqlite::params![thread_id, title, payload.to_string()],
    )
    .unwrap();
}

fn insert_error(
    path: &Path,
    thread_id: &str,
    ordinal: i64,
    item_type: &str,
    updated_at: &str,
    message: &str,
) {
    let conn = Connection::open(path).unwrap();
    let payload = serde_json::json!({
        "id": format!("turn-item:{thread_id}:{ordinal}"),
        "threadId": thread_id,
        "ordinal": ordinal,
        "type": item_type,
        "status": "failed",
        "updatedAt": updated_at,
        "failure": {
            "class": "provider_error",
            "message": message,
            "retryable": true
        }
    });
    conn.execute(
        "INSERT INTO orchestration_v2_projection_turn_items (thread_id, ordinal, type, updated_at, payload_json) VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![thread_id, ordinal, item_type, updated_at, payload.to_string()],
    )
    .unwrap();
}

fn run_watch(dir: &Path, db: &Path, args: &[&str]) -> Output {
    Command::new(bin())
        .arg("error-watch")
        .args(["--t3-db", db.to_str().unwrap()])
        .args(args)
        .env("HOME", dir)
        .env_remove("XDG_DATA_HOME")
        .env_remove("T3_DB_PATH")
        .env_remove("MUSE_OPS_ERROR_WATCH_STATE")
        .output()
        .unwrap()
}

#[test]
fn detects_503_then_suppresses_duplicate_and_reports_new_item() {
    let dir = temp_dir("detect");
    let db = dir.join("state.sqlite");
    create_db(&db);
    insert_thread(&db, "t1", "Carbon task", Some("https://example.test/t/1"));
    insert_error(
        &db,
        "t1",
        10,
        "error",
        "2026-12-25T10:00:00.000Z",
        "HTTP 503 Service Unavailable",
    );
    let state = dir.join("state.json");

    let first = run_watch(
        &dir,
        &db,
        &[
            "--thread-id",
            "t1",
            "--state-file",
            state.to_str().unwrap(),
            "--once",
        ],
    );
    assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));
    let stdout = String::from_utf8_lossy(&first.stdout);
    assert!(stdout.contains("HTTP 503"), "{stdout}");
    assert!(stdout.contains("Carbon task"), "{stdout}");
    assert!(stdout.contains("t1"), "{stdout}");
    assert!(stdout.contains("2026-12-25T10:00:00.000Z"), "{stdout}");
    assert!(stdout.contains("HTTP 503 Service Unavailable"), "{stdout}");
    assert!(stdout.contains("https://example.test/t/1"), "{stdout}");
    assert!(stdout.contains("自動通知・未検証"), "{stdout}");
    assert!(state.exists());
    let state_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&state).unwrap()).unwrap();
    assert_eq!(state_json["version"], 1);
    assert_eq!(state_json["entries"].as_object().unwrap().len(), 1);

    // Same item is not reported twice.
    let second = run_watch(
        &dir,
        &db,
        &[
            "--thread-id",
            "t1",
            "--state-file",
            state.to_str().unwrap(),
            "--once",
        ],
    );
    assert!(second.status.success());
    assert!(second.stdout.is_empty(), "{}", String::from_utf8_lossy(&second.stdout));

    // A newer matching item is reported once.
    insert_error(
        &db,
        "t1",
        20,
        "terminal_failure",
        "2026-12-25T10:05:00.000Z",
        "upstream returned Service Unavailable",
    );
    let third = run_watch(
        &dir,
        &db,
        &[
            "--thread-id",
            "t1",
            "--state-file",
            state.to_str().unwrap(),
            "--once",
        ],
    );
    assert!(third.status.success());
    let stdout = String::from_utf8_lossy(&third.stdout);
    assert!(stdout.contains("2026-12-25T10:05:00.000Z"), "{stdout}");
    assert!(stdout.contains("upstream returned Service Unavailable"), "{stdout}");

    let fourth = run_watch(
        &dir,
        &db,
        &[
            "--thread-id",
            "t1",
            "--state-file",
            state.to_str().unwrap(),
            "--once",
        ],
    );
    assert!(fourth.status.success());
    assert!(fourth.stdout.is_empty());
}

#[test]
fn non_matching_errors_and_other_item_types_stay_silent_exit_zero() {
    let dir = temp_dir("silent");
    let db = dir.join("state.sqlite");
    create_db(&db);
    insert_thread(&db, "t1", "No Match", None);
    insert_error(
        &db,
        "t1",
        1,
        "error",
        "2026-12-25T10:00:00.000Z",
        "HTTP 500 Internal Server Error",
    );
    insert_error(
        &db,
        "t1",
        2,
        "command_execution",
        "2026-12-25T10:01:00.000Z",
        "HTTP 503 in command output is not an error item",
    );
    let state = dir.join("state.json");

    for extra in [vec![], vec!["--json"]] {
        let mut args = vec![
            "--thread-id",
            "t1",
            "--state-file",
            state.to_str().unwrap(),
            "--once",
        ];
        args.extend(extra);
        let out = run_watch(&dir, &db, &args);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(out.stdout.is_empty(), "{}", String::from_utf8_lossy(&out.stdout));
    }
    assert!(!state.exists());
}

#[test]
fn supports_multiple_patterns_case_insensitive_and_custom_502() {
    let dir = temp_dir("patterns");
    let db = dir.join("state.sqlite");
    create_db(&db);
    insert_thread(&db, "t502", "Bad Gateway Thread", None);
    insert_error(
        &db,
        "t502",
        1,
        "error",
        "2026-12-25T10:00:00.000Z",
        "upstream HTTP 502 Bad Gateway",
    );
    insert_thread(&db, "t503", "Upper Case Thread", None);
    insert_error(
        &db,
        "t503",
        1,
        "terminal_failure",
        "2026-12-25T10:01:00.000Z",
        "provider returned SERVICE UNAVAILABLE",
    );

    let out502 = run_watch(
        &dir,
        &db,
        &[
            "--thread-id",
            "t502",
            "--pattern",
            "502",
            "--pattern",
            "Service Unavailable",
            "--state-file",
            dir.join("state-502.json").to_str().unwrap(),
            "--once",
        ],
    );
    assert!(out502.status.success(), "{}", String::from_utf8_lossy(&out502.stderr));
    let stdout = String::from_utf8_lossy(&out502.stdout);
    assert!(stdout.contains("HTTP 502"), "{stdout}");
    assert!(stdout.contains("Bad Gateway Thread"), "{stdout}");

    let out503 = run_watch(
        &dir,
        &db,
        &[
            "--thread-id",
            "t503",
            "--state-file",
            dir.join("state-503.json").to_str().unwrap(),
            "--once",
        ],
    );
    assert!(out503.status.success(), "{}", String::from_utf8_lossy(&out503.stderr));
    let stdout = String::from_utf8_lossy(&out503.stdout);
    assert!(stdout.contains("HTTP 503"), "{stdout}");
    assert!(stdout.contains("Upper Case Thread"), "{stdout}");
}

#[test]
fn since_boundary_is_inclusive_and_older_items_are_ignored() {
    let dir = temp_dir("since");
    let db = dir.join("state.sqlite");
    create_db(&db);
    insert_thread(&db, "t-old", "Old Error", None);
    insert_error(
        &db,
        "t-old",
        1,
        "error",
        "2026-12-25T09:59:59.999Z",
        "HTTP 503 old",
    );
    insert_thread(&db, "t-eq", "Boundary Error", None);
    insert_error(
        &db,
        "t-eq",
        1,
        "error",
        "2026-12-25T10:00:00.000Z",
        "HTTP 503 boundary",
    );

    let old = run_watch(
        &dir,
        &db,
        &[
            "--thread-id",
            "t-old",
            "--since",
            "2026-12-25T10:00:00Z",
            "--state-file",
            dir.join("state-old.json").to_str().unwrap(),
            "--once",
        ],
    );
    assert!(old.status.success(), "{}", String::from_utf8_lossy(&old.stderr));
    assert!(old.stdout.is_empty(), "{}", String::from_utf8_lossy(&old.stdout));

    // Same instant expressed with an offset (+09:00) still includes the boundary item.
    let eq = run_watch(
        &dir,
        &db,
        &[
            "--thread-id",
            "t-eq",
            "--since",
            "2026-12-25T19:00:00+09:00",
            "--state-file",
            dir.join("state-eq.json").to_str().unwrap(),
            "--once",
        ],
    );
    assert!(eq.status.success(), "{}", String::from_utf8_lossy(&eq.stderr));
    let stdout = String::from_utf8_lossy(&eq.stdout);
    assert!(stdout.contains("Boundary Error"), "{stdout}");
    assert!(stdout.contains("2026-12-25T10:00:00.000Z"), "{stdout}");
}

#[test]
fn json_output_is_machine_readable_and_empty_when_nothing_new() {
    let dir = temp_dir("json");
    let db = dir.join("state.sqlite");
    create_db(&db);
    insert_thread(&db, "t-json", "JSON Thread", Some("https://example.test/json"));
    insert_error(
        &db,
        "t-json",
        42,
        "error",
        "2026-12-25T11:00:00.000Z",
        "HTTP 503 upstream overloaded",
    );
    let state = dir.join("state.json");

    let out = run_watch(
        &dir,
        &db,
        &[
            "--thread-id",
            "t-json",
            "--state-file",
            state.to_str().unwrap(),
            "--once",
            "--json",
        ],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let detections = parsed["detections"].as_array().unwrap();
    assert_eq!(detections.len(), 1);
    assert_eq!(detections[0]["threadId"], "t-json");
    assert_eq!(detections[0]["title"], "JSON Thread");
    assert_eq!(detections[0]["ordinal"], 42);
    assert_eq!(detections[0]["updatedAt"], "2026-12-25T11:00:00.000Z");
    assert_eq!(detections[0]["kind"], "HTTP 503");
    assert_eq!(detections[0]["matchedPatterns"][0], "503");
    assert_eq!(detections[0]["message"], "HTTP 503 upstream overloaded");
    assert_eq!(detections[0]["link"], "https://example.test/json");

    let again = run_watch(
        &dir,
        &db,
        &[
            "--thread-id",
            "t-json",
            "--state-file",
            state.to_str().unwrap(),
            "--once",
            "--json",
        ],
    );
    assert!(again.status.success());
    assert!(again.stdout.is_empty());
}

#[test]
fn state_is_isolated_per_thread_and_supports_multiple_thread_ids() {
    let dir = temp_dir("threads");
    let db = dir.join("state.sqlite");
    create_db(&db);
    insert_thread(&db, "ta", "Thread A", None);
    insert_thread(&db, "tb", "Thread B", None);
    insert_error(
        &db,
        "ta",
        1,
        "error",
        "2026-12-25T10:00:00.000Z",
        "HTTP 503 A",
    );
    insert_error(
        &db,
        "tb",
        2,
        "error",
        "2026-12-25T10:05:00.000Z",
        "HTTP 503 B",
    );

    // Sharing one explicit state file: each thread is tracked independently.
    let shared = dir.join("shared-state.json");
    let a = run_watch(
        &dir,
        &db,
        &[
            "--thread-id",
            "ta",
            "--state-file",
            shared.to_str().unwrap(),
            "--once",
        ],
    );
    assert!(a.status.success());
    let stdout_a = String::from_utf8_lossy(&a.stdout);
    assert!(stdout_a.contains("Thread A"), "{stdout_a}");
    assert!(!stdout_a.contains("Thread B"), "{stdout_a}");

    let b = run_watch(
        &dir,
        &db,
        &[
            "--thread-id",
            "tb",
            "--state-file",
            shared.to_str().unwrap(),
            "--once",
        ],
    );
    assert!(b.status.success());
    let stdout_b = String::from_utf8_lossy(&b.stdout);
    assert!(stdout_b.contains("Thread B"), "{stdout_b}");
    assert!(!stdout_b.contains("Thread A"), "{stdout_b}");

    let a_again = run_watch(
        &dir,
        &db,
        &[
            "--thread-id",
            "ta",
            "--state-file",
            shared.to_str().unwrap(),
            "--once",
        ],
    );
    assert!(a_again.status.success());
    assert!(a_again.stdout.is_empty());
    let b_again = run_watch(
        &dir,
        &db,
        &[
            "--thread-id",
            "tb",
            "--state-file",
            shared.to_str().unwrap(),
            "--once",
        ],
    );
    assert!(b_again.status.success());
    assert!(b_again.stdout.is_empty());

    // Multiple --thread-id values in one invocation report both new errors.
    let both = run_watch(
        &dir,
        &db,
        &[
            "--thread-id",
            "ta",
            "--thread-id",
            "tb",
            "--state-file",
            dir.join("both-state.json").to_str().unwrap(),
            "--once",
        ],
    );
    assert!(both.status.success(), "{}", String::from_utf8_lossy(&both.stderr));
    let stdout_both = String::from_utf8_lossy(&both.stdout);
    assert!(stdout_both.contains("Thread A"), "{stdout_both}");
    assert!(stdout_both.contains("Thread B"), "{stdout_both}");
    let both_again = run_watch(
        &dir,
        &db,
        &[
            "--thread-id",
            "ta",
            "--thread-id",
            "tb",
            "--state-file",
            dir.join("both-state.json").to_str().unwrap(),
            "--once",
        ],
    );
    assert!(both_again.status.success());
    assert!(both_again.stdout.is_empty());
}

#[test]
fn default_state_files_are_separated_by_thread_and_pattern() {
    let dir = temp_dir("default-state");
    let data_dir = dir.join("data");
    let db = dir.join("state.sqlite");
    create_db(&db);
    insert_thread(&db, "tx", "Thread X", None);
    insert_thread(&db, "ty", "Thread Y", None);
    insert_error(
        &db,
        "tx",
        1,
        "error",
        "2026-12-25T10:00:00.000Z",
        "HTTP 503 X",
    );
    insert_error(
        &db,
        "ty",
        1,
        "error",
        "2026-12-25T10:00:00.000Z",
        "HTTP 503 Y",
    );

    let run_with_home = |args: &[&str]| {
        Command::new(bin())
            .arg("error-watch")
            .args(["--t3-db", db.to_str().unwrap()])
            .args(args)
            .env("HOME", &dir)
            .env("XDG_DATA_HOME", &data_dir)
            .env_remove("T3_DB_PATH")
            .env_remove("MUSE_OPS_ERROR_WATCH_STATE")
            .output()
            .unwrap()
    };

    let x = run_with_home(&["--thread-id", "tx", "--once"]);
    assert!(x.status.success());
    assert!(String::from_utf8_lossy(&x.stdout).contains("Thread X"));
    let y = run_with_home(&["--thread-id", "ty", "--once"]);
    assert!(y.status.success());
    assert!(String::from_utf8_lossy(&y.stdout).contains("Thread Y"));

    // Default state is written under XDG_DATA_HOME/muse-ops/error-watch.
    let default_dir = data_dir.join("muse-ops/error-watch");
    let files: Vec<String> = fs::read_dir(&default_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(files.len(), 2, "{files:?}");
    assert!(files.iter().all(|f| f.starts_with("watch-") && f.ends_with(".json")));

    // Different pattern sets produce different default state paths.
    let x502 = run_with_home(&["--thread-id", "tx", "--pattern", "502", "--once"]);
    assert!(x502.status.success());
    // No 502 match, so no new state file is written.
    let files_after: Vec<String> = fs::read_dir(&default_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(files_after.len(), 2);

    // Re-running x is silent because its default state recorded the item.
    let x_again = run_with_home(&["--thread-id", "tx", "--once"]);
    assert!(x_again.status.success());
    assert!(x_again.stdout.is_empty());
}

#[test]
fn invalid_since_is_an_error() {
    let dir = temp_dir("invalid-since");
    let db = dir.join("state.sqlite");
    create_db(&db);
    insert_thread(&db, "t1", "T", None);
    let out = run_watch(
        &dir,
        &db,
        &[
            "--thread-id",
            "t1",
            "--since",
            "not-a-date",
            "--state-file",
            dir.join("state.json").to_str().unwrap(),
            "--once",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid --since"));
}
