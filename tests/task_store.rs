use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_muse-ops")
}

struct TestEnv {
    root: PathBuf,
    tasks_dir: PathBuf,
    todo_file: PathBuf,
    cache_file: PathBuf,
    events_file: PathBuf,
    missing_t3: PathBuf,
}

impl TestEnv {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "muse-ops-task-store-test-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        Self {
            tasks_dir: root.join("data/muse-ops/tasks"),
            todo_file: root.join("config/muse-ops/todo.json"),
            cache_file: root.join("data/muse-ops/todo-cache.json"),
            events_file: root.join("data/muse-ops/events.jsonl"),
            missing_t3: root.join("nonexistent-t3"),
            root,
        }
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::new(bin());
        cmd.env("HOME", &self.root)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("T3_DB_PATH", self.root.join("nonexistent.sqlite"))
            .env("HERMES_HOME", self.root.join("hermes"))
            .env("MUSE_OPS_TASKS_DIR", &self.tasks_dir)
            .env("MUSE_OPS_TODO_FILE", &self.todo_file)
            .env("MUSE_OPS_TODO_CACHE", &self.cache_file)
            .env("MUSE_OPS_EVENTS_FILE", &self.events_file)
            .env_remove("T3_BIN");
        cmd
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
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
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}+00:00",
        y,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

fn overwrite_task_timestamps(
    tasks_dir: &Path,
    id: &str,
    created_at: &str,
    updated_at: &str,
    last_activity_at: &str,
    inject_forged_stale: Option<bool>,
) {
    let p = tasks_dir.join(id).join("task.json");
    let mut val: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
    let obj = val.as_object_mut().unwrap();
    obj.insert("createdAt".into(), serde_json::Value::String(created_at.into()));
    obj.insert("updatedAt".into(), serde_json::Value::String(updated_at.into()));
    obj.insert(
        "lastActivityAt".into(),
        serde_json::Value::String(last_activity_at.into()),
    );
    if let Some(forged) = inject_forged_stale {
        obj.insert("stale".into(), serde_json::Value::Bool(forged));
    }
    fs::write(&p, serde_json::to_string_pretty(&val).unwrap()).unwrap();
}

#[test]
fn task_new_creates_required_layout_fields_and_permissions() {
    let env = TestEnv::new("layout");
    let out = env
        .cmd()
        .args([
            "task",
            "new",
            "Fuwarig Linux-only検証",
            "--id",
            "fuwarig-linux-1",
            "--project",
            "Fuwarig",
            "--status",
            "active",
            "--brief",
            "Linux環境のみで検証を実施する。",
            "--constraint",
            "Windows禁止",
            "--constraint",
            "Linux上のみ",
            "--acceptance",
            "cargo test 全パス",
            "--acceptance",
            "pushしない",
            "--thread",
            "th-fuwarig-1",
            "--link",
            "https://app.t3.codes/threads/fuwarig-1",
            "--stale-after-days",
            "14",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let tdir = env.tasks_dir.join("fuwarig-linux-1");
    let task_json = tdir.join("task.json");
    let brief_md = tdir.join("brief.md");
    let log_jsonl = tdir.join("log.jsonl");
    let artifacts_json = tdir.join("artifacts.json");

    assert!(tdir.is_dir());
    assert!(task_json.is_file());
    assert!(brief_md.is_file());
    assert!(log_jsonl.is_file());
    assert!(artifacts_json.is_file());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&env.tasks_dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&tdir).unwrap().permissions().mode() & 0o777, 0o700);
        for f in [&task_json, &brief_md, &log_jsonl, &artifacts_json] {
            assert_eq!(
                fs::metadata(f).unwrap().permissions().mode() & 0o777,
                0o600,
                "expected 0600 on {}",
                f.display()
            );
        }
    }

    let raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&task_json).unwrap()).unwrap();
    let obj = raw.as_object().unwrap();
    for key in [
        "schemaVersion",
        "id",
        "title",
        "project",
        "status",
        "createdAt",
        "updatedAt",
        "lastActivityAt",
        "closedAt",
        "archivedAt",
        "staleAfterDays",
        "threadIds",
        "constraints",
        "acceptance",
        "links",
    ] {
        assert!(obj.contains_key(key), "missing required key '{key}' in task.json");
    }
    assert!(!obj.contains_key("stale"), "stale must not be persisted in task.json");
    assert_eq!(raw["schemaVersion"], 1);
    assert_eq!(raw["id"], "fuwarig-linux-1");
    assert_eq!(raw["title"], "Fuwarig Linux-only検証");
    assert_eq!(raw["project"], "Fuwarig");
    assert_eq!(raw["status"], "active");
    assert!(raw["createdAt"].as_str().unwrap().ends_with("+00:00"));
    assert_eq!(raw["createdAt"], raw["updatedAt"]);
    assert_eq!(raw["createdAt"], raw["lastActivityAt"]);
    assert!(raw["closedAt"].is_null());
    assert!(raw["archivedAt"].is_null());
    assert_eq!(raw["staleAfterDays"], 14);
    assert_eq!(raw["threadIds"], serde_json::json!(["th-fuwarig-1"]));
    assert_eq!(raw["constraints"], serde_json::json!(["Windows禁止", "Linux上のみ"]));
    assert_eq!(raw["links"], serde_json::json!(["https://app.t3.codes/threads/fuwarig-1"]));
    assert_eq!(raw["acceptance"].as_array().unwrap().len(), 2);
    assert_eq!(raw["acceptance"][0]["id"], "ac-1");
    assert_eq!(raw["acceptance"][0]["text"], "cargo test 全パス");
    assert_eq!(raw["acceptance"][0]["status"], "pending");

    let brief = fs::read_to_string(&brief_md).unwrap();
    assert!(brief.contains("Fuwarig Linux-only検証"));
    assert!(brief.contains("Linux環境のみで検証を実施する。"));
    assert!(brief.contains("Windows禁止"));
    assert!(brief.contains("Linux上のみ"));
    assert!(brief.contains("cargo test 全パス"));

    let log_lines: Vec<serde_json::Value> = fs::read_to_string(&log_jsonl)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(log_lines.len(), 1);
    assert_eq!(log_lines[0]["kind"], "created");

    let artifacts: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&artifacts_json).unwrap()).unwrap();
    assert_eq!(artifacts, serde_json::json!([]));

    // Reject path traversal task IDs
    for bad_id in ["../escape", "nested/id", ".."] {
        let bad = env
            .cmd()
            .args(["task", "new", "bad", "--id", bad_id])
            .output()
            .unwrap();
        assert_eq!(bad.status.code(), Some(1));
    }
}

