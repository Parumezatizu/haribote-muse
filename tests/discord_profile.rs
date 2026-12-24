use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use serde_json::Value;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_muse-ops")
}

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "muse-ops-discord-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[derive(Debug)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: String,
    body: String,
}

struct MockReply {
    status: u16,
    extra_headers: Vec<(String, String)>,
    body: String,
}

impl MockReply {
    fn ok_json(body: &str) -> Self {
        Self {
            status: 200,
            extra_headers: Vec::new(),
            body: body.to_string(),
        }
    }
}

fn spawn_mock_server(
    expected: usize,
    reply: MockReply,
) -> (u16, mpsc::Receiver<RecordedRequest>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        for _ in 0..expected {
            let (mut stream, _) = listener.accept().unwrap();
            let record = read_request(&mut stream);
            let reason = match reply.status {
                200 => "OK",
                429 => "Too Many Requests",
                _ => "Error",
            };
            let mut response = format!(
                "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                reply.status,
                reason,
                reply.body.len()
            );
            for (k, v) in &reply.extra_headers {
                response.push_str(&format!("{k}: {v}\r\n"));
            }
            response.push_str("\r\n");
            response.push_str(&reply.body);
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
            let _ = tx.send(record);
        }
    });
    (port, rx, handle)
}

fn read_request(stream: &mut TcpStream) -> RecordedRequest {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            break buf.len();
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            }
        }
    }
    let body_start = if header_end + 4 <= buf.len() {
        header_end + 4
    } else {
        buf.len()
    };
    while buf.len() < body_start + content_length {
        let n = stream.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(
        &buf[body_start..(body_start + content_length).min(buf.len())],
    )
    .to_string();
    RecordedRequest {
        method,
        path,
        headers: head,
        body,
    }
}

fn setup_hermes(home: &Path, model: &str, prompt_tokens: u64, usage_lines: bool) {
    fs::create_dir_all(home).unwrap();
    let db_path = home.join("state.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE sessions (
            id TEXT PRIMARY KEY,
            source TEXT NOT NULL,
            model TEXT,
            model_config TEXT,
            started_at REAL NOT NULL,
            last_activity_at REAL,
            archived INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL,
            role TEXT NOT NULL,
            content TEXT,
            api_content TEXT,
            tool_calls TEXT,
            reasoning TEXT,
            reasoning_content TEXT,
            active INTEGER NOT NULL DEFAULT 1,
            compacted INTEGER NOT NULL DEFAULT 0
        );",
    )
    .unwrap();
    let model_config = serde_json::json!({
        "gateway_runtime": {
            "provider": "opencode-go",
            "model": model
        },
        "_usage_anchor": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": 1000,
            "base_count": 2,
            "base_last_role": "assistant"
        }
    });
    conn.execute(
        "INSERT INTO sessions (id, source, model, model_config, started_at, last_activity_at, archived)
         VALUES (?1, 'discord', ?2, ?3, 1000.0, 2000.0, 0)",
        rusqlite::params!["session-test", model, model_config.to_string()],
    )
    .unwrap();
    for (role, content) in [
        ("user", "hello"),
        ("assistant", "hi"),
        ("user", "again"),
        ("assistant", "done"),
    ] {
        conn.execute(
            "INSERT INTO messages (session_id, role, content) VALUES ('session-test', ?1, ?2)",
            rusqlite::params![role, content],
        )
        .unwrap();
    }
    if usage_lines {
        // no-op marker for readability in tests
    }
    fs::write(
        home.join("config.yaml"),
        format!(
            "model:\n  default: \"{model}\"\n  context_length: 200000\nagent:\n  reasoning_effort: \"low\"\n"
        ),
    )
    .unwrap();
}

fn base_command(home: &Path) -> Command {
    let mut cmd = Command::new(bin());
    cmd.env("HERMES_HOME", home)
        .env_remove("HERMES_STATE_DB")
        .env_remove("HERMES_CONFIG_PATH")
        .env_remove("HERMES_ENV_PATH")
        .env_remove("DISCORD_PROFILE_STATE_PATH")
        .env_remove("DISCORD_API_BASE")
        .env_remove("OPENCODE_USAGE_URL")
        .env_remove("OPENCODE_GO_API_KEY")
        .env_remove("DISCORD_BOT_TOKEN")
        .env_remove("MUSE_OPS_CONTEXT_LENGTH");
    cmd
}

