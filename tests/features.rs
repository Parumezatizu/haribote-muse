use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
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
        "muse-ops-features-test-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(home: &Path, features_file: &Path, args: &[&str]) -> Output {
    Command::new(bin())
        .args(args)
        .env("HOME", home)
        .env("MUSE_OPS_FEATURES_FILE", features_file)
        .output()
        .unwrap()
}

fn json(out: &Output) -> serde_json::Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid json: {e}\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn enabled_ids(list: &serde_json::Value) -> Vec<String> {
    let mut ids: Vec<String> = list["features"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["enabled"] == true)
        .map(|f| f["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

#[test]
fn features_subcommands_help_works() {
    let home = temp_dir("help");
    let features_file = home.join("features.json");
    for args in [
        vec!["features", "--help"],
        vec!["features", "list", "--help"],
        vec!["features", "status", "--help"],
        vec!["features", "enable", "--help"],
        vec!["features", "disable", "--help"],
        vec!["features", "apply-profile", "--help"],
        vec!["features", "is-enabled", "--help"],
    ] {
        let out = run(&home, &features_file, &args);
        assert!(out.status.success(), "args={args:?} stderr={}", stderr(&out));
        assert!(!out.stdout.is_empty(), "args={args:?}");
    }
}

#[test]
fn list_defaults_have_existing_features_enabled_and_new_opt_in_features_disabled() {
    let home = temp_dir("list-default");
    let features_file = home.join("missing-features.json");
    let out = run(&home, &features_file, &["features", "list", "--json"]);
    assert!(out.status.success(), "stderr={}", stderr(&out));
    let v = json(&out);
    assert_eq!(v["fileExists"], false);
    assert_eq!(v["profile"], "custom");
    assert_eq!(v["total"], 18);
    assert_eq!(v["enabledCount"], 16);
    assert_eq!(v["disabledCount"], 2);
    assert!(v["profiles"]["minimal"].is_array());
    assert!(v["profiles"]["core"].is_array());
    assert!(v["profiles"]["full"].is_array());

    let features = v["features"].as_array().unwrap();
    let ids: Vec<&str> = features.iter().map(|f| f["id"].as_str().unwrap()).collect();
    for required in [
        "thread_watch",
        "thread_watch_auto",
        "thread_watch_gc",
        "inbox_wake",
        "event_inbox",
        "todo",
        "task_store",
        "error_watch",
        "service_watch",
        "verify_thread",
        "capacity",
        "stats",
        "discord_profile",
        "tailnet_forward",
        "secret_drop",
        "inmu_route",
        "sanitize_check",
        "mcp_server",
    ] {
        assert!(ids.contains(&required), "missing feature {required}");
    }
    for f in features {
        let id = f["id"].as_str().unwrap();
        let expected = id != "secret_drop" && id != "inmu_route";
        assert_eq!(f["default"], expected, "{f}");
        assert_eq!(f["enabled"], expected, "{f}");
        assert_eq!(f["source"], "default", "{f}");
        for key in [
            "name",
            "description",
            "category",
            "dependencies",
            "commands",
            "hooks",
            "assets",
            "notes",
            "enableCommand",
            "disableCommand",
        ] {
            assert!(!f[key].is_null(), "missing key {key} in {f}");
        }
        assert_eq!(
            f["enableCommand"],
            format!("muse-ops features enable {}", f["id"].as_str().unwrap())
        );
    }

    let thread_watch = features
        .iter()
        .find(|f| f["id"] == "thread_watch")
        .unwrap();
    assert_eq!(thread_watch["dependencies"], serde_json::json!(["event_inbox"]));
    let todo = features.iter().find(|f| f["id"] == "todo").unwrap();
    assert_eq!(todo["dependencies"], serde_json::json!(["task_store"]));
}

#[test]
fn enable_disable_persist_atomically_idempotent_and_enforce_dependencies() {
    let home = temp_dir("toggle");
    let features_file = home.join("cfg").join("features.json");

    // Disable a leaf feature: creates the file atomically with 0600 permissions.
    let out = run(&home, &features_file, &["features", "disable", "todo"]);
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert!(features_file.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&features_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&features_file).unwrap()).unwrap();
    assert_eq!(saved["version"], 1);
    assert_eq!(saved["profile"], "custom");
    assert_eq!(saved["features"]["todo"], false);
    assert_eq!(saved["features"]["task_store"], true);

    // Idempotent: second disable succeeds, does not rewrite the file.
    let before = fs::read(&features_file).unwrap();
    let again = run(&home, &features_file, &["features", "disable", "todo"]);
    assert!(again.status.success());
    assert!(stdout(&again).contains("already disabled"));
    assert_eq!(fs::read(&features_file).unwrap(), before);

    let check = run(&home, &features_file, &["features", "is-enabled", "todo"]);
    assert_eq!(check.status.code(), Some(1));
    assert_eq!(stdout(&check).trim(), "disabled");
    let check_task = run(&home, &features_file, &["features", "is-enabled", "task_store"]);
    assert_eq!(check_task.status.code(), Some(0));

    // Cannot disable task_store while todo is enabled.
    let enable_todo = run(&home, &features_file, &["features", "enable", "todo"]);
    assert!(enable_todo.status.success());
    let blocked = run(&home, &features_file, &["features", "disable", "task_store"]);
    assert_eq!(blocked.status.code(), Some(2));
    assert!(stderr(&blocked).contains("todo"));
    let status = run(&home, &features_file, &["features", "status", "task_store", "--json"]);
    assert!(status.status.success());
    assert_eq!(json(&status)["feature"]["enabled"], true);

    // Disable todos/dependents then task_store, then enabling todo auto-enables its dependency.
    assert!(run(&home, &features_file, &["features", "disable", "todo"]).status.success());
    assert!(run(&home, &features_file, &["features", "disable", "mcp_server"]).status.success());
    assert!(run(&home, &features_file, &["features", "disable", "task_store"]).status.success());
    let check_task = run(&home, &features_file, &["features", "is-enabled", "task_store"]);
    assert_eq!(check_task.status.code(), Some(1));
    let enable_todo = run(&home, &features_file, &["features", "enable", "todo", "--json"]);
    assert!(enable_todo.status.success());
    let payload = json(&enable_todo);
    assert_eq!(payload["changed"], true);
    let enabled_now: Vec<&str> = payload["enabledNow"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(enabled_now.contains(&"task_store"));
    assert!(enabled_now.contains(&"todo"));
    assert_eq!(payload["feature"]["enabled"], true);
    assert_eq!(payload["feature"]["configuredEnabled"], true);
    let list = run(&home, &features_file, &["features", "list", "--json"]);
    assert_eq!(json(&list)["profile"], "custom");
}

#[test]
fn unknown_feature_ids_fail_on_every_subcommand() {
    let home = temp_dir("unknown");
    let features_file = home.join("features.json");
    for args in [
        vec!["features", "enable", "no_such_feature"],
        vec!["features", "disable", "no_such_feature"],
        vec!["features", "status", "no_such_feature"],
        vec!["features", "is-enabled", "no_such_feature"],
    ] {
        let out = run(&home, &features_file, &args);
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        assert!(stderr(&out).contains("unknown feature id"), "args={args:?}");
    }
    assert!(!features_file.exists());
}

#[test]
fn apply_profile_minimal_core_full_and_invalid_profile() {
    let home = temp_dir("profiles");
    let features_file = home.join("features.json");

    let minimal = run(&home, &features_file, &["features", "apply-profile", "minimal"]);
    assert!(minimal.status.success(), "stderr={}", stderr(&minimal));
    let list = json(&run(&home, &features_file, &["features", "list", "--json"]));
    assert_eq!(list["profile"], "minimal");
    assert_eq!(
        enabled_ids(&list),
        vec!["sanitize_check".to_string(), "task_store".to_string()]
    );
    assert_eq!(list["enabledCount"], 2);
    assert_eq!(list["disabledCount"], 16);

    let core = run(&home, &features_file, &["features", "apply-profile", "core", "--json"]);
    assert!(core.status.success(), "stderr={}", stderr(&core));
    let core_payload = json(&core);
    assert_eq!(core_payload["profile"], "core");
    let list_core = json(&run(&home, &features_file, &["features", "list", "--json"]));
    let ids = enabled_ids(&list_core);
    assert_eq!(ids.len(), 14);
    assert!(ids.contains(&"inbox_wake".to_string()));
    assert!(!ids.contains(&"discord_profile".to_string()));
    assert!(!ids.contains(&"tailnet_forward".to_string()));
    assert!(!ids.contains(&"secret_drop".to_string()));
    assert!(!ids.contains(&"inmu_route".to_string()));
    assert_eq!(list_core["profile"], "core");

    let full = run(&home, &features_file, &["features", "apply-profile", "full"]);
    assert!(full.status.success());
    let list_full = json(&run(&home, &features_file, &["features", "list", "--json"]));
    assert_eq!(list_full["profile"], "full");
    assert_eq!(enabled_ids(&list_full).len(), 18);
    assert!(enabled_ids(&list_full).contains(&"secret_drop".to_string()));
    assert!(enabled_ids(&list_full).contains(&"inmu_route".to_string()));

    let bad = run(&home, &features_file, &["features", "apply-profile", "bogus"]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(stderr(&bad).contains("unknown profile"));
}

#[test]
fn disabled_command_exits_3_with_guidance_while_enabled_commands_run() {
    let home = temp_dir("gate");
    let features_file = home.join("features.json");
    assert!(run(&home, &features_file, &["features", "apply-profile", "minimal"])
        .status
        .success());

    let capacity = run(&home, &features_file, &["capacity", "--json"]);
    assert_eq!(capacity.status.code(), Some(3));
    assert!(capacity.stdout.is_empty());
    assert!(stderr(&capacity).contains("feature 'capacity' is disabled"));
    assert!(stderr(&capacity).contains("muse-ops features enable capacity"));

    let stats = run(&home, &features_file, &["stats", "--json"]);
    assert_eq!(stats.status.code(), Some(3));

    // Features command itself is always available.
    let status = run(&home, &features_file, &["features", "status", "--json"]);
    assert!(status.status.success());
    let sv = json(&status);
    assert_eq!(sv["profile"], "minimal");
    assert_eq!(sv["enabledCount"], 2);
    assert_eq!(sv["disabledCount"], 16);

    // Enabled feature (sanitize-check) still works under minimal.
    let scan_dir = temp_dir("scan-clean");
    fs::write(scan_dir.join("hello.txt"), "hello world\n").unwrap();
    let scan = run(
        &home,
        &features_file,
        &[
            "sanitize-check",
            "--root",
            scan_dir.to_str().unwrap(),
            "--include-untracked",
            "--json",
        ],
    );
    assert!(scan.status.success(), "stderr={}", stderr(&scan));
    assert_eq!(json(&scan)["ok"], true);
}

#[test]
fn manually_disabled_dependency_blocks_dependent_command_with_reason() {
    let home = temp_dir("dep-block");
    let features_file = home.join("features.json");
    fs::write(
        &features_file,
        serde_json::json!({
            "version": 1,
            "profile": "custom",
            "features": {"task_store": false, "todo": true}
        })
        .to_string(),
    )
    .unwrap();
    let out = run(&home, &features_file, &["todo", "--json"]);
    assert_eq!(out.status.code(), Some(3));
    let err = stderr(&out);
    assert!(err.contains("feature 'todo' is disabled"), "stderr={err}");
    assert!(err.contains("required dependency disabled: task_store"), "stderr={err}");

    let entry = run(&home, &features_file, &["features", "status", "todo", "--json"]);
    assert!(entry.status.success());
    let payload = json(&entry);
    assert_eq!(payload["feature"]["enabled"], false);
    assert_eq!(payload["feature"]["configuredEnabled"], true);
}

#[test]
fn malformed_features_file_is_an_explicit_error() {
    let home = temp_dir("malformed");
    let features_file = home.join("features.json");
    fs::write(&features_file, "{not json").unwrap();
    let list = run(&home, &features_file, &["features", "list", "--json"]);
    assert_eq!(list.status.code(), Some(1));
    assert!(stderr(&list).contains("invalid features file"));

    let capacity = run(&home, &features_file, &["capacity", "--json"]);
    assert_eq!(capacity.status.code(), Some(1));
    assert!(stderr(&capacity).contains("invalid features file"));
}

#[test]
fn profile_only_config_file_is_supported() {
    let home = temp_dir("profile-only");
    let features_file = home.join("features.json");
    fs::write(&features_file, r#"{"profile":"minimal"}"#).unwrap();
    let list = json(&run(&home, &features_file, &["features", "list", "--json"]));
    assert_eq!(list["profile"], "minimal");
    assert_eq!(
        enabled_ids(&list),
        vec!["sanitize_check".to_string(), "task_store".to_string()]
    );
    assert_eq!(list["features"][0]["source"], "config");
}

#[test]
fn env_and_global_features_file_override_are_honored() {
    let home = temp_dir("override");
    let env_file = home.join("env-features.json");
    let cli_file = home.join("cli-features.json");
    assert!(run(&home, &env_file, &["features", "apply-profile", "minimal"])
        .status
        .success());
    assert!(Command::new(bin())
        .args(["--features-file", cli_file.to_str().unwrap(), "features", "apply-profile", "full"])
        .env("HOME", &home)
        .env("MUSE_OPS_FEATURES_FILE", &env_file)
        .output()
        .unwrap()
        .status
        .success());

    // Env selects minimal.
    let env_check = Command::new(bin())
        .args(["features", "is-enabled", "capacity"])
        .env("HOME", &home)
        .env("MUSE_OPS_FEATURES_FILE", &env_file)
        .output()
        .unwrap();
    assert_eq!(env_check.status.code(), Some(1));

    // CLI flag (before or after subcommand) overrides env.
    let cli_check = Command::new(bin())
        .args([
            "features",
            "is-enabled",
            "capacity",
            "--features-file",
            cli_file.to_str().unwrap(),
        ])
        .env("HOME", &home)
        .env("MUSE_OPS_FEATURES_FILE", &env_file)
        .output()
        .unwrap();
    assert_eq!(cli_check.status.code(), Some(0));
    let cli_json = Command::new(bin())
        .args([
            "--features-file",
            cli_file.to_str().unwrap(),
            "features",
            "is-enabled",
            "capacity",
            "--json",
        ])
        .env("HOME", &home)
        .env("MUSE_OPS_FEATURES_FILE", &env_file)
        .output()
        .unwrap();
    let parsed = json(&cli_json);
    assert_eq!(parsed["enabled"], true);
    assert_eq!(parsed["source"], "config");
}

#[test]
fn cross_feature_flags_require_dependent_feature() {
    let home = temp_dir("cross");
    let features_file = home.join("features.json");
    let mut features = serde_json::Map::new();
    for id in [
        "task_store",
        "todo",
        "event_inbox",
        "thread_watch",
        "thread_watch_auto",
        "thread_watch_gc",
        "inbox_wake",
        "error_watch",
        "service_watch",
        "verify_thread",
        "capacity",
        "stats",
        "discord_profile",
        "tailnet_forward",
        "secret_drop",
        "inmu_route",
        "sanitize_check",
        "mcp_server",
    ] {
        features.insert(id.to_string(), serde_json::Value::Bool(true));
    }
    features.insert("event_inbox".to_string(), serde_json::Value::Bool(false));
    features.insert("task_store".to_string(), serde_json::Value::Bool(false));
    fs::write(
        &features_file,
        serde_json::json!({"version": 1, "profile": "custom", "features": features}).to_string(),
    )
    .unwrap();

    let err_watch = run(
        &home,
        &features_file,
        &["error-watch", "--active", "--to-inbox", "--once", "--json"],
    );
    assert_eq!(err_watch.status.code(), Some(3));
    assert!(
        stderr(&err_watch).contains("feature 'event_inbox' is disabled"),
        "stderr={}",
        stderr(&err_watch)
    );

    let verify = run(
        &home,
        &features_file,
        &["verify-thread", "fake-thread", "--record", "--json"],
    );
    assert_eq!(verify.status.code(), Some(3));
    assert!(
        stderr(&verify).contains("feature 'task_store' is disabled"),
        "stderr={}",
        stderr(&verify)
    );
}

#[test]
fn cron_wrappers_skip_silently_when_feature_disabled() {
    let home = temp_dir("wrapper");
    let features_file = home.join("features.json");
    assert!(run(&home, &features_file, &["features", "apply-profile", "minimal"])
        .status
        .success());
    let scripts = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts");
    for script in [
        "muse-ops-thread-watch.sh",
        "muse-ops-service-watch.sh",
        "muse-ops-error-watch.sh",
        "muse-ops-discord-profile.sh",
        "muse-ops-discord-profile-usage.sh",
    ] {
        let out = Command::new("bash")
            .arg(scripts.join(script))
            .env("HOME", &home)
            .env("MUSE_OPS_BIN", bin())
            .env("MUSE_OPS_FEATURES_FILE", &features_file)
            .env("THREAD_ID", "dummy")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{script} stderr={}", stderr(&out));
        assert!(out.stdout.is_empty(), "{script} stdout={}", stdout(&out));
        assert!(out.stderr.is_empty(), "{script} stderr={}", stderr(&out));
    }
}
