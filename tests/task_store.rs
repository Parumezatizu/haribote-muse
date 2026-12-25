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