#[test]
fn created_at_is_immutable_and_updated_at_vs_last_activity_at_semantics_work() {
    let env = TestEnv::new("timestamps");
    let out = env
        .cmd()
        .args([
            "task",
            "new",
            "時刻不変テスト",
            "--id",
            "ts-1",
            "--project",
            "haribote-muse",
            "--acceptance",
            "証跡ファイル実在",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    let orig_created = "2026-12-01T00:00:00.000000+00:00";
    let t1 = "2026-12-05T00:00:00.000000+00:00";
    overwrite_task_timestamps(&env.tasks_dir, "ts-1", orig_created, t1, t1, None);

    // 1) Metadata-only update (--no-activity): updatedAt advances, lastActivityAt stays t1, createdAt stays orig_created
    let out = env
        .cmd()
        .args([
            "task",
            "update",
            "ts-1",
            "--stale-after-days",
            "21",
            "--add-constraint",
            "Windows禁止",
            "--no-activity",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(env.tasks_dir.join("ts-1/task.json")).unwrap())
            .unwrap();
    assert_eq!(raw["createdAt"], orig_created);
    assert_ne!(raw["updatedAt"], t1);
    assert_eq!(raw["lastActivityAt"], t1);
    assert_eq!(raw["staleAfterDays"], 21);
    assert!(fs::read_to_string(env.tasks_dir.join("ts-1/brief.md"))
        .unwrap()
        .contains("Windows禁止"));

    // 2) Note advances both updatedAt and lastActivityAt, createdAt remains immutable
    let t2 = "2026-12-06T00:00:00.000000+00:00";
    overwrite_task_timestamps(&env.tasks_dir, "ts-1", orig_created, t2, t2, None);
    let out = env
        .cmd()
        .args(["task", "note", "ts-1", "Linuxのみで再検証を開始"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(env.tasks_dir.join("ts-1/task.json")).unwrap())
            .unwrap();
    assert_eq!(raw["createdAt"], orig_created);
    assert_ne!(raw["updatedAt"], t2);
    assert_ne!(raw["lastActivityAt"], t2);
    assert_eq!(raw["note"], "Linuxのみで再検証を開始");

    // 3) Verify requires real file for verdict=pass, records sizeBytes + sha256, updates acceptance & timestamps
    let missing_verify = env
        .cmd()
        .args([
            "task",
            "verify",
            "ts-1",
            "--path",
            env.root.join("missing-evidence.txt").to_str().unwrap(),
            "--verdict",
            "pass",
        ])
        .output()
        .unwrap();
    assert_eq!(missing_verify.status.code(), Some(1));

    let evidence_file = env.root.join("evidence.txt");
    let payload = b"verified-on-linux-only\n";
    fs::write(&evidence_file, payload).unwrap();
    let expected_sha = hex::encode(Sha256::digest(payload));

    let t3 = "2026-12-07T00:00:00.000000+00:00";
    overwrite_task_timestamps(&env.tasks_dir, "ts-1", orig_created, t3, t3, None);
    let out = env
        .cmd()
        .args([
            "task",
            "verify",
            "ts-1",
            "--path",
            evidence_file.to_str().unwrap(),
            "--verdict",
            "pass",
            "--acceptance",
            "ac-1",
            "--note",
            "SHA256一致確認",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(env.tasks_dir.join("ts-1/task.json")).unwrap())
            .unwrap();
    assert_eq!(raw["createdAt"], orig_created);
    assert_ne!(raw["updatedAt"], t3);
    assert_ne!(raw["lastActivityAt"], t3);
    assert_eq!(raw["acceptance"][0]["status"], "pass");

    let artifacts: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(env.tasks_dir.join("ts-1/artifacts.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(artifacts.as_array().unwrap().len(), 1);
    assert_eq!(artifacts[0]["sizeBytes"], payload.len() as u64);
    assert_eq!(artifacts[0]["sha256"], expected_sha);
    assert_eq!(artifacts[0]["verdict"], "pass");
    assert_eq!(artifacts[0]["note"], "SHA256一致確認");

    // 4) Touch and Archive also preserve createdAt
    let t4 = "2026-12-08T00:00:00.000000+00:00";
    overwrite_task_timestamps(&env.tasks_dir, "ts-1", orig_created, t4, t4, None);
    let out = env
        .cmd()
        .args(["task", "touch", "ts-1", "--reason", "watcher ping"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let out = env
        .cmd()
        .args(["task", "archive", "ts-1"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(env.tasks_dir.join("ts-1/task.json")).unwrap())
            .unwrap();
    assert_eq!(raw["createdAt"], orig_created);
    assert_eq!(raw["status"], "archived");
    assert!(raw["archivedAt"].is_string());
    assert!(raw["closedAt"].is_string());
}

#[test]
fn stale_14d_and_archive_candidate_30d_boundaries_exclude_by_default_and_show_works() {
    let env = TestEnv::new("stale-boundaries");

    for (id, title, status) in [
        ("active-13d", "14日未満の現役タスク", "active"),
        ("active-14d", "14日経過のstaleタスク", "active"),
        ("done-20d", "完了後20日のタスク", "done"),
        ("done-30d", "完了後30日ちょうどのタスク", "done"),
        ("done-31d", "完了後31日のarchive候補タスク", "done"),
        ("archived-now", "明示アーカイブ済みタスク", "active"),
    ] {
        let out = env
            .cmd()
            .args(["task", "new", title, "--id", id, "--project", "Fuwarig", "--status", status])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    let out = env
        .cmd()
        .args(["task", "archive", "archived-now"])
        .output()
        .unwrap();
    assert!(out.status.success());

    let created = "2026-10-01T00:00:00+00:00";
    // active-13d: 14 days minus 5 minutes -> NOT stale
    let ts_13d = now_iso_ago(14 * 86_400 - 300);
    overwrite_task_timestamps(&env.tasks_dir, "active-13d", created, &ts_13d, &ts_13d, None);

    // active-14d: 14 days plus 10 seconds -> STALE (even with forged "stale": false in task.json!)
    let ts_14d = now_iso_ago(14 * 86_400 + 10);
    overwrite_task_timestamps(
        &env.tasks_dir,
        "active-14d",
        created,
        &ts_14d,
        &ts_14d,
        Some(false),
    );

    // done-20d: done 20 days ago -> NOT stale, NOT archive candidate -> visible!
    let ts_20d = now_iso_ago(20 * 86_400);
    overwrite_task_timestamps(&env.tasks_dir, "done-20d", created, &ts_20d, &ts_20d, None);

    // done-30d: 30 days minus 5 minutes -> <= 30 days -> NOT archive candidate -> visible!
    let ts_30d = now_iso_ago(30 * 86_400 - 300);
    overwrite_task_timestamps(&env.tasks_dir, "done-30d", created, &ts_30d, &ts_30d, None);

    // done-31d: > 30 days -> archive candidate -> excluded by default!
    let ts_31d = now_iso_ago(30 * 86_400 + 60);
    overwrite_task_timestamps(&env.tasks_dir, "done-31d", created, &ts_31d, &ts_31d, None);

    // 1) Default `task list --json` excludes stale, archived, and done > 30d
    let out = env.cmd().args(["task", "list", "--json"]).output().unwrap();
    assert!(out.status.success());
    let list: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let ids: Vec<&str> = list["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["active-13d", "done-20d", "done-30d"]);

    // 2) `task list --all --json` and human output include all 6 with accurate labels
    let out = env
        .cmd()
        .args(["task", "list", "--all", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let all_list: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let tasks = all_list["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 6);
    let find = |id: &str| tasks.iter().find(|t| t["id"] == id).unwrap();
    assert_eq!(find("active-14d")["stale"], true);
    assert_eq!(find("active-14d")["defaultVisible"], false);
    assert_eq!(find("done-31d")["archiveCandidate"], true);
    assert_eq!(find("done-31d")["defaultVisible"], false);
    assert_eq!(find("archived-now")["archived"], true);
    assert_eq!(find("archived-now")["defaultVisible"], false);

    let out = env.cmd().args(["task", "list", "--all"]).output().unwrap();
    assert!(out.status.success());
    let human_all = String::from_utf8_lossy(&out.stdout);
    assert!(human_all.contains("STALE(>=14日)"));
    assert!(human_all.contains("ARCHIVE候補(>30日)"));
    assert!(human_all.contains("ARCHIVED"));

    // 3) Explicit `task show <id>` ALWAYS displays stale, archive-candidate, and archived tasks
    for hidden_id in ["active-14d", "done-31d", "archived-now"] {
        let out = env
            .cmd()
            .args(["task", "show", hidden_id, "--json"])
            .output()
            .unwrap();
        assert!(out.status.success(), "show failed for {hidden_id}");
        let shown: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(shown["id"], hidden_id);
        assert_eq!(shown["defaultVisible"], false);
        assert!(shown["fileMtimeEpoch"].is_number());
    }

    // 4) Default `muse-ops todo` also reads task store and excludes stale / archived / done > 30d
    let out = env
        .cmd()
        .args(["todo", "--json", "--t3-bin", env.missing_t3.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success());
    let dash: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let mut todo_ids: Vec<&str> = dash["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    todo_ids.sort();
    assert_eq!(todo_ids, vec!["active-13d", "done-20d", "done-30d"]);

    // 5) `muse-ops todo --all` includes them with STALE / ARCHIVE候補 / ARCHIVED labels
    let out = env
        .cmd()
        .args([
            "todo",
            "--all",
            "--t3-bin",
            env.missing_t3.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let todo_human = String::from_utf8_lossy(&out.stdout);
    assert!(todo_human.contains("14日経過のstaleタスク"));
    assert!(todo_human.contains("STALE(>=14日)"));
    assert!(todo_human.contains("完了後31日のarchive候補タスク"));
    assert!(todo_human.contains("ARCHIVE候補(>30日)"));
    assert!(todo_human.contains("明示アーカイブ済みタスク"));
    assert!(todo_human.contains("ARCHIVED"));

    // 6) `--stale-after-days` override tightens threshold dynamically without mutating files
    let out = env
        .cmd()
        .args(["task", "list", "--stale-after-days", "7", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let tighter: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let tighter_ids: Vec<&str> = tighter["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert!(!tighter_ids.contains(&"active-13d"));
}

#[test]
fn legacy_todo_migration_creates_backup_preserves_all_fields_and_is_idempotent() {
    let env = TestEnv::new("migration");
    fs::create_dir_all(env.todo_file.parent().unwrap()).unwrap();

    let fresh_ts = now_iso_ago(3_600);
    let old_stale_ts = now_iso_ago(20 * 86_400);
    let legacy_json = serde_json::json!({
        "tasks": [
            {
                "id": "legacy-linux-1",
                "title": "Fuwarig Linux-only検証の再実施（Windows禁止）",
                "project": "Fuwarig",
                "status": "waiting",
                "owner": "muse",
                "note": "再検証はLinux上のみ。外部Windows SSH/Editorは禁止。",
                "link": "https://app.t3.codes/threads/legacy-1",
                "updatedAt": fresh_ts
            },
            {
                "id": "legacy-old-2",
                "title": "放置された旧プロジェクト",
                "project": "old-proj",
                "status": "backlog",
                "owner": "",
                "note": "20日前から更新停止",
                "link": "",
                "updatedAt": old_stale_ts
            }
        ]
    });
    let original_bytes = serde_json::to_string_pretty(&legacy_json).unwrap();
    fs::write(&env.todo_file, &original_bytes).unwrap();

    let out = env
        .cmd()
        .args(["task", "migrate", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        report["migrated"],
        serde_json::json!(["legacy-linux-1", "legacy-old-2"])
    );
    assert_eq!(report["skipped"], serde_json::json!([]));

    let backup_path = PathBuf::from(report["backupPath"].as_str().unwrap());
    assert!(backup_path.is_file(), "backup file must exist");
    assert_eq!(fs::read_to_string(&backup_path).unwrap(), original_bytes);

    let migrated_1: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(env.tasks_dir.join("legacy-linux-1/task.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(migrated_1["id"], "legacy-linux-1");
    assert_eq!(
        migrated_1["title"],
        "Fuwarig Linux-only検証の再実施（Windows禁止）"
    );
    assert_eq!(migrated_1["project"], "Fuwarig");
    assert_eq!(migrated_1["status"], "waiting");
    assert_eq!(migrated_1["owner"], "muse");
    assert_eq!(
        migrated_1["note"],
        "再検証はLinux上のみ。外部Windows SSH/Editorは禁止。"
    );
    assert_eq!(
        migrated_1["links"],
        serde_json::json!(["https://app.t3.codes/threads/legacy-1"])
    );
    assert_eq!(migrated_1["updatedAt"], fresh_ts);
    assert_eq!(migrated_1["createdAt"], fresh_ts);

    let brief_1 = fs::read_to_string(env.tasks_dir.join("legacy-linux-1/brief.md")).unwrap();
    assert!(brief_1.contains("外部Windows SSH/Editorは禁止"));

    // Second migration is a no-op and creates no duplicate backup
    let out2 = env
        .cmd()
        .args(["task", "migrate", "--json"])
        .output()
        .unwrap();
    assert!(out2.status.success());
    let report2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(report2["migrated"], serde_json::json!([]));
    assert_eq!(
        report2["skipped"],
        serde_json::json!(["legacy-linux-1", "legacy-old-2"])
    );
    assert!(report2["backupPath"].is_null());

    // After migration, `muse-ops todo` shows fresh task and hides 20-day stale legacy task by default
    let out_todo = env
        .cmd()
        .args(["todo", "--json", "--t3-bin", env.missing_t3.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out_todo.status.success());
    let dash: serde_json::Value = serde_json::from_slice(&out_todo.stdout).unwrap();
    let ids: Vec<&str> = dash["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["legacy-linux-1"]);
}

#[test]
fn inbox_verify_and_dismiss_update_linked_task_log_and_artifacts() {
    let env = TestEnv::new("inbox-link");

    let out = env
        .cmd()
        .args([
            "task",
            "new",
            "Fuwarig 再監査",
            "--id",
            "audit-task",
            "--project",
            "Fuwarig",
            "--status",
            "active",
            "--thread",
            "th-pass-1",
            "--thread",
            "th-fail-2",
            "--constraint",
            "Windows禁止",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    let orig_created = "2026-12-10T00:00:00+00:00";
    let old_ts = "2026-12-11T00:00:00+00:00";
    overwrite_task_timestamps(&env.tasks_dir, "audit-task", orig_created, old_ts, old_ts, None);

    // 1) Recording an event for th-pass-1 logs event_recorded and updates timestamps
    let out = env
        .cmd()
        .args([
            "event",
            "record",
            "--thread",
            "th-pass-1",
            "--title",
            "DeepSeek監査スレッド",
            "--status",
            "completed",
            "--link",
            "https://app.t3.codes/threads/th-pass-1",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    let report_file = env.root.join("AUDIT_REPORT.md");
    let report_bytes = b"# Audit Report\nall real files verified\n";
    fs::write(&report_file, report_bytes).unwrap();
    let expected_sha = hex::encode(Sha256::digest(report_bytes));

    // 2) `inbox verify` appends pass artifact (with real sha256/sizeBytes) and log entry
    let out = env
        .cmd()
        .args([
            "inbox",
            "verify",
            "th-pass-1",
            "--artifact",
            report_file.to_str().unwrap(),
            "--note",
            "実ファイル監査OK",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let verify_json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(verify_json["updatedTasks"], serde_json::json!(["audit-task"]));

    // 3) `inbox dismiss` on th-fail-2 appends fail artifact and log entry with dismiss reason
    let out = env
        .cmd()
        .args([
            "event",
            "record",
            "--thread",
            "th-fail-2",
            "--title",
            "虚偽完了スレッド",
            "--status",
            "completed",
            "--link",
            "https://app.t3.codes/threads/th-fail-2",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    let out = env
        .cmd()
        .args([
            "inbox",
            "dismiss",
            "th-fail-2",
            "--reason",
            "成果物不在のため虚偽完了却下",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let dismiss_json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(dismiss_json["updatedTasks"], serde_json::json!(["audit-task"]));

    // Verify task.json, artifacts.json, and log.jsonl
    let task_raw: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(env.tasks_dir.join("audit-task/task.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(task_raw["createdAt"], orig_created);
    assert_ne!(task_raw["updatedAt"], old_ts);
    assert_ne!(task_raw["lastActivityAt"], old_ts);

    let artifacts: Vec<serde_json::Value> = serde_json::from_str(
        &fs::read_to_string(env.tasks_dir.join("audit-task/artifacts.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(artifacts.len(), 2);
    assert_eq!(artifacts[0]["verdict"], "pass");
    assert_eq!(artifacts[0]["sizeBytes"], report_bytes.len() as u64);
    assert_eq!(artifacts[0]["sha256"], expected_sha);
    assert!(artifacts[0]["note"].as_str().unwrap().contains("実ファイル監査OK"));

    assert_eq!(artifacts[1]["verdict"], "fail");
    assert!(artifacts[1]["note"]
        .as_str()
        .unwrap()
        .contains("成果物不在のため虚偽完了却下"));

    let logs: Vec<serde_json::Value> = fs::read_to_string(env.tasks_dir.join("audit-task/log.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let kinds: Vec<&str> = logs.iter().map(|l| l["kind"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        vec![
            "created",
            "event_recorded",
            "inbox_verified",
            "event_recorded",
            "inbox_dismissed"
        ]
    );
    assert_eq!(logs[2]["threadId"], "th-pass-1");
    assert_eq!(logs[4]["threadId"], "th-fail-2");

    // 4) Unlinked threads still verify/dismiss normally without failing
    let out = env
        .cmd()
        .args([
            "event",
            "record",
            "--thread",
            "th-unlinked",
            "--title",
            "未紐付けスレッド",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let out = env
        .cmd()
        .args(["inbox", "verify", "th-unlinked", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let unlinked_json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(unlinked_json["updatedTasks"], serde_json::json!([]));
}

#[test]
fn todo_first_run_auto_migration_and_task_only_done_reopen_and_thread_watch_hook() {
    let env = TestEnv::new("auto-mig-watch");
    fs::create_dir_all(env.todo_file.parent().unwrap()).unwrap();
    let now_ts = now_iso_ago(60);
    fs::write(
        &env.todo_file,
        serde_json::json!({
            "tasks": [
                {
                    "id": "first-run-1",
                    "title": "初回自動移行タスク",
                    "project": "haribote-muse",
                    "status": "active",
                    "owner": "muse",
                    "note": "初回todo実行で自動移行される",
                    "link": "",
                    "updatedAt": now_ts
                }
            ]
        })
        .to_string(),
    )
    .unwrap();

    // Running `muse-ops todo` without prior `task migrate` auto-migrates and backs up todo.json
    let out = env
        .cmd()
        .args(["todo", "--json", "--t3-bin", env.missing_t3.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(env.tasks_dir.join("first-run-1/task.json").is_file());
    let backups: Vec<_> = fs::read_dir(env.todo_file.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("todo.json.bak-")
        })
        .collect();
    assert_eq!(backups.len(), 1);

    // Task created via `task new` (not in todo.json) can still be transitioned by `todo done` / `todo reopen`
    let out = env
        .cmd()
        .args([
            "task",
            "new",
            "taskストア専用案件",
            "--id",
            "pure-task-1",
            "--thread",
            "watch-linked-th",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let out = env.cmd().args(["todo", "done", "pure-task-1"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let out = env
        .cmd()
        .args(["todo", "reopen", "pure-task-1"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    // `thread-watch` completion also logs event_recorded into linked task
    let fake_t3 = env.root.join("fake-t3");
    let t3_json = env.root.join("watch-thread.json");
    fs::write(&fake_t3, "#!/bin/sh\ncat \"$FAKE_T3_JSON\"\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake_t3, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(
        &t3_json,
        serde_json::json!({
            "thread": {
                "threadId": "watch-linked-th",
                "title": "watcher連動完了",
                "status": "completed",
                "link": "https://example.test/threads/watch-linked-th",
                "pendingRequestCount": 0,
                "waitingForInput": false
            },
            "messages": [{"role": "assistant", "text": "完了しました"}]
        })
        .to_string(),
    )
    .unwrap();
    let out = env
        .cmd()
        .args([
            "thread-watch",
            "--thread-id",
            "watch-linked-th",
            "--t3-bin",
            fake_t3.to_str().unwrap(),
            "--state-dir",
            env.root.join("state").to_str().unwrap(),
            "--no-summarize",
        ])
        .env("FAKE_T3_JSON", &t3_json)
        .output()
        .unwrap();
    assert!(out.status.success());
    let logs: Vec<serde_json::Value> =
        fs::read_to_string(env.tasks_dir.join("pure-task-1/log.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
    assert!(logs.iter().any(|l| l["kind"] == "event_recorded" && l["threadId"] == "watch-linked-th"));
}

fn init_t3_v2_fixture_db(db_path: &Path) -> rusqlite::Connection {
    if let Some(parent) = db_path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let conn = rusqlite::Connection::open(db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE projection_projects (
            project_id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            workspace_root TEXT NOT NULL,
            created_at TEXT NOT NULL,
            deleted_at TEXT
        );
        CREATE TABLE task_folders (
            root TEXT PRIMARY KEY,
            project_id TEXT NOT NULL,
            project_path TEXT NOT NULL,
            repositories_json TEXT NOT NULL
        );
        CREATE TABLE orchestration_v2_projection_threads (
            thread_id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL,
            title TEXT NOT NULL,
            default_provider TEXT NOT NULL DEFAULT 'antigravity',
            runtime_mode TEXT NOT NULL DEFAULT 'full-access',
            interaction_mode TEXT NOT NULL DEFAULT 'default',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            archived_at TEXT,
            deleted_at TEXT,
            payload_json TEXT NOT NULL
        );
        CREATE TABLE orchestration_v2_projection_runs (
            run_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            ordinal INTEGER NOT NULL,
            provider TEXT NOT NULL DEFAULT 'antigravity',
            status TEXT NOT NULL,
            requested_at TEXT NOT NULL,
            completed_at TEXT,
            payload_json TEXT NOT NULL
        );
        CREATE TABLE orchestration_v2_projection_messages (
            message_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            role TEXT NOT NULL,
            streaming INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            payload_json TEXT NOT NULL
        );
        CREATE TABLE orchestration_v2_projection_subagents (
            subagent_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            child_thread_id TEXT,
            origin TEXT NOT NULL DEFAULT 'app_owned',
            status TEXT NOT NULL DEFAULT 'completed',
            updated_at TEXT NOT NULL,
            payload_json TEXT NOT NULL
        );
        CREATE TABLE orchestration_v2_projection_runtime_requests (
            runtime_request_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            status TEXT NOT NULL,
            created_at TEXT NOT NULL,
            resolved_at TEXT,
            payload_json TEXT NOT NULL
        );",
    )
    .unwrap();
    conn
}

#[allow(clippy::too_many_arguments)]
fn insert_v2_thread(
    conn: &rusqlite::Connection,
    thread_id: &str,
    project_id: &str,
    title: &str,
    model: &str,
    worktree_path: Option<&str>,
    parent_thread_id: Option<&str>,
    created_at: &str,
    updated_at: &str,
    settled: bool,
    archived_at: Option<&str>,
    deleted_at: Option<&str>,
) {
    let lineage = match parent_thread_id {
        Some(p) => serde_json::json!({
            "parentThreadId": p,
            "relationshipToParent": "subagent",
            "rootThreadId": p,
        }),
        None => serde_json::json!({
            "parentThreadId": null,
            "relationshipToParent": null,
            "rootThreadId": thread_id,
        }),
    };
    let payload = serde_json::json!({
        "id": thread_id,
        "projectId": project_id,
        "title": title,
        "modelSelection": {"model": model},
        "worktreePath": worktree_path,
        "lineage": lineage,
        "createdAt": created_at,
        "updatedAt": updated_at,
        "archivedAt": archived_at,
        "settledOverride": if settled { serde_json::Value::String("settled".into()) } else { serde_json::Value::Null },
        "settledAt": if settled { serde_json::Value::String(updated_at.into()) } else { serde_json::Value::Null },
        "deletedAt": deleted_at,
    });
    conn.execute(
        "INSERT INTO orchestration_v2_projection_threads
         (thread_id, project_id, title, created_at, updated_at, archived_at, deleted_at, payload_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        rusqlite::params![
            thread_id,
            project_id,
            title,
            created_at,
            updated_at,
            archived_at,
            deleted_at,
            payload.to_string(),
        ],
    )
    .unwrap();
}

fn insert_v2_run(
    conn: &rusqlite::Connection,
    run_id: &str,
    thread_id: &str,
    ordinal: i64,
    status: &str,
    requested_at: &str,
    completed_at: Option<&str>,
) {
    let payload = serde_json::json!({
        "id": run_id,
        "threadId": thread_id,
        "ordinal": ordinal,
    });
    conn.execute(
        "INSERT INTO orchestration_v2_projection_runs
         (run_id, thread_id, ordinal, status, requested_at, completed_at, payload_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            run_id,
            thread_id,
            ordinal,
            status,
            requested_at,
            completed_at,
            payload.to_string(),
        ],
    )
    .unwrap();
}

fn insert_v2_message(
    conn: &rusqlite::Connection,
    msg_id: &str,
    thread_id: &str,
    role: &str,
    created_at: &str,
    text: &str,
) {
    let payload = serde_json::json!({
        "id": msg_id,
        "threadId": thread_id,
        "role": role,
        "text": text,
    });
    conn.execute(
        "INSERT INTO orchestration_v2_projection_messages
         (message_id, thread_id, role, created_at, updated_at, payload_json)
         VALUES (?1, ?2, ?3, ?4, ?4, ?5)",
        rusqlite::params![msg_id, thread_id, role, created_at, payload.to_string()],
    )
    .unwrap();
}

fn expected_t3_task_id(thread_id: &str) -> String {
    let raw = thread_id.trim();
    let digest = Sha256::digest(raw.as_bytes());
    let hash12 = hex::encode(&digest[..6]);
    let stripped = raw
        .strip_prefix("mcp:launch:")
        .or_else(|| raw.strip_prefix("mcp:"))
        .unwrap_or(raw);
    let hint: String = stripped
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if hint.is_empty() {
        format!("t3-{hash12}")
    } else {
        format!("t3-{hint}-{hash12}")
    }
}

#[test]
fn t3_main_agent_sync_creates_files_maps_statuses_extracts_brief_and_excludes_subagents() {
    let env = TestEnv::new("t3-sync-basic");
    let t3_dir = env.root.join("t3data");
    fs::create_dir_all(&t3_dir).unwrap();
    fs::write(t3_dir.join("environment-id"), "env-fixture-001\n").unwrap();
    let db_path = t3_dir.join("statev2.sqlite");
    let conn = init_t3_v2_fixture_db(&db_path);

    conn.execute(
        "INSERT INTO projection_projects VALUES ('pid-multi', 'project', '/home/test/project', '2026-12-01T00:00:00Z', NULL)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_projects VALUES ('pid-live2d', 'live2d2', '/home/test/live2d2', '2026-12-01T00:00:00Z', NULL)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO task_folders VALUES ('/wt/fuwarig-1', 'pid-multi', '/wt/fuwarig-1', '[{\"name\":\"fuwarig\",\"repositoryPath\":\"/home/test/project/fuwarig\"}]')",
        [],
    )
    .unwrap();

    let t_created = now_iso_ago(3_600);
    let t_updated = now_iso_ago(120);

    // 1) Running main-agent thread (with structured constraints + acceptance)
    let tid_run = "mcp:launch:4cb7aa64f80b3126aa2b2b10";
    insert_v2_thread(
        &conn,
        tid_run,
        "pid-multi",
        "Fuwarig Linux-only検証 再実施",
        "opencode-go/deepseek-v4.1-flash",
        Some("/wt/fuwarig-1"),
        None,
        &t_created,
        &t_updated,
        false,
        None,
        None,
    );
    insert_v2_run(&conn, "r-run-1", tid_run, 1, "running", &t_created, None);
    insert_v2_message(
        &conn,
        "m-run-1",
        tid_run,
        "user",
        &t_created,
        "Linuxホスト上のみで検証せよ。\n\n## 絶対禁止\n- Windows常用PCへのSSH禁止\n- Windows版Cubism起動禁止\n\n## 受入条件\n- [ ] cargo test 全パス\n- [ ] Linux上のみで完結",
    );

    // 2) Waiting main-agent thread (unresolved runtime_request approval)
    let tid_wait = "mcp:launch:aa11bb22cc33dd44";
    insert_v2_thread(
        &conn,
        tid_wait,
        "pid-live2d",
        "承認待ちメインスレッド",
        "gemini-4-carbon",
        None,
        None,
        &t_created,
        &t_updated,
        false,
        None,
        None,
    );
    insert_v2_run(&conn, "r-wait-1", tid_wait, 1, "running", &t_created, None);
    conn.execute(
        "INSERT INTO orchestration_v2_projection_runtime_requests
         VALUES ('req-1', ?1, 'command', 'pending', ?2, NULL, '{}')",
        rusqlite::params![tid_wait, &t_updated],
    )
    .unwrap();
    insert_v2_message(&conn, "m-wait-1", tid_wait, "user", &t_created, "デプロイ前の確認依頼");

    // 3) Failed main-agent thread -> blocked (unstructured brief -> empty constraints/acceptance)
    let tid_fail = "mcp:launch:ff00112233445566";
    insert_v2_thread(
        &conn,
        tid_fail,
        "pid-live2d",
        "失敗したスレッド",
        "gpt-6.3-astra",
        None,
        None,
        &t_created,
        &t_updated,
        false,
        None,
        None,
    );
    insert_v2_run(
        &conn,
        "r-fail-1",
        tid_fail,
        1,
        "failed",
        &t_created,
        Some(&t_updated),
    );
    insert_v2_message(
        &conn,
        "m-fail-1",
        tid_fail,
        "user",
        &t_created,
        "構造化見出しのない短い質問プロンプトです。",
    );

    // 4) Completed unsettled main-agent thread with NO user message -> done, brief says 取得不能
    let tid_done_nomsg = "mcp:launch:cc99887766554433";
    insert_v2_thread(
        &conn,
        tid_done_nomsg,
        "pid-live2d",
        "メッセージ欠損完了スレッド",
        "gemini-4-carbon",
        None,
        None,
        &t_created,
        &t_updated,
        false,
        None,
        None,
    );
    insert_v2_run(
        &conn,
        "r-done-1",
        tid_done_nomsg,
        1,
        "completed",
        &t_created,
        Some(&t_updated),
    );

    // 5) Settled main-agent thread -> archived
    let tid_settled = "mcp:launch:746a866d3a09c1b8";
    insert_v2_thread(
        &conn,
        tid_settled,
        "pid-live2d",
        "settle済み過去スレッド",
        "gemini-4-carbon",
        None,
        None,
        &t_created,
        &t_updated,
        true,
        None,
        None,
    );
    insert_v2_run(
        &conn,
        "r-set-1",
        tid_settled,
        1,
        "completed",
        &t_created,
        Some(&t_updated),
    );
    insert_v2_message(&conn, "m-set-1", tid_settled, "user", &t_created, "完了してsettle済み");

    // 6) Subagents (must be excluded!) + Deleted thread (must be excluded!)
    insert_v2_thread(
        &conn,
        "thread:delegated-task:sub-1",
        "pid-multi",
        "Subagent 1",
        "gemini-4-neon",
        None,
        Some(tid_run),
        &t_created,
        &t_updated,
        false,
        None,
        None,
    );
    insert_v2_thread(
        &conn,
        "custom-child-id-2",
        "pid-multi",
        "Subagent 2 via subagents table",
        "gemini-4-neon",
        None,
        None,
        &t_created,
        &t_updated,
        false,
        None,
        None,
    );
    conn.execute(
        "INSERT INTO orchestration_v2_projection_subagents
         VALUES ('sub-row-2', ?1, 'custom-child-id-2', 'app_owned', 'running', ?2, '{}')",
        rusqlite::params![tid_run, &t_updated],
    )
    .unwrap();
    insert_v2_thread(
        &conn,
        "deleted-top-1",
        "pid-live2d",
        "Deleted thread",
        "gemini-4-carbon",
        None,
        None,
        &t_created,
        &t_updated,
        false,
        None,
        Some(&t_updated),
    );
    drop(conn);

    let out = env
        .cmd()
        .args(["task", "sync", "--t3-db", db_path.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["scannedTopLevel"], 5);
    assert_eq!(report["skippedSubagents"], 2);
    assert_eq!(report["skippedDeleted"], 1);
    assert_eq!(report["created"].as_array().unwrap().len(), 5);
    assert_eq!(report["updated"], serde_json::json!([]));

    // Subagent and deleted thread directories do not exist
    assert!(!env
        .tasks_dir
        .join(expected_t3_task_id("thread:delegated-task:sub-1"))
        .exists());
    assert!(!env
        .tasks_dir
        .join(expected_t3_task_id("custom-child-id-2"))
        .exists());
    assert!(!env
        .tasks_dir
        .join(expected_t3_task_id("deleted-top-1"))
        .exists());

    // Check running Fuwarig main-agent task files
    let run_id = expected_t3_task_id(tid_run);
    let run_dir = env.tasks_dir.join(&run_id);
    assert!(run_dir.join("task.json").is_file());
    assert!(run_dir.join("brief.md").is_file());
    assert!(run_dir.join("log.jsonl").is_file());
    assert!(run_dir.join("artifacts.json").is_file());

    let run_task: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(run_dir.join("task.json")).unwrap()).unwrap();
    assert_eq!(run_task["source"], "t3");
    assert_eq!(run_task["project"], "fuwarig");
    assert_eq!(run_task["status"], "active");
    assert_eq!(run_task["createdAt"], t_created);
    assert_eq!(run_task["updatedAt"], t_updated);
    assert_eq!(run_task["lastActivityAt"], t_updated);
    assert_eq!(run_task["threadIds"], serde_json::json!([tid_run]));
    assert_eq!(
        run_task["constraints"],
        serde_json::json!(["Windows常用PCへのSSH禁止", "Windows版Cubism起動禁止"])
    );
    assert_eq!(run_task["acceptance"].as_array().unwrap().len(), 2);
    assert_eq!(run_task["acceptance"][0]["text"], "cargo test 全パス");
    assert_eq!(run_task["acceptance"][0]["status"], "pending");
    assert!(run_task["links"][0]
        .as_str()
        .unwrap()
        .contains("env-fixture-001/mcp%3Alaunch%3A4cb7aa64f80b3126aa2b2b10"));

    let run_brief = fs::read_to_string(run_dir.join("brief.md")).unwrap();
    assert!(run_brief.contains("Linuxホスト上のみで検証せよ。"));
    assert!(run_brief.contains("Windows常用PCへのSSH禁止"));

    // Check status mappings across waiting / failed->blocked / completed->done / settled->archived
    let read_status = |tid: &str| -> String {
        let p = env.tasks_dir.join(expected_t3_task_id(tid)).join("task.json");
        let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap();
        v["status"].as_str().unwrap().to_string()
    };
    assert_eq!(read_status(tid_wait), "waiting");
    assert_eq!(read_status(tid_fail), "blocked");
    assert_eq!(read_status(tid_done_nomsg), "done");
    assert_eq!(read_status(tid_settled), "archived");

    // Unstructured brief has empty constraints/acceptance and honest (未抽出)
    let fail_id = expected_t3_task_id(tid_fail);
    let fail_task: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(env.tasks_dir.join(&fail_id).join("task.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(fail_task["constraints"], serde_json::json!([]));
    assert_eq!(fail_task["acceptance"], serde_json::json!([]));
    let fail_brief = fs::read_to_string(env.tasks_dir.join(&fail_id).join("brief.md")).unwrap();
    assert!(fail_brief.contains("構造化見出しのない短い質問プロンプトです。"));
    assert!(fail_brief.contains("(未抽出)"));

    // Missing first user message explicitly records 取得不能 and does NOT fabricate
    let nomsg_id = expected_t3_task_id(tid_done_nomsg);
    let nomsg_brief = fs::read_to_string(env.tasks_dir.join(&nomsg_id).join("brief.md")).unwrap();
    assert!(nomsg_brief.contains("取得不能"));
}

#[test]
fn t3_sync_is_idempotent_preserves_created_at_and_updates_activity_and_late_brief() {
    let env = TestEnv::new("t3-sync-idempotent");
    let db_path = env.root.join("statev2.sqlite");
    let conn = init_t3_v2_fixture_db(&db_path);
    conn.execute(
        "INSERT INTO projection_projects VALUES ('p1', 'haribote-muse', '/tmp/hm', '2026-12-01T00:00:00Z', NULL)",
        [],
    )
    .unwrap();

    let orig_created = "2026-12-20T01:00:00.000Z";
    let t1 = "2026-12-25T02:00:00.000Z";
    let tid1 = "mcp:launch:1111222233334444";
    let tid_late_brief = "mcp:launch:9999888877776666";

    insert_v2_thread(
        &conn,
        tid1,
        "p1",
        "初期タイトル",
        "gemini-4-carbon",
        None,
        None,
        orig_created,
        t1,
        false,
        None,
        None,
    );
    insert_v2_run(&conn, "r1", tid1, 1, "running", orig_created, None);
    insert_v2_message(
        &conn,
        "m1",
        tid1,
        "user",
        orig_created,
        "依頼本文\n\n## 受入条件\n- [ ] テスト通過",
    );

    insert_v2_thread(
        &conn,
        tid_late_brief,
        "p1",
        "遅延メッセージスレッド",
        "gemini-4-carbon",
        None,
        None,
        orig_created,
        t1,
        false,
        None,
        None,
    );
    drop(conn);

    // 1) Initial sync
    let out1 = env
        .cmd()
        .args(["task", "sync", "--t3-db", db_path.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(out1.status.success());
    let rep1: serde_json::Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(rep1["created"].as_array().unwrap().len(), 2);

    let id1 = expected_t3_task_id(tid1);
    let id_late = expected_t3_task_id(tid_late_brief);

    // 2) Immediate re-sync is a strict no-op (unchanged=2, no duplicate log lines)
    let out2 = env
        .cmd()
        .args(["task", "sync", "--t3-db", db_path.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(out2.status.success());
    let rep2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(rep2["created"], serde_json::json!([]));
    assert_eq!(rep2["updated"], serde_json::json!([]));
    assert_eq!(rep2["unchanged"].as_array().unwrap().len(), 2);
    assert_eq!(
        fs::read_to_string(env.tasks_dir.join(&id1).join("log.jsonl"))
            .unwrap()
            .lines()
            .count(),
        1
    );

    // Mark ac-1 as pass locally via `task verify` and ensure subsequent T3 sync preserves it!
    let ev_file = env.root.join("proof.txt");
    fs::write(&ev_file, b"ok\n").unwrap();
    let v_out = env
        .cmd()
        .args([
            "task",
            "verify",
            &id1,
            "--path",
            ev_file.to_str().unwrap(),
            "--verdict",
            "pass",
            "--acceptance",
            "ac-1",
        ])
        .output()
        .unwrap();
    assert!(v_out.status.success());

    // 3) Advance T3 DB: attempt to forge created_at in DB, advance updated_at to future t2,
    //    complete run on tid1, and commit delayed first user message on tid_late_brief
    let future_t2 = "2027-01-02T00:00:00.000Z";
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "UPDATE orchestration_v2_projection_threads
         SET created_at = '2099-01-01T00:00:00Z', updated_at = ?2, title = 'リネーム後タイトル'
         WHERE thread_id = ?1",
        rusqlite::params![tid1, future_t2],
    )
    .unwrap();
    conn.execute(
        "UPDATE orchestration_v2_projection_runs SET status = 'completed', completed_at = ?2 WHERE thread_id = ?1",
        rusqlite::params![tid1, future_t2],
    )
    .unwrap();
    insert_v2_message(
        &conn,
        "m-late",
        tid_late_brief,
        "user",
        orig_created,
        "後から到着した初回ユーザー依頼文\n\n## 禁止事項\n- push禁止",
    );
    drop(conn);

    let out3 = env
        .cmd()
        .args(["task", "sync", "--t3-db", db_path.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(out3.status.success());
    let rep3: serde_json::Value = serde_json::from_slice(&out3.stdout).unwrap();
    assert_eq!(rep3["created"], serde_json::json!([]));
    assert_eq!(rep3["updated"].as_array().unwrap().len(), 2);

    let raw1: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(env.tasks_dir.join(&id1).join("task.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(raw1["createdAt"], orig_created, "createdAt must remain immutable");
    assert_eq!(raw1["updatedAt"], future_t2);
    assert_eq!(raw1["lastActivityAt"], future_t2);
    assert_eq!(raw1["status"], "done");
    assert_eq!(raw1["acceptance"][0]["status"], "pass", "verified acceptance must be preserved");

    let late_brief =
        fs::read_to_string(env.tasks_dir.join(&id_late).join("brief.md")).unwrap();
    assert!(!late_brief.contains("取得不能"));
    assert!(late_brief.contains("後から到着した初回ユーザー依頼文"));
    assert!(late_brief.contains("push禁止"));
}

#[test]
fn t3_main_agent_stale_archive_filtering_and_auto_sync_in_task_list_and_todo() {
    let env = TestEnv::new("t3-stale-autosync");
    let db_path = env.root.join("statev2.sqlite");
    let conn = init_t3_v2_fixture_db(&db_path);
    conn.execute(
        "INSERT INTO projection_projects VALUES ('p-fuw', 'Fuwarig', '/tmp/fuw', '2026-10-01T00:00:00Z', NULL)",
        [],
    )
    .unwrap();

    let created_old = "2026-10-01T00:00:00.000Z";
    let fresh_ts = now_iso_ago(600);
    let stale_15d = now_iso_ago(15 * 86_400);
    let done_10d = now_iso_ago(10 * 86_400);
    let done_31d = now_iso_ago(31 * 86_400);

    // 1) Active fresh (visible)
    insert_v2_thread(&conn, "mcp:launch:fresh001", "p-fuw", "現役メインスレッド", "m", None, None, created_old, &fresh_ts, false, None, None);
    insert_v2_run(&conn, "r1", "mcp:launch:fresh001", 1, "running", created_old, None);
    // 2) Active 15d old (stale -> hidden by default)
    insert_v2_thread(&conn, "mcp:launch:stale015", "p-fuw", "15日放置メインスレッド", "m", None, None, created_old, &stale_15d, false, None, None);
    insert_v2_run(&conn, "r2", "mcp:launch:stale015", 1, "running", created_old, None);
    // 3) Completed unsettled 10d old (done <= 30d -> visible)
    insert_v2_thread(&conn, "mcp:launch:done0010", "p-fuw", "10日前完了未settle", "m", None, None, created_old, &done_10d, false, None, None);
    insert_v2_run(&conn, "r3", "mcp:launch:done0010", 1, "completed", created_old, Some(&done_10d));
    // 4) Completed unsettled 31d old (done > 30d -> archiveCandidate -> hidden by default)
    insert_v2_thread(&conn, "mcp:launch:done0031", "p-fuw", "31日前完了archive候補", "m", None, None, created_old, &done_31d, false, None, None);
    insert_v2_run(&conn, "r4", "mcp:launch:done0031", 1, "completed", created_old, Some(&done_31d));
    // 5) Settled fresh (archived -> hidden by default)
    insert_v2_thread(&conn, "mcp:launch:settle01", "p-fuw", "settle済みアーカイブ", "m", None, None, created_old, &fresh_ts, true, None, None);
    insert_v2_run(&conn, "r5", "mcp:launch:settle01", 1, "completed", created_old, Some(&fresh_ts));
    drop(conn);

    // Call `task list` WITHOUT calling `task sync` first -> auto-syncs from T3_DB_PATH!
    let out_list = env
        .cmd()
        .env("T3_DB_PATH", &db_path)
        .args(["task", "list", "--json"])
        .output()
        .unwrap();
    assert!(out_list.status.success(), "{}", String::from_utf8_lossy(&out_list.stderr));
    let list_json: serde_json::Value = serde_json::from_slice(&out_list.stdout).unwrap();
    let mut visible_ids: Vec<String> = list_json["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap().to_string())
        .collect();
    visible_ids.sort();
    let mut expected_visible = vec![
        expected_t3_task_id("mcp:launch:fresh001"),
        expected_t3_task_id("mcp:launch:done0010"),
    ];
    expected_visible.sort();
    assert_eq!(visible_ids, expected_visible);

    // `task list --all --json` shows all 5 with accurate stale / archiveCandidate / archived flags
    let out_all = env
        .cmd()
        .env("T3_DB_PATH", &db_path)
        .args(["task", "list", "--all", "--json"])
        .output()
        .unwrap();
    assert!(out_all.status.success());
    let all_json: serde_json::Value = serde_json::from_slice(&out_all.stdout).unwrap();
    let all_tasks = all_json["tasks"].as_array().unwrap();
    assert_eq!(all_tasks.len(), 5);
    let by_tid = |tid: &str| {
        let id = expected_t3_task_id(tid);
        all_tasks.iter().find(|t| t["id"] == id).unwrap()
    };
    assert_eq!(by_tid("mcp:launch:stale015")["stale"], true);
    assert_eq!(by_tid("mcp:launch:done0031")["archiveCandidate"], true);
    assert_eq!(by_tid("mcp:launch:settle01")["archived"], true);

    // Fresh `tasks_dir` + `muse-ops todo` also auto-syncs from T3_DB_PATH and applies exact same filters
    let todo_tasks_dir = env.root.join("fresh-todo-tasks");
    let out_todo = env
        .cmd()
        .env("T3_DB_PATH", &db_path)
        .env("MUSE_OPS_TASKS_DIR", &todo_tasks_dir)
        .args(["todo", "--json", "--t3-bin", env.missing_t3.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out_todo.status.success(), "{}", String::from_utf8_lossy(&out_todo.stderr));
    let dash: serde_json::Value = serde_json::from_slice(&out_todo.stdout).unwrap();
    assert_eq!(dash["t3"]["ok"], true);
    assert_eq!(dash["t3"]["source"], "sqlite");
    let mut todo_ids: Vec<String> = dash["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect();
    todo_ids.sort();
    assert_eq!(todo_ids, expected_visible);

    let out_todo_all = env
        .cmd()
        .env("T3_DB_PATH", &db_path)
        .env("MUSE_OPS_TASKS_DIR", &todo_tasks_dir)
        .args(["todo", "--all", "--json", "--t3-bin", env.missing_t3.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out_todo_all.status.success());
    let dash_all: serde_json::Value = serde_json::from_slice(&out_todo_all.stdout).unwrap();
    assert_eq!(dash_all["items"].as_array().unwrap().len(), 5);
}

#[test]
fn todo_deduplication_manual_task_precedence_and_inbox_thread_watch_integration_for_main_agents() {
    let env = TestEnv::new("t3-dedup-inbox");
    let db_path = env.root.join("statev2.sqlite");
    let conn = init_t3_v2_fixture_db(&db_path);
    conn.execute(
        "INSERT INTO projection_projects VALUES ('p1', 'haribote-muse', '/tmp/hm', '2026-12-01T00:00:00Z', NULL)",
        [],
    )
    .unwrap();

    let created_ts = "2026-12-25T05:00:00.000Z";
    let updated_ts = now_iso_ago(300);
    let tid_manual_owned = "mcp:launch:manualowned1111";
    let tid_auto_main = "mcp:launch:automain2222";

    // Pre-create a manual task already linked to tid_manual_owned
    let out = env
        .cmd()
        .args([
            "task",
            "new",
            "手動管理の親タスク",
            "--id",
            "manual-owned-task",
            "--project",
            "haribote-muse",
            "--status",
            "waiting",
            "--thread",
            tid_manual_owned,
            "--constraint",
            "手動制約を保持",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    // Populate T3 DB with tid_manual_owned, tid_auto_main, and a child subagent
    insert_v2_thread(
        &conn,
        tid_manual_owned,
        "p1",
        "T3側の別タイトル",
        "gemini-4-carbon",
        None,
        None,
        created_ts,
        &updated_ts,
        false,
        None,
        None,
    );
    insert_v2_run(&conn, "rm1", tid_manual_owned, 1, "running", created_ts, None);

    insert_v2_thread(
        &conn,
        tid_auto_main,
        "p1",
        "自動同期メインエージェント",
        "gemini-4-carbon",
        None,
        None,
        created_ts,
        &updated_ts,
        false,
        None,
        None,
    );
    insert_v2_run(&conn, "ra1", tid_auto_main, 1, "running", created_ts, None);
    insert_v2_message(
        &conn,
        "ma1",
        tid_auto_main,
        "user",
        created_ts,
        "自動同期タスクの依頼\n\n## 絶対禁止\n- live環境変更禁止",
    );

    insert_v2_thread(
        &conn,
        "thread:subagent:child99",
        "p1",
        "サブエージェント",
        "gemini-4-neon",
        None,
        Some(tid_auto_main),
        created_ts,
        &updated_ts,
        false,
        None,
        None,
    );
    drop(conn);

    // 1) Sync reports manual task as linkedManual and creates ONLY tid_auto_main
    let sync_out = env
        .cmd()
        .env("T3_DB_PATH", &db_path)
        .args(["task", "sync", "--json"])
        .output()
        .unwrap();
    assert!(sync_out.status.success());
    let sync_rep: serde_json::Value = serde_json::from_slice(&sync_out.stdout).unwrap();
    assert_eq!(sync_rep["linkedManual"], serde_json::json!(["manual-owned-task"]));
    let auto_task_id = expected_t3_task_id(tid_auto_main);
    assert_eq!(sync_rep["created"], serde_json::json!([auto_task_id]));
    assert!(!env
        .tasks_dir
        .join(expected_t3_task_id(tid_manual_owned))
        .exists());

    // Manual task fields were not clobbered by T3 sync
    let manual_raw: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(env.tasks_dir.join("manual-owned-task/task.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manual_raw["title"], "手動管理の親タスク");
    assert_eq!(manual_raw["status"], "waiting");

    // 2) `todo` shows each thread at most once (even when `--no-sync` + `t3` CLI also returns them!)
    let fake_t3 = env.root.join("fake-t3");
    let t3_list_json = env.root.join("t3-list.json");
    fs::write(&fake_t3, "#!/bin/sh\ncat \"$FAKE_T3_JSON\"\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake_t3, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(
        &t3_list_json,
        serde_json::json!([
            {
                "threadId": tid_manual_owned,
                "projectId": "p1",
                "title": "T3側の別タイトル",
                "status": "running",
                "model": "gemini-4-carbon",
                "settled": false,
                "updatedAt": updated_ts,
                "createdAt": created_ts
            },
            {
                "threadId": tid_auto_main,
                "projectId": "p1",
                "title": "自動同期メインエージェント",
                "status": "running",
                "model": "gemini-4-carbon",
                "settled": false,
                "updatedAt": updated_ts,
                "createdAt": created_ts
            },
            {
                "threadId": "thread:subagent:child99",
                "projectId": "p1",
                "title": "サブエージェント",
                "status": "running",
                "model": "gemini-4-neon",
                "settled": false,
                "parentThreadId": tid_auto_main,
                "updatedAt": updated_ts,
                "createdAt": created_ts
            }
        ])
        .to_string(),
    )
    .unwrap();

    for extra_args in [vec!["todo", "--json"], vec!["todo", "--no-sync", "--json"]] {
        let out_todo = env
            .cmd()
            .env("T3_DB_PATH", &db_path)
            .env("FAKE_T3_JSON", &t3_list_json)
            .args(&extra_args)
            .args(["--t3-bin", fake_t3.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(out_todo.status.success());
        let dash: serde_json::Value = serde_json::from_slice(&out_todo.stdout).unwrap();
        let items = dash["items"].as_array().unwrap();
        assert_eq!(items.len(), 2, "expected exact 2 deduplicated items for {extra_args:?}: {items:?}");
    }

    // 3) `thread-watch` completion updates the synced main-agent task log & timestamps,
    //    and `todo` displays it once under `review` (with constraints preserved!)
    let watch_json = env.root.join("watch-auto.json");
    fs::write(
        &watch_json,
        serde_json::json!({
            "thread": {
                "threadId": tid_auto_main,
                "title": "自動同期メインエージェント",
                "status": "completed",
                "link": "https://app.t3.codes/threads/env/automain2222",
                "pendingRequestCount": 0,
                "waitingForInput": false
            },
            "messages": [{"role": "assistant", "text": "全テスト通過しました"}]
        })
        .to_string(),
    )
    .unwrap();
    let out_watch = env
        .cmd()
        .env("FAKE_T3_JSON", &watch_json)
        .args([
            "thread-watch",
            "--thread-id",
            tid_auto_main,
            "--t3-bin",
            fake_t3.to_str().unwrap(),
            "--state-dir",
            env.root.join("state").to_str().unwrap(),
            "--no-summarize",
        ])
        .output()
        .unwrap();
    assert!(out_watch.status.success());

    let out_todo_review = env
        .cmd()
        .env("T3_DB_PATH", &db_path)
        .args(["todo", "--json", "--t3-bin", env.missing_t3.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out_todo_review.status.success());
    let dash_rev: serde_json::Value = serde_json::from_slice(&out_todo_review.stdout).unwrap();
    let rev_items = dash_rev["items"].as_array().unwrap();
    assert_eq!(rev_items.len(), 2, "unprocessed inbox event must not duplicate synced task");
    let inbox_item = rev_items
        .iter()
        .find(|i| i["threadId"] == tid_auto_main)
        .unwrap();
    assert_eq!(inbox_item["group"], "review");
    assert_eq!(inbox_item["source"], "inbox");
    assert_eq!(inbox_item["constraints"], serde_json::json!(["live環境変更禁止"]));

    // 4) `inbox verify` records real artifact sha256/sizeBytes + log into synced main-agent task,
    //    and subsequent `task sync` keeps artifacts/logs/timestamps intact
    let artifact_file = env.root.join("verified_output.txt");
    let artifact_bytes = b"real-main-agent-evidence\n";
    fs::write(&artifact_file, artifact_bytes).unwrap();
    let expected_sha = hex::encode(Sha256::digest(artifact_bytes));

    let out_ver = env
        .cmd()
        .args([
            "inbox",
            "verify",
            tid_auto_main,
            "--artifact",
            artifact_file.to_str().unwrap(),
            "--note",
            "メインエージェント成果物検証OK",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out_ver.status.success(), "{}", String::from_utf8_lossy(&out_ver.stderr));
    let ver_json: serde_json::Value = serde_json::from_slice(&out_ver.stdout).unwrap();
    assert_eq!(ver_json["updatedTasks"], serde_json::json!([auto_task_id]));

    let post_verify_task: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(env.tasks_dir.join(&auto_task_id).join("task.json")).unwrap(),
    )
    .unwrap();
    let verify_updated_at = post_verify_task["updatedAt"].as_str().unwrap().to_string();
    assert_eq!(post_verify_task["createdAt"], created_ts);

    // Re-syncing does not regress updatedAt or lose artifacts/log
    let resync = env
        .cmd()
        .env("T3_DB_PATH", &db_path)
        .args(["task", "sync", "--json"])
        .output()
        .unwrap();
    assert!(resync.status.success());
    let after_resync_task: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(env.tasks_dir.join(&auto_task_id).join("task.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(after_resync_task["updatedAt"], verify_updated_at);
    assert_eq!(after_resync_task["createdAt"], created_ts);

    let artifacts: Vec<serde_json::Value> = serde_json::from_str(
        &fs::read_to_string(env.tasks_dir.join(&auto_task_id).join("artifacts.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(artifacts.len(), 1);
    assert_eq!(artifacts[0]["verdict"], "pass");
    assert_eq!(artifacts[0]["sha256"], expected_sha);

    let logs: Vec<serde_json::Value> =
        fs::read_to_string(env.tasks_dir.join(&auto_task_id).join("log.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
    let kinds: Vec<&str> = logs.iter().map(|l| l["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, vec!["created", "event_recorded", "inbox_verified"]);

    // `todo --all --json` shows tid_auto_main once (with inboxState == "verified"), not twice!
    let out_todo_all = env
        .cmd()
        .env("T3_DB_PATH", &db_path)
        .args(["todo", "--all", "--json", "--t3-bin", env.missing_t3.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out_todo_all.status.success());
    let dash_all: serde_json::Value = serde_json::from_slice(&out_todo_all.stdout).unwrap();
    let auto_matches: Vec<&serde_json::Value> = dash_all["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["threadId"] == tid_auto_main)
        .collect();
    assert_eq!(auto_matches.len(), 1);
    assert_eq!(auto_matches[0]["inboxState"], "verified");
}
