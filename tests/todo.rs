use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_muse-ops")
}

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "muse-ops-todo-test-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_executable(path: &Path, contents: &str) {
    fs::write(path, contents).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn fake_t3(dir: &Path) -> PathBuf {
    let t3 = dir.join("fake-t3");
    write_executable(&t3, "#!/bin/sh\ncat \"$FAKE_T3_JSON\"\n");
    t3
}

fn base_cmd(dir: &Path, todo_file: &Path, cache_file: &Path) -> Command {
    let mut cmd = Command::new(bin());
    cmd.env("HOME", dir)
        .env("T3_DB_PATH", dir.join("nonexistent.sqlite"))
        .env("HERMES_HOME", dir.join("hermes"))
        .env("MUSE_OPS_TODO_FILE", todo_file)
        .env("MUSE_OPS_TODO_CACHE", cache_file)
        .env_remove("T3_BIN");
    cmd
}

fn now_iso_ago(secs: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let ts = now.saturating_sub(secs);
    let days = (ts / 86_400) as i64;
    let rem = ts % 86_400;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    if m <= 2 {
        y += 1;
    }
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

fn thread_json(
    id: &str,
    project_id: &str,
    project: &str,
    title: &str,
    status: &str,
    model: &str,
    settled: bool,
    waiting: bool,
    updated_at: &str,
) -> serde_json::Value {
    let _ = project;
    serde_json::json!({
        "threadId": id,
        "projectId": project_id,
        "title": title,
        "link": format!("https://example.test/threads/{id}"),
        "status": status,
        "model": model,
        "settled": settled,
        "settledAt": if settled { Some(updated_at) } else { None },
        "waitingForInput": waiting,
        "blockedOnThreadWait": false,
        "snoozed": false,
        "parentThreadId": null,
        "itemCount": 3,
        "createdAt": updated_at,
        "updatedAt": updated_at
    })
}

#[test]
fn manual_task_crud_and_dashboard_without_t3() {
    let dir = temp_dir("crud");
    let todo_file = dir.join("config/todo.json");
    let cache_file = dir.join("cache/todo-cache.json");
    let missing_t3 = dir.join("missing-t3");

    // add active task
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args([
            "todo",
            "add",
            "Rust CLIを仕上げる",
            "--project",
            "haribote-muse",
            "--status",
            "active",
            "--owner",
            "muse",
            "--note",
            "テスト追加",
            "--link",
            "https://example.test/task/1",
            "--id",
            "task-1",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("追加しました: task-1"));

    // add backlog task with auto id, then waiting task
    for (title, status) in [("資料を読む", "backlog"), ("返答待ち案件", "waiting")] {
        let out = base_cmd(&dir, &todo_file, &cache_file)
            .args(["todo", "add", title, "--project", "manual-proj", "--status", status])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    // duplicate id fails
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["todo", "add", "dup", "--id", "task-1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("already exists"));

    // invalid status fails
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["todo", "add", "bad", "--status", "nonsense"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid status"));

    // done task
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["todo", "add", "完了済み", "--status", "active", "--id", "task-done"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["todo", "done", "task-done"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("完了にしました: task-done"));

    // reopen -> backlog
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["todo", "reopen", "task-done"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("再開しました: task-done"));
    let saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&todo_file).unwrap()).unwrap();
    let reopened = saved["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "task-done")
        .unwrap();
    assert_eq!(reopened["status"], "backlog");

    // dashboard with failing T3 still shows manual tasks
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["todo", "--json", "--t3-bin", missing_t3.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let dash: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(dash["t3"]["ok"], false);
    assert_eq!(dash["t3"]["source"], "none");
    let items = dash["items"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    let active = items.iter().find(|i| i["id"] == "task-1").unwrap();
    assert_eq!(active["group"], "running");
    assert_eq!(active["owner"], "muse");
    assert_eq!(active["note"], "テスト追加");
    let waiting = items.iter().find(|i| i["title"] == "返答待ち案件").unwrap();
    assert_eq!(waiting["group"], "waiting");
    let backlog = items.iter().find(|i| i["title"] == "資料を読む").unwrap();
    assert_eq!(backlog["group"], "backlog");

    // human output has all groups and task titles
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["todo", "--t3-bin", missing_t3.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("■ 今実行中 (1)"));
    assert!(text.contains("Rust CLIを仕上げる"));
    assert!(text.contains("■ 待ち・ブロック (1)"));
    assert!(text.contains("■ 未着手 (2)"));
    assert!(text.contains("T3: 取得不可"));
}

#[test]
fn t3_classification_stale_filter_all_and_cache_fallback() {
    let dir = temp_dir("t3-groups");
    let todo_file = dir.join("todo.json");
    let cache_file = dir.join("cache/todo-cache.json");
    let t3 = fake_t3(&dir);
    let t3_json = dir.join("threads.json");
    let t3_db = dir.join("statev2.sqlite");
    {
        let conn = rusqlite::Connection::open(&t3_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                workspace_root TEXT NOT NULL,
                created_at TEXT NOT NULL,
                deleted_at TEXT
            );
            INSERT INTO projection_projects VALUES ('proj-a','alpha','/tmp/alpha','2026-01-01T00:00:00Z',NULL);
            INSERT INTO projection_projects VALUES ('proj-b','beta','/tmp/beta','2026-01-01T00:00:00Z',NULL);",
        )
        .unwrap();
    }
    let now = now_iso_ago(0);
    let stale_ts = now_iso_ago(45 * 60);
    let threads = serde_json::json!([
        thread_json("t-run", "proj-a", "alpha", "実行中ジョブ", "running", "gemini-web-local/gemini-carbon-task", false, false, &now),
        thread_json("t-stale", "proj-a", "alpha", "止まり気味ジョブ", "running", "model-x", false, false, &stale_ts),
        thread_json("t-review", "proj-b", "beta", "完了未settle", "completed", "gpt-6.3-astra", false, false, &now),
        thread_json("t-failed", "proj-b", "beta", "失敗未settle", "failed", "gpt-6.3-astra", false, false, &now),
        thread_json("t-wait", "proj-a", "alpha", "入力待ち", "running", "m", false, true, &now),
        thread_json("t-done", "proj-b", "beta", "settle済み", "completed", "m", true, false, &now)
    ]);
    fs::write(&t3_json, threads.to_string()).unwrap();

    // Add manual tasks to verify mixing + project filter
    for args in [
        vec!["todo", "add", "手動進行中", "--project", "alpha", "--status", "active", "--id", "m-active"],
        vec!["todo", "add", "手動blocked", "--project", "beta", "--status", "blocked", "--id", "m-blocked"],
        vec!["todo", "add", "手動done", "--project", "alpha", "--status", "done", "--id", "m-done"],
    ] {
        let out = base_cmd(&dir, &todo_file, &cache_file)
            .args(&args)
            .env("FAKE_T3_JSON", &t3_json)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    let run_json = |extra: &[&str]| -> serde_json::Value {
        let mut cmd = base_cmd(&dir, &todo_file, &cache_file);
        cmd.env("T3_DB_PATH", &t3_db);
        cmd.arg("todo").arg("--json");
        cmd.args([
            "--t3-bin",
            t3.to_str().unwrap(),
            "--stale-minutes",
            "30",
        ]);
        cmd.args(extra);
        cmd.env("FAKE_T3_JSON", &t3_json);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    };

    let dash = run_json(&[]);
    assert_eq!(dash["t3"]["ok"], true);
    assert_eq!(dash["t3"]["source"], "live");
    let items = dash["items"].as_array().unwrap();
    // default hides settled T3 thread but keeps manual done
    assert!(!items.iter().any(|i| i["id"] == "t-done"));
    assert!(items.iter().any(|i| i["id"] == "m-done" && i["group"] == "done"));

    let find = |id: &str| items.iter().find(|i| i["id"] == id).unwrap();
    assert_eq!(find("t-run")["group"], "running");
    assert_eq!(find("t-run")["stale"], false);
    assert_eq!(find("t-stale")["group"], "running");
    assert_eq!(find("t-stale")["stale"], true);
    assert_eq!(find("t-review")["group"], "review");
    assert_eq!(find("t-failed")["group"], "review");
    assert_eq!(find("t-wait")["group"], "waiting");
    assert_eq!(find("m-active")["group"], "running");
    assert_eq!(find("m-blocked")["group"], "waiting");
    assert_eq!(find("t-run")["model"], "gemini-web-local/gemini-carbon-task");
    assert_eq!(find("t-run")["project"], "alpha");
    assert!(find("t-run")["link"].as_str().unwrap().contains("/threads/t-run"));
    assert!(find("t-run")["threadId"].is_string());

    // --all includes settled T3
    let dash_all = run_json(&["--all"]);
    let all_items = dash_all["items"].as_array().unwrap();
    let done = all_items.iter().find(|i| i["id"] == "t-done").unwrap();
    assert_eq!(done["group"], "done");
    assert_eq!(done["settled"], true);

    // --project filters both T3 and manual
    let dash_alpha = run_json(&["--project", "alpha"]);
    let alpha_items = dash_alpha["items"].as_array().unwrap();
    assert!(alpha_items.iter().all(|i| i["project"] == "alpha"));
    assert!(alpha_items.iter().any(|i| i["id"] == "m-active"));
    assert!(!alpha_items.iter().any(|i| i["id"] == "m-blocked"));
    assert!(!alpha_items.iter().any(|i| i["id"] == "t-review"));

    // human output shows stale marking and group headers
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args([
            "todo",
            "--t3-bin",
            t3.to_str().unwrap(),
            "--stale-minutes",
            "30",
        ])
        .env("T3_DB_PATH", &t3_db)
        .env("FAKE_T3_JSON", &t3_json)
        .output()
        .unwrap();
    assert!(out.status.success());
    let human = String::from_utf8_lossy(&out.stdout);
    assert!(human.contains("■ 今実行中 (3)"));
    assert!(human.contains("STALE"));
    assert!(human.contains("■ 要確認 (2)"));
    assert!(human.contains("■ 完了 (1)"));

    // cache was written; break t3 and confirm cache fallback retains threads
    assert!(cache_file.exists());
    let broken = dir.join("broken-t3");
    write_executable(&broken, "#!/bin/sh\necho boom >&2\nexit 3\n");
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["todo", "--json", "--t3-bin", broken.to_str().unwrap()])
        .env("T3_DB_PATH", &t3_db)
        .output()
        .unwrap();
    assert!(out.status.success());
    let dash_cache: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(dash_cache["t3"]["ok"], false);
    assert_eq!(dash_cache["t3"]["source"], "cache");
    assert_eq!(dash_cache["t3"]["threadCount"], 6);
    assert!(dash_cache["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["id"] == "t-run"));
    assert!(dash_cache["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["id"] == "m-active"));
    assert!(dash_cache["t3"]["error"].as_str().unwrap().contains("boom"));
}

#[test]
fn t3_timeout_falls_back_without_cache_and_html_output_is_self_contained() {
    let dir = temp_dir("timeout-html");
    let todo_file = dir.join("todo.json");
    let cache_file = dir.join("cache/todo-cache.json");
    let slow_t3 = dir.join("slow-t3");
    write_executable(&slow_t3, "#!/bin/sh\nsleep 5\n");
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["todo", "add", "タイムアウトでも見える", "--id", "keep-me"])
        .output()
        .unwrap();
    assert!(out.status.success());

    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args([
            "todo",
            "--json",
            "--t3-bin",
            slow_t3.to_str().unwrap(),
            "--t3-timeout-secs",
            "1",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let dash: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(dash["t3"]["ok"], false);
    assert_eq!(dash["t3"]["source"], "none");
    assert!(dash["t3"]["error"].as_str().unwrap().contains("timed out"));
    assert!(dash["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["id"] == "keep-me"));

    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["todo", "--html", "--t3-bin", slow_t3.to_str().unwrap(), "--t3-timeout-secs", "1"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let html = String::from_utf8_lossy(&out.stdout);
    assert!(html.starts_with("<!doctype html>"));
    assert!(html.contains("タイムアウトでも見える"));
    assert!(!html.contains("<script src="));
    assert!(!html.contains("<link rel=\"stylesheet\""));
}

#[test]
fn cron_jobs_are_reported_as_auxiliary_info_without_deliver_targets() {
    let dir = temp_dir("cron");
    let todo_file = dir.join("todo.json");
    let cache_file = dir.join("cache/todo-cache.json");
    let hermes = dir.join("hermes");
    fs::create_dir_all(hermes.join("cron")).unwrap();
    fs::write(
        hermes.join("cron/jobs.json"),
        r#"{
          "jobs": [
            {"id":"j1","name":"service-watch","enabled":true,"state":"scheduled","schedule":{"display":"every 5m"},"script":"watch.sh","deliver":"discord:secret-channel","repeat":{"completed":3,"times":10}},
            {"id":"j2","name":"old-watch","enabled":false,"state":"paused","schedule":{"display":"every 1m"},"script":"old.sh"}
          ]
        }"#,
    )
    .unwrap();
    let failing_t3 = dir.join("fail-t3");
    write_executable(&failing_t3, "#!/bin/sh\nexit 1\n");
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["todo", "--json", "--t3-bin", failing_t3.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success());
    let dash: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let jobs = dash["cronJobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0]["name"], "service-watch");
    assert_eq!(jobs[0]["enabled"], true);
    assert_eq!(jobs[0]["schedule"], "every 5m");
    assert_eq!(jobs[0]["completed"], 3);
    assert!(!out.stdout.windows(14).any(|w| w == b"secret-channel"));

    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["todo", "--t3-bin", failing_t3.to_str().unwrap()])
        .output()
        .unwrap();
    let human = String::from_utf8_lossy(&out.stdout);
    assert!(human.contains("自動化・監視 (Hermes cron): 有効 1 / 一時停止 1"));
    assert!(human.contains("service-watch (every 5m)"));
    assert!(!human.contains("secret-channel"));
}

#[test]
fn event_record_inbox_verify_dismiss_flow_and_todo_integration() {
    let dir = temp_dir("inbox-flow");
    let todo_file = dir.join("todo.json");
    let cache_file = dir.join("cache/todo-cache.json");
    let events_file = dir.join("events.jsonl");
    let t3_json = dir.join("threads.json");
    let t3 = fake_t3(&dir);
    fs::write(
        &t3_json,
        serde_json::json!([
            thread_json("t-other-review", "p1", "proj", "T3側の未settle", "completed", "m", false, false, &now_iso_ago(0))
        ])
        .to_string(),
    )
    .unwrap();

    // add a manual active task to ensure event still sorts first in 要確認
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["todo", "add", "手動進行中", "--status", "active", "--id", "manual-1"])
        .output()
        .unwrap();
    assert!(out.status.success());

    // record event
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args([
            "event",
            "record",
            "--thread",
            "th-1",
            "--title",
            "完了した案件",
            "--status",
            "completed",
            "--link",
            "https://example.test/threads/th-1",
            "--model",
            "gemini-web-local/gemini-carbon-task",
            "--project",
            "proj",
            "--summary",
            "watcher要約テキスト",
            "--events-file",
            events_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("自動通知・未検証"));
    assert!(events_file.exists());
    let raw: serde_json::Value =
        serde_json::from_str(fs::read_to_string(&events_file).unwrap().lines().next().unwrap())
            .unwrap();
    assert_eq!(raw["threadId"], "th-1");
    assert_eq!(raw["state"], "unprocessed");
    assert_eq!(raw["processed"], false);
    assert_eq!(raw["verified"], false);
    assert_eq!(raw["watcherSummary"], true);
    assert_eq!(raw["summary"], "watcher要約テキスト");
    assert!(raw["completedAt"].as_str().unwrap().ends_with("+00:00"));

    // inbox default lists unprocessed only and shows auto/unverified label
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["inbox", "list", "--json", "--events-file", events_file.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success());
    let inbox: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(inbox["count"], 1);
    assert_eq!(inbox["events"][0]["threadId"], "th-1");
    assert_eq!(inbox["events"][0]["state"], "unprocessed");
    assert_eq!(inbox["events"][0]["autoNotificationUnverified"], true);
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["inbox", "list", "--events-file", events_file.to_str().unwrap()])
        .output()
        .unwrap();
    let human = String::from_utf8_lossy(&out.stdout);
    assert!(human.contains("自動通知（未検証）"));
    assert!(human.contains("watcher要約テキスト"));

    // todo puts unprocessed inbox event first in review with unprocessed state
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args([
            "todo",
            "--json",
            "--t3-bin",
            t3.to_str().unwrap(),
            "--events-file",
            events_file.to_str().unwrap(),
        ])
        .env("FAKE_T3_JSON", &t3_json)
        .output()
        .unwrap();
    assert!(out.status.success());
    let dash: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let items = dash["items"].as_array().unwrap();
    let review_items: Vec<&serde_json::Value> =
        items.iter().filter(|i| i["group"] == "review").collect();
    assert_eq!(review_items[0]["id"], "th-1");
    assert_eq!(review_items[0]["source"], "inbox");
    assert_eq!(review_items[0]["group"], "review");
    assert_eq!(review_items[0]["groupLabel"], "要確認");
    assert_eq!(review_items[0]["inboxState"], "unprocessed");
    assert_eq!(review_items[0]["watcherSummary"], true);
    assert_eq!(review_items[0]["summary"], "watcher要約テキスト");
    assert_eq!(dash["inbox"]["unprocessed"], 1);
    assert_eq!(dash["inbox"]["verified"], 0);
    let manual = items.iter().find(|i| i["id"] == "manual-1").unwrap();
    assert_eq!(manual["group"], "running");

    // human todo shows unverified banner and threadId/link
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args([
            "todo",
            "--t3-bin",
            t3.to_str().unwrap(),
            "--events-file",
            events_file.to_str().unwrap(),
        ])
        .env("FAKE_T3_JSON", &t3_json)
        .output()
        .unwrap();
    let human = String::from_utf8_lossy(&out.stdout);
    assert!(human.contains("完了イベント受信箱: 未処理 1"));
    assert!(human.contains("自動通知（未検証）"));
    assert!(human.contains("watcher要約テキスト"));

    // verify removes it from unprocessed inbox and default todo
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["inbox", "verify", "th-1", "--events-file", events_file.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("検証済みにしました"));

    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["inbox", "list", "--json", "--events-file", events_file.to_str().unwrap()])
        .output()
        .unwrap();
    let inbox: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(inbox["count"], 0);
    assert_eq!(inbox["unprocessedCount"], 0);

    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args([
            "inbox",
            "list",
            "--all",
            "--json",
            "--events-file",
            events_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let inbox_all: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(inbox_all["count"], 1);
    assert_eq!(inbox_all["events"][0]["state"], "verified");
    assert_eq!(inbox_all["events"][0]["processed"], true);
    assert_eq!(inbox_all["events"][0]["verified"], true);
    assert_eq!(inbox_all["events"][0]["autoNotificationUnverified"], false);

    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args([
            "todo",
            "--json",
            "--t3-bin",
            t3.to_str().unwrap(),
            "--events-file",
            events_file.to_str().unwrap(),
        ])
        .env("FAKE_T3_JSON", &t3_json)
        .output()
        .unwrap();
    let dash: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!dash["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["id"] == "th-1"));
    assert_eq!(dash["inbox"]["unprocessed"], 0);
    assert_eq!(dash["inbox"]["verified"], 1);

    // --all distinguishes verified inbox item in done group
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args([
            "todo",
            "--json",
            "--all",
            "--t3-bin",
            t3.to_str().unwrap(),
            "--events-file",
            events_file.to_str().unwrap(),
        ])
        .env("FAKE_T3_JSON", &t3_json)
        .output()
        .unwrap();
    let dash_all: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let verified = dash_all["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == "th-1")
        .unwrap();
    assert_eq!(verified["group"], "done");
    assert_eq!(verified["inboxState"], "verified");

    // dismiss flow
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args([
            "event",
            "record",
            "--thread",
            "th-2",
            "--title",
            "重複通知",
            "--has-summary",
            "--events-file",
            events_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args([
            "inbox",
            "dismiss",
            "th-2",
            "--reason",
            "重複のため",
            "--events-file",
            events_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args([
            "inbox",
            "list",
            "--all",
            "--json",
            "--events-file",
            events_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let all: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let dismissed = all["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["threadId"] == "th-2")
        .unwrap();
    assert_eq!(dismissed["state"], "dismissed");
    assert_eq!(dismissed["processed"], true);
    assert_eq!(dismissed["verified"], false);
    assert_eq!(dismissed["dismissReason"], "重複のため");

    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["inbox", "verify", "missing-thread", "--events-file", events_file.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("not found"));
}

#[test]
fn thread_watch_records_completion_event_for_inbox() {
    let dir = temp_dir("watch-event");
    let todo_file = dir.join("todo.json");
    let cache_file = dir.join("cache/todo-cache.json");
    let events_file = dir.join("events.jsonl");
    let t3_json = dir.join("thread.json");
    let t3 = fake_t3(&dir);
    let state_dir = dir.join("state");
    fs::write(
        &t3_json,
        serde_json::json!({
            "thread": {
                "threadId": "watch-th-1",
                "title": "ウォッチャー検知案件",
                "status": "completed",
                "link": "https://example.test/threads/watch-th-1",
                "model": "opencode-go/deepseek-v4.1-flash",
                "projectId": "proj-watch",
                "pendingRequestCount": 0,
                "waitingForInput": false
            },
            "messages": [
                {"role": "assistant", "text": "最終応答テキスト"}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let run = || {
        base_cmd(&dir, &todo_file, &cache_file)
            .args([
                "thread-watch",
                "--thread-id",
                "watch-th-1",
                "--t3-bin",
                t3.to_str().unwrap(),
                "--state-dir",
                state_dir.to_str().unwrap(),
                "--no-summarize",
                "--events-file",
                events_file.to_str().unwrap(),
            ])
            .env("FAKE_T3_JSON", &t3_json)
            .env_remove("OPENCODE_GO_API_KEY")
            .env("HERMES_ENV_PATH", dir.join("missing.env"))
            .output()
            .unwrap()
    };
    let out = run();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.stdout.is_empty());

    let raw: serde_json::Value =
        serde_json::from_str(fs::read_to_string(&events_file).unwrap().lines().next().unwrap())
            .unwrap();
    assert!(raw["eventId"].as_str().unwrap().starts_with("evt_"));
    assert_eq!(raw["source"], "watcher");
    assert_eq!(raw["injected"], false);
    assert_eq!(raw["threadId"], "watch-th-1");
    assert_eq!(raw["title"], "ウォッチャー検知案件");
    assert_eq!(raw["status"], "completed");
    assert_eq!(raw["model"], "opencode-go/deepseek-v4.1-flash");
    assert_eq!(raw["projectId"], "proj-watch");
    assert_eq!(raw["link"], "https://example.test/threads/watch-th-1");
    assert_eq!(raw["watcherSummary"], false);
    assert_eq!(raw["summary"], "最終応答テキスト");
    assert_eq!(raw["state"], "unprocessed");

    // second invocation is suppressed by marker and does not duplicate the event
    let out2 = run();
    assert!(out2.status.success());
    assert!(out2.stdout.is_empty());
    assert_eq!(fs::read_to_string(&events_file).unwrap().lines().count(), 1);

    // visible in inbox
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["inbox", "list", "--json", "--events-file", events_file.to_str().unwrap()])
        .output()
        .unwrap();
    let inbox: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(inbox["count"], 1);
    assert_eq!(inbox["events"][0]["threadId"], "watch-th-1");
    assert_eq!(inbox["events"][0]["autoNotificationUnverified"], true);
}

#[test]
fn inbox_pending_mark_injected_dedupes_and_failed_retries() {
    let dir = temp_dir("pending-injected");
    let todo_file = dir.join("todo.json");
    let cache_file = dir.join("cache/todo-cache.json");
    let events_file = dir.join("events.jsonl");

    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args([
            "event",
            "record",
            "--thread",
            "wake-th-1",
            "--title",
            "Wake対象",
            "--status",
            "completed",
            "--link",
            "https://example.test/threads/wake-th-1",
            "--event-id",
            "evt-wake-1",
            "--source",
            "watcher",
            "--events-file",
            events_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let raw: serde_json::Value =
        serde_json::from_str(fs::read_to_string(&events_file).unwrap().lines().next().unwrap())
            .unwrap();
    assert_eq!(raw["eventId"], "evt-wake-1");
    assert_eq!(raw["source"], "watcher");
    assert_eq!(raw["injected"], false);
    assert_eq!(raw["injectionAttempts"], 0);

    // pending contains it
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["inbox", "pending", "--json", "--events-file", events_file.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success());
    let pending: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(pending["count"], 1);
    assert_eq!(pending["events"][0]["eventId"], "evt-wake-1");
    assert_eq!(pending["events"][0]["threadId"], "wake-th-1");

    // mark injected -> pending empty, but still unprocessed until Muse verifies
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args([
            "inbox",
            "mark-injected",
            "evt-wake-1",
            "--events-file",
            events_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("投入済みにしました"));
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["inbox", "pending", "--json", "--events-file", events_file.to_str().unwrap()])
        .output()
        .unwrap();
    let pending: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(pending["count"], 0);
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["inbox", "list", "--json", "--events-file", events_file.to_str().unwrap()])
        .output()
        .unwrap();
    let inbox: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(inbox["unprocessedCount"], 1);
    assert_eq!(inbox["events"][0]["injected"], true);
    assert_eq!(inbox["events"][0]["injectionAttempts"], 1);
    assert!(inbox["events"][0]["injectedAt"].as_str().unwrap().ends_with("+00:00"));

    // failed injection stays pending and records attempts/error
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args([
            "event",
            "record",
            "--thread",
            "wake-th-2",
            "--title",
            "Retry対象",
            "--event-id",
            "evt-wake-2",
            "--source",
            "watcher",
            "--events-file",
            events_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args([
            "inbox",
            "mark-injection-failed",
            "evt-wake-2",
            "--error",
            "inject_message returned False",
            "--events-file",
            events_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["inbox", "pending", "--json", "--events-file", events_file.to_str().unwrap()])
        .output()
        .unwrap();
    let pending: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(pending["count"], 1);
    assert_eq!(pending["events"][0]["eventId"], "evt-wake-2");
    assert_eq!(pending["events"][0]["injected"], false);
    assert_eq!(pending["events"][0]["injectionAttempts"], 1);
    assert_eq!(pending["events"][0]["lastInjectionError"], "inject_message returned False");

    // mark injected on missing event fails cleanly
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args([
            "inbox",
            "mark-injected",
            "evt-missing",
            "--events-file",
            events_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("not found"));

    // verify removes it from pending as well
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args([
            "inbox",
            "verify",
            "wake-th-2",
            "--events-file",
            events_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let out = base_cmd(&dir, &todo_file, &cache_file)
        .args(["inbox", "pending", "--json", "--events-file", events_file.to_str().unwrap()])
        .output()
        .unwrap();
    let pending: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(pending["count"], 0);
}