#[test]
fn dry_run_then_patch_once_and_skip_when_unchanged() {
    let home = temp_dir("patch");
    setup_hermes(&home, "deepseek-v4.1-flash", 84_000, false);

    let usage_body = r#"{"usage":{"rolling":{"percent":12.4},"weekly":{"percent":33.6},"monthly":{"percent":40.5}}}"#;
    let (usage_port, usage_rx, usage_handle) =
        spawn_mock_server(3, MockReply::ok_json(usage_body));
    let usage_url = format!("http://127.0.0.1:{usage_port}/zen/go/v1/usage");

    // Dry-run does not contact Discord.
    let dry = base_command(&home)
        .args(["discord-profile", "--dry-run"])
        .env("DISCORD_API_BASE", "http://127.0.0.1:1")
        .env("OPENCODE_USAGE_URL", &usage_url)
        .env("OPENCODE_GO_API_KEY", "test-usage-key")
        .env("DISCORD_BOT_TOKEN", "test-discord-token")
        .output()
        .unwrap();
    assert!(dry.status.success(), "{}", String::from_utf8_lossy(&dry.stderr));
    let dry_stdout = String::from_utf8_lossy(&dry.stdout).to_string();
    assert!(dry_stdout.contains("🧠 deepseek-v4.1-flash · effort low"));
    assert!(dry_stdout.contains("🧩 ctx 43% (85k/200k)"));
    assert!(dry_stdout.contains("📊 OpenCode Go: 5h 12% / 週 34% / 月 41%"));
    assert!(dry_stdout.contains("--- sources ---"));
    assert!(dry_stdout.contains("effort: low (config.yaml agent.reasoning_effort)"));
    assert!(dry_stdout.contains("usage: live"));
    assert!(!dry_stdout.contains("test-usage-key"));
    assert!(!dry_stdout.contains("test-discord-token"));
    let description = dry_stdout.split("\n\n--- sources ---").next().unwrap().to_string();

    let (discord_port, discord_rx, discord_handle) = spawn_mock_server(
        1,
        MockReply::ok_json(r#"{"description":"ok"}"#),
    );
    let discord_base = format!("http://127.0.0.1:{discord_port}");

    let first = base_command(&home)
        .arg("discord-profile")
        .env("DISCORD_API_BASE", &discord_base)
        .env("OPENCODE_USAGE_URL", &usage_url)
        .env("OPENCODE_GO_API_KEY", "test-usage-key")
        .env("DISCORD_BOT_TOKEN", "test-discord-token")
        .output()
        .unwrap();
    assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));
    assert!(first.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&first.stderr).contains("test-discord-token"));
    assert!(!String::from_utf8_lossy(&first.stderr).contains("test-usage-key"));

    let patch = discord_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(patch.method, "PATCH");
    assert_eq!(patch.path, "/applications/@me");
    assert!(patch.headers.to_ascii_lowercase().contains("authorization: bot test-discord-token"));
    let body: Value = serde_json::from_str(&patch.body).unwrap();
    assert_eq!(body["description"], description);
    discord_handle.join().unwrap();

    let state_path = home.join("cache/discord_profile_state.json");
    let state: Value = serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(state["description"], description);
    assert!(!state["hash"].as_str().unwrap().is_empty());
    assert!(state["usageCache"]["fetchedAt"].as_u64().unwrap() > 0);

    // Second run: description unchanged, Discord endpoint is now closed so any PATCH would fail.
    let second = base_command(&home)
        .arg("discord-profile")
        .env("DISCORD_API_BASE", &discord_base)
        .env("OPENCODE_USAGE_URL", &usage_url)
        .env("OPENCODE_GO_API_KEY", "test-usage-key")
        .env("DISCORD_BOT_TOKEN", "test-discord-token")
        .output()
        .unwrap();
    assert!(second.status.success(), "{}", String::from_utf8_lossy(&second.stderr));
    assert!(second.stdout.is_empty());

    // Usage was called for dry-run + two normal runs.
    for _ in 0..3 {
        let req = usage_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(req.method, "GET");
        assert!(req.headers.to_ascii_lowercase().contains("authorization: bearer test-usage-key"));
    }
    usage_handle.join().unwrap();
}

