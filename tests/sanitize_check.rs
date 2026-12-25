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
        "muse-ops-sanitize-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn repository_tracked_files_pass_sanitize_check_with_zero_findings() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = Command::new(bin())
        .args([
            "sanitize-check",
            "--root",
            repo_root.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "repo sanitize-check failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["ok"], true, "findings: {}", report["findings"]);
    assert!(report["scannedFiles"].as_u64().unwrap() >= 20);
    assert_eq!(report["findings"].as_array().unwrap().len(), 0);
}

#[test]
fn sanitize_check_flags_home_paths_discord_ids_tailnet_ips_and_secrets() {
    let dir = temp_dir("detect");
    let clean = dir.join("clean.md");
    fs::write(
        &clean,
        "# Clean Doc\ncd ~/project/haribote-muse\ndiscord_chat_id: \"<DISCORD_CHAT_ID>\"\nhttp://127.0.0.1:3773/\n",
    )
    .unwrap();

    let fake_home_env = format!("/{}/{}", "home", "customtester");
    let clean_out = Command::new(bin())
        .args([
            "sanitize-check",
            "--root",
            dir.to_str().unwrap(),
            "--include-untracked",
            "--json",
        ])
        .env("HOME", &fake_home_env)
        .output()
        .unwrap();
    assert!(clean_out.status.success());

    let dirty = dir.join("dirty.txt");
    // Construct test strings dynamically so this test file itself stays 100% clean.
    let fake_home = format!("/{}/{}", "home", "realuser_abc");
    let fake_snowflake = format!("{}{}", "123456789", "0123456789");
    let fake_tailnet = format!("{}.{}.{}.{}", 100, 90, 12, 34);
    let fake_key = format!("sk-{}", "a".repeat(32));
    fs::write(
        &dirty,
        format!(
            "path={fake_home}/repo\nchat={fake_snowflake}\nssh {fake_tailnet}\nkey={fake_key}\n"
        ),
    )
    .unwrap();

    let dirty_out = Command::new(bin())
        .args([
            "sanitize-check",
            "--root",
            dir.to_str().unwrap(),
            "--include-untracked",
            "--json",
        ])
        .env("HOME", &fake_home_env)
        .output()
        .unwrap();
    assert_eq!(dirty_out.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&dirty_out.stdout).unwrap();
    assert_eq!(report["ok"], false);
    let findings = report["findings"].as_array().unwrap();
    let kinds: Vec<&str> = findings
        .iter()
        .map(|f| f["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"personal_home_path"), "{kinds:?}");
    assert!(kinds.contains(&"discord_snowflake_id"), "{kinds:?}");
    assert!(kinds.contains(&"tailnet_cgnat_ip"), "{kinds:?}");
    assert!(kinds.contains(&"secret_api_key"), "{kinds:?}");

    let _ = fs::remove_dir_all(&dir);
}