#[test]
fn usage_falls_back_to_cache() {
    let home = temp_dir("cache");
    setup_hermes(&home, "deepseek-v4.1-flash", 10_000, false);
    fs::create_dir_all(home.join("cache")).unwrap();
    fs::write(
        home.join("cache/discord_profile_state.json"),
        r#"{"description":"old","hash":"oldhash","usageCache":{"fetchedAt":123,"fiveHour":5,"weekly":10,"monthly":15},"updatedAt":"2026-01-01T00:00:00+00:00"}"#,
    )
    .unwrap();

    let (discord_port, discord_rx, discord_handle) = spawn_mock_server(
        1,
        MockReply::ok_json(r#"{"description":"ok"}"#),
    );
    let discord_base = format!("http://127.0.0.1:{discord_port}");
    // Unreachable usage URL forces cache fallback.
    let out = base_command(&home)
        .arg("discord-profile")
        .env("DISCORD_API_BASE", &discord_base)
        .env("OPENCODE_USAGE_URL", "http://127.0.0.1:1/usage")
        .env("OPENCODE_GO_API_KEY", "test-usage-key")
        .env("DISCORD_BOT_TOKEN", "test-discord-token")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let patch = discord_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let body: Value = serde_json::from_str(&patch.body).unwrap();
    let description = body["description"].as_str().unwrap();
    assert!(description.chars().count() <= 400);
    assert!(description.contains("📊 OpenCode Go: 5h 5% / 週 10% / 月 15%"));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("test-usage-key"));
    discord_handle.join().unwrap();
}

#[test]
fn dry_run_truncates_long_description_to_400_chars() {
    let home = temp_dir("truncate");
    let long_model = "x".repeat(450);
    setup_hermes(&home, &long_model, 10_000, false);
    let out = base_command(&home)
        .args(["discord-profile", "--dry-run"])
        .env("OPENCODE_USAGE_URL", "http://127.0.0.1:1/usage")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let description = stdout.split("\n\n--- sources ---").next().unwrap();
    assert_eq!(description.chars().count(), 400);
    assert!(description.ends_with('…'));
}

#[test]
fn dry_run_without_usage_key_omits_usage_line() {
    let home = temp_dir("nousage");
    setup_hermes(&home, "deepseek-v4.1-flash", 42_000, false);
    let out = base_command(&home)
        .args(["discord-profile", "--dry-run"])
        .env("OPENCODE_USAGE_URL", "http://127.0.0.1:1/usage")
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("🧠 deepseek-v4.1-flash · effort low"));
    assert!(stdout.contains("🧩 ctx 22% (43k/200k)"));
    assert!(!stdout.contains("OpenCode Go"));
    assert!(stdout.contains("usage: unavailable (no API key)"));
}

#[test]
fn discord_429_reports_error_without_leaking_token() {
    let home = temp_dir("ratelimit");
    setup_hermes(&home, "deepseek-v4.1-flash", 42_000, false);
    let (discord_port, discord_rx, discord_handle) = spawn_mock_server(
        1,
        MockReply {
            status: 429,
            extra_headers: vec![("Retry-After".to_string(), "3".to_string())],
            body: r#"{"message":"rate limited"}"#.to_string(),
        },
    );
    let out = base_command(&home)
        .arg("discord-profile")
        .env("DISCORD_API_BASE", format!("http://127.0.0.1:{discord_port}"))
        .env("DISCORD_BOT_TOKEN", "super-secret-token-value")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("HTTP 429"));
    assert!(stderr.contains("retry-after: 3s"));
    assert!(!stderr.contains("super-secret-token-value"));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("super-secret-token-value"));
    let _ = discord_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    discord_handle.join().unwrap();
    assert!(!home.join("cache/discord_profile_state.json").exists());
}

#[test]
fn missing_state_db_is_a_clean_error() {
    let home = temp_dir("nodb");
    let out = base_command(&home)
        .args(["discord-profile", "--dry-run"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("error:"));
}
