use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_muse-ops")
}

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "muse-ops-test-{name}-{}-{nanos}",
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

#[test]
fn help_works_for_root_and_subcommands() {
    for args in [
        vec!["--help"],
        vec!["thread-watch", "--help"],
        vec!["thread-watch-ensure", "--help"],
        vec!["service-watch", "--help"],
        vec!["tailnet-forward", "--help"],
        vec!["secret-drop", "--help"],
        vec!["discord-profile", "--help"],
        vec!["todo", "--help"],
        vec!["event", "--help"],
        vec!["inbox", "--help"],
        vec!["task", "--help"],
        vec!["task", "new", "--help"],
        vec!["task", "list", "--help"],
        vec!["task", "show", "--help"],
        vec!["task", "update", "--help"],
        vec!["task", "note", "--help"],
        vec!["task", "verify", "--help"],
        vec!["task", "touch", "--help"],
        vec!["task", "archive", "--help"],
        vec!["task", "sync", "--help"],
        vec!["task", "migrate", "--help"],
        vec!["error-watch", "--help"],
        vec!["sanitize-check", "--help"],
        vec!["thread-watch-gc", "--help"],
        vec!["verify-thread", "--help"],
        vec!["capacity", "--help"],
        vec!["stats", "--help"],
        vec!["inmu-route", "--help"],
        vec!["inmu-route", "ask", "--help"],
    ] {
        let out = Command::new(bin()).args(&args).output().unwrap();
        assert!(out.status.success(), "args={args:?}");
        assert!(!out.stdout.is_empty(), "args={args:?}");
    }
}

#[test]
fn thread_watch_notifies_once_and_pauses_job() {
    let dir = temp_dir("thread-terminal");
    let state_dir = dir.join("state");
    let t3_json = dir.join("thread.json");
    let hermes_log = dir.join("hermes.log");

    fs::write(
        &t3_json,
        r#"{
            "thread": {
                "status": "completed",
                "title": "Rust port",
                "link": "https://example.test/thread/abc",
                "pendingRequestCount": 0,
                "waitingForInput": false
            },
            "messages": [
                {"role": "user", "text": "do it"},
                {"role": "assistant", "text": "first"},
                {"role": "assistant", "text": "all done"}
            ]
        }"#,
    )
    .unwrap();

    let t3 = dir.join("t3");
    write_executable(
        &t3,
        "#!/bin/sh\ncat \"$FAKE_T3_JSON\"\n",
    );
    let hermes = dir.join("hermes");
    write_executable(
        &hermes,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" > \"$FAKE_HERMES_LOG\"\n",
    );

    let nonexistent_env = dir.join("nonexistent.env");
    let run = || {
        Command::new(bin())
            .arg("thread-watch")
            .env("THREAD_ID", "thread-123")
            .env("JOB_ID", "job-999")
            .env("T3_BIN", &t3)
            .env("HERMES_BIN", &hermes)
            .env("STATE_DIR", &state_dir)
            .env("HERMES_ENV_PATH", &nonexistent_env)
            .env_remove("OPENCODE_GO_API_KEY")
            .env("FAKE_T3_JSON", &t3_json)
            .env("FAKE_HERMES_LOG", &hermes_log)
            .env("MUSE_OPS_EVENTS_FILE", dir.join("events.jsonl"))
            .output()
            .unwrap()
    };

    let first = run();
    assert!(first.status.success());
    // Detection-only: no direct Discord/stdout report; event is persisted instead.
    assert!(first.stdout.is_empty());
    assert!(state_dir.join("t3_watch_done_thread-123.marker").exists());
    assert_eq!(fs::read_to_string(&hermes_log).unwrap().trim(), "cron pause job-999");
    let events_path = dir.join("events.jsonl");
    let event_text = fs::read_to_string(&events_path).unwrap();
    assert_eq!(event_text.lines().count(), 1);
    let event: serde_json::Value = serde_json::from_str(event_text.lines().next().unwrap()).unwrap();
    assert_eq!(event["threadId"], "thread-123");
    assert_eq!(event["title"], "Rust port");
    assert_eq!(event["status"], "completed");
    assert_eq!(event["link"], "https://example.test/thread/abc");
    assert_eq!(event["source"], "watcher");
    assert_eq!(event["watcherSummary"], false);
    assert_eq!(event["state"], "unprocessed");
    assert_eq!(event["injected"], false);
    assert!(event["eventId"].as_str().unwrap().starts_with("evt_"));
    assert_eq!(event["summary"], "all done");

    let second = run();
    assert!(second.status.success());
    assert!(second.stdout.is_empty());
    assert_eq!(fs::read_to_string(&events_path).unwrap().lines().count(), 1);
    assert_eq!(fs::read_to_string(&hermes_log).unwrap().trim(), "cron pause job-999");
}

#[test]
fn thread_watch_is_silent_while_waiting_or_running() {
    let dir = temp_dir("thread-silent");
    let t3 = dir.join("t3");
    write_executable(&t3, "#!/bin/sh\ncat \"$FAKE_T3_JSON\"\n");

    for (name, json) in [
        (
            "waiting",
            r#"{"thread":{"status":"completed","pendingRequestCount":1},"messages":[{"role":"assistant","text":"done"}]}"#,
        ),
        (
            "waiting-input",
            r#"{"thread":{"status":"failed","waitingForInput":true},"messages":[{"role":"assistant","text":"done"}]}"#,
        ),
        (
            "running",
            r#"{"thread":{"status":"running"},"messages":[{"role":"assistant","text":"working"}]}"#,
        ),
        ("malformed", "not json"),
    ] {
        let t3_json = dir.join(format!("{name}.json"));
        fs::write(&t3_json, json).unwrap();
        let state_dir = dir.join(format!("state-{name}"));
        let out = Command::new(bin())
            .arg("thread-watch")
            .env("THREAD_ID", "thread-abc")
            .env("T3_BIN", &t3)
            .env("STATE_DIR", &state_dir)
            .env("HERMES_ENV_PATH", dir.join("nonexistent.env"))
            .env_remove("OPENCODE_GO_API_KEY")
            .env("FAKE_T3_JSON", &t3_json)
            .env("MUSE_OPS_EVENTS_FILE", dir.join("events.jsonl"))
            .output()
            .unwrap();
        assert!(out.status.success(), "case={name}");
        assert!(out.stdout.is_empty(), "case={name}: {}", String::from_utf8_lossy(&out.stdout));
        assert!(!state_dir.join("t3_watch_done_thread-abc.marker").exists());
    }
}

#[test]
fn thread_watch_without_thread_id_is_silent_success() {
    let out = Command::new(bin())
        .arg("thread-watch")
        .env_remove("THREAD_ID")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
}

#[test]
fn thread_watch_resolves_t3_from_path_and_accepts_cli_overrides() {
    let dir = temp_dir("thread-path-cli");
    let bin_dir = dir.join("bin");
    let hermes_home = dir.join("custom-hermes");
    fs::create_dir_all(&bin_dir).unwrap();
    let t3_json = dir.join("thread.json");
    fs::write(
        &t3_json,
        r#"{"thread":{"status":"completed","title":"Path test"},"messages":[{"role":"assistant","text":"ok"}]}"#,
    )
    .unwrap();
    write_executable(&bin_dir.join("t3"), "#!/bin/sh\ncat \"$FAKE_T3_JSON\"\n");

    let path = format!(
        "{}:{}",
        bin_dir.to_string_lossy(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = Command::new(bin())
        .args([
            "thread-watch",
            "--thread-id",
            "cli-thread-1",
            "--hermes-home",
            hermes_home.to_str().unwrap(),
        ])
        .env("PATH", &path)
        .env("MUSE_OPS_EVENTS_FILE", dir.join("events.jsonl"))
        .env("HOME", &dir)
        .env_remove("T3_BIN")
        .env_remove("THREAD_ID")
        .env_remove("STATE_DIR")
        .env_remove("OPENCODE_GO_API_KEY")
        .env("HERMES_ENV_PATH", dir.join("nonexistent.env"))
        .env("FAKE_T3_JSON", &t3_json)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
    assert!(hermes_home
        .join("cache/t3_watch_done_cli-thread-1.marker")
        .exists());
    let events = fs::read_to_string(dir.join("events.jsonl")).unwrap();
    let event: serde_json::Value = serde_json::from_str(events.lines().next().unwrap()).unwrap();
    assert_eq!(event["threadId"], "cli-thread-1");
    assert_eq!(event["title"], "Path test");
}

fn spawn_health_server(requests: usize) -> (u16, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        for _ in 0..requests {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK",
            );
            let _ = stream.flush();
        }
    });
    (port, handle)
}

#[test]
fn service_watch_reports_only_transitions() {
    let dir = temp_dir("service");
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let active_file = dir.join("active");
    fs::write(&active_file, "active").unwrap();
    let systemctl = bin_dir.join("systemctl");
    write_executable(
        &systemctl,
        "#!/bin/sh\ncat \"$FAKE_ACTIVE_FILE\"\n",
    );
    let state_path = dir.join("nested/state.json");
    let (port, server) = spawn_health_server(4);
    let path = format!(
        "{}:{}",
        bin_dir.to_string_lossy(),
        std::env::var("PATH").unwrap_or_default()
    );

    let run = || {
        Command::new(bin())
            .arg("service-watch")
            .env("PATH", &path)
            .env("T3_SERVICE_NAME", "t3code.service")
            .env("T3_HEALTH_URL", format!("http://127.0.0.1:{port}/"))
            .env("STATE_PATH", &state_path)
            .env("FAKE_ACTIVE_FILE", &active_file)
            .output()
            .unwrap()
    };

    // healthy first observation: silent, state written
    let out = run();
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(state["healthy"], true);
    assert_eq!(state["service"], "active");
    assert_eq!(state["http"], "HTTP 200");
    assert!(state["checkedAt"].as_str().unwrap().ends_with("+00:00"));

    // down transition: notify
    fs::write(&active_file, "inactive").unwrap();
    let out = run();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("⚠️ T3 Code がダウンしています"));
    assert!(stdout.contains("service=inactive / HTTP 200"));
    assert!(stdout.contains("systemctl --user status t3code.service"));
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(state["healthy"], false);

    // still down: silent
    let out = run();
    assert!(out.status.success());
    assert!(out.stdout.is_empty());

    // recovery: notify
    fs::write(&active_file, "active").unwrap();
    let out = run();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("✅ T3 Code が復旧しました"));
    assert!(stdout.contains("service=active / HTTP 200"));

    server.join().unwrap();
}

#[test]
fn service_watch_unreachable_health_is_down() {
    let dir = temp_dir("service-down");
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    write_executable(
        &bin_dir.join("systemctl"),
        "#!/bin/sh\necho active\n",
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let state_path = dir.join("state.json");
    let path = format!(
        "{}:{}",
        bin_dir.to_string_lossy(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = Command::new(bin())
        .arg("service-watch")
        .env("PATH", &path)
        .env("T3_HEALTH_URL", format!("http://127.0.0.1:{port}/"))
        .env("STATE_PATH", &state_path)
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("⚠️ T3 Code がダウンしています"));
    assert!(stdout.contains(&format!("ss -ltnp | grep {port}")));
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(state["healthy"], false);
    assert_eq!(state["http"], "HTTP error: URLError");
}

#[test]
fn service_watch_cli_overrides_take_precedence() {
    let dir = temp_dir("service-cli");
    let systemctl = dir.join("fake-systemctl");
    write_executable(&systemctl, "#!/bin/sh\necho inactive\n");
    let state_dir = dir.join("custom-state");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let out = Command::new(bin())
        .args([
            "service-watch",
            "--service-name",
            "custom.service",
            "--health-url",
            &format!("http://127.0.0.1:{port}/health"),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--systemctl-bin",
            systemctl.to_str().unwrap(),
        ])
        .env("T3_SERVICE_NAME", "ignored.service")
        .env_remove("STATE_PATH")
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("systemctl --user status custom.service"));
    assert!(stdout.contains(&format!("ss -ltnp | grep {port}")));
    assert!(state_dir.join("t3_service_watch_state.json").exists());
}

#[test]
fn tailnet_forward_requires_listen_hosts() {
    let out = Command::new(bin())
        .arg("tailnet-forward")
        .env_remove("FORWARD_LISTEN_HOSTS")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("FORWARD_LISTEN_HOSTS is required"));
}

#[test]
fn tailnet_forward_relays_tcp_to_target() {
    // Forwarder preserves the port number: listen on a separate loopback
    // address with the same port that the target listens on.
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = target.local_addr().unwrap().port();
    let target_handle = thread::spawn(move || {
        let (mut stream, _) = target.accept().unwrap();
        let mut buf = [0u8; 5];
        stream.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello");
        stream.write_all(b"world").unwrap();
    });

    let mut child = Command::new(bin())
        .arg("tailnet-forward")
        .env("FORWARD_LISTEN_HOSTS", "127.0.0.2")
        .env("FORWARD_PORTS", port.to_string())
        .env("FORWARD_TARGET_HOST", "127.0.0.1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line.trim(), format!("listening on 127.0.0.2:{port}"));

    let mut stream = TcpStream::connect(("127.0.0.2", port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    stream.write_all(b"hello").unwrap();
    let mut buf = [0u8; 5];
    stream.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"world");

    let _ = child.kill();
    let _ = child.wait();
    target_handle.join().unwrap();
}

fn spawn_chat_mock_server(
    status: u16,
    body: String,
    delay: Duration,
) -> (u16, std::sync::mpsc::Receiver<String>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_length = 0usize;
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let head = String::from_utf8_lossy(&buf[..pos]);
                                for line in head.lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.eq_ignore_ascii_case("content-length") {
                                            content_length = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(start) = header_end {
                            if buf.len() >= start + content_length {
                                break;
                            }
                        }
                    }
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
            if !delay.is_zero() {
                thread::sleep(delay);
            }
            let reason = if status == 200 { "OK" } else { "Error" };
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });
    (port, rx, handle)
}

#[test]
fn thread_watch_summarizes_with_deepseek_and_keeps_header_marker_and_pause() {
    let dir = temp_dir("thread-summary-ok");
    let state_dir = dir.join("state");
    let t3_json = dir.join("thread.json");
    let hermes_log = dir.join("hermes.log");
    fs::write(
        &t3_json,
        r#"{
            "thread": {
                "status": "completed",
                "title": "Summary Task",
                "link": "https://example.test/thread/sum1",
                "pendingRequestCount": 0,
                "waitingForInput": false
            },
            "messages": [
                {"role": "assistant", "text": "Verbose raw log output that should be summarized cleanly."}
            ]
        }"#, 
    )
    .unwrap();
    let t3 = dir.join("t3");
    write_executable(&t3, "#!/bin/sh\ncat \"$FAKE_T3_JSON\"\n");
    let hermes = dir.join("hermes");
    write_executable(&hermes, "#!/bin/sh\nprintf '%s\\n' \"$*\" > \"$FAKE_HERMES_LOG\"\n");

    let reply = serde_json::json!({
        "choices": [{"message": {"content": "- 実施: 要約機能を実装\n- 結果: テスト全PASS\n- 注意点: なし"}}]
    })
    .to_string();
    let (port, rx, handle) = spawn_chat_mock_server(200, reply, Duration::ZERO);

    let out = Command::new(bin())
        .args([
            "thread-watch",
            "--summarize",
            "--summarize-url",
            &format!("http://127.0.0.1:{port}/chat/completions"),
            "--summary-model",
            "deepseek-v4.1-flash",
        ])
        .env("THREAD_ID", "thread-sum-1")
        .env("JOB_ID", "job-sum-1")
        .env("T3_BIN", &t3)
        .env("HERMES_BIN", &hermes)
        .env("STATE_DIR", &state_dir)
        .env("OPENCODE_GO_API_KEY", "secret-summary-key-123")
        .env("FAKE_T3_JSON", &t3_json)
        .env("FAKE_HERMES_LOG", &hermes_log)
        .env("MUSE_OPS_EVENTS_FILE", dir.join("events.jsonl"))
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.is_empty());
    assert!(!stderr.contains("secret-summary-key-123"));
    let events = fs::read_to_string(dir.join("events.jsonl")).unwrap();
    let event: serde_json::Value = serde_json::from_str(events.lines().next().unwrap()).unwrap();
    assert_eq!(event["threadId"], "thread-sum-1");
    assert_eq!(event["title"], "Summary Task");
    assert_eq!(event["watcherSummary"], true);
    assert_eq!(event["source"], "watcher");
    assert!(event["summary"].as_str().unwrap().contains("- 実施: 要約機能を実装"));
    assert!(!event["summary"].as_str().unwrap().contains("Verbose raw log output"));
    assert!(!stdout.contains("secret-summary-key-123"));
    assert!(state_dir.join("t3_watch_done_thread-sum-1.marker").exists());
    assert_eq!(fs::read_to_string(&hermes_log).unwrap().trim(), "cron pause job-sum-1");

    let req = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let req_lower = req.to_ascii_lowercase();
    assert!(req_lower.contains("authorization: bearer secret-summary-key-123"));
    assert!(req_lower.contains("x-opencode-session: muse-ops-watch-"));
    assert!(req.contains("deepseek-v4.1-flash"));
    handle.join().unwrap();
}

#[test]
fn thread_watch_falls_back_to_1200_chars_on_api_error_timeout_and_missing_key() {
    let dir = temp_dir("thread-summary-fallback");
    let long_raw = "あ".repeat(1500);
    let t3_json = dir.join("thread.json");
    fs::write(
        &t3_json,
        serde_json::json!({
            "thread": {"status": "completed", "title": "Fallback Task"},
            "messages": [{"role": "assistant", "text": long_raw}]
        })
        .to_string(),
    )
    .unwrap();
    let t3 = dir.join("t3");
    write_executable(&t3, "#!/bin/sh\ncat \"$FAKE_T3_JSON\"\n");

    // 1) HTTP 500 error fallback (and no secret leak)
    let (err_port, _rx1, h1) = spawn_chat_mock_server(500, r#"{"error":"boom"}"#.to_string(), Duration::ZERO);
    let state1 = dir.join("state-err");
    let out1 = Command::new(bin())
        .args([
            "thread-watch",
            "--summarize",
            "--summarize-url",
            &format!("http://127.0.0.1:{err_port}/chat/completions"),
        ])
        .env("THREAD_ID", "tid-err")
        .env("T3_BIN", &t3)
        .env("STATE_DIR", &state1)
        .env("OPENCODE_GO_API_KEY", "super-secret-err-key")
        .env("FAKE_T3_JSON", &t3_json)
        .env("MUSE_OPS_EVENTS_FILE", dir.join("events.jsonl"))
        .output()
        .unwrap();
    assert!(out1.status.success());
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    let stderr1 = String::from_utf8_lossy(&out1.stderr);
    assert!(stdout1.is_empty());
    assert!(!stderr1.contains("super-secret-err-key"));
    let events1 = fs::read_to_string(dir.join("events.jsonl")).unwrap();
    let event1: serde_json::Value = serde_json::from_str(events1.lines().next().unwrap()).unwrap();
    assert_eq!(event1["threadId"], "tid-err");
    assert_eq!(event1["watcherSummary"], false);
    let summary1 = event1["summary"].as_str().unwrap();
    assert!(summary1.contains("…（続きはスレッド参照）"));
    assert_eq!(summary1.lines().next().unwrap().chars().count(), 1200);
    h1.join().unwrap();

    // 2) Timeout fallback
    let (slow_port, _rx2, h2) = spawn_chat_mock_server(200, r#"{"choices":[]}"#.to_string(), Duration::from_secs(2));
    let state2 = dir.join("state-timeout");
    let out2 = Command::new(bin())
        .args([
            "thread-watch",
            "--summarize",
            "--summarize-url",
            &format!("http://127.0.0.1:{slow_port}/chat/completions"),
            "--summary-timeout-secs",
            "1",
        ])
        .env("THREAD_ID", "tid-timeout")
        .env("T3_BIN", &t3)
        .env("STATE_DIR", &state2)
        .env("OPENCODE_GO_API_KEY", "super-secret-timeout-key")
        .env("FAKE_T3_JSON", &t3_json)
        .env("MUSE_OPS_EVENTS_FILE", dir.join("events.jsonl"))
        .output()
        .unwrap();
    assert!(out2.status.success());
    assert!(out2.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&out2.stderr).contains("super-secret-timeout-key"));
    let events2 = fs::read_to_string(dir.join("events.jsonl")).unwrap();
    let event2: serde_json::Value = serde_json::from_str(events2.lines().nth(1).unwrap()).unwrap();
    assert_eq!(event2["threadId"], "tid-timeout");
    assert!(event2["summary"].as_str().unwrap().contains("…（続きはスレッド参照）"));
    let _ = h2.join();

    // 3) Missing key fallback
    let state3 = dir.join("state-nokey");
    let out3 = Command::new(bin())
        .args(["thread-watch", "--summarize"])
        .env("THREAD_ID", "tid-nokey")
        .env("T3_BIN", &t3)
        .env("STATE_DIR", &state3)
        .env("HERMES_ENV_PATH", dir.join("missing.env"))
        .env_remove("OPENCODE_GO_API_KEY")
        .env("FAKE_T3_JSON", &t3_json)
        .env("MUSE_OPS_EVENTS_FILE", dir.join("events.jsonl"))
        .output()
        .unwrap();
    assert!(out3.status.success());
    assert!(out3.stdout.is_empty());
    let events3 = fs::read_to_string(dir.join("events.jsonl")).unwrap();
    let event3: serde_json::Value = serde_json::from_str(events3.lines().nth(2).unwrap()).unwrap();
    assert_eq!(event3["threadId"], "tid-nokey");
    assert_eq!(event3["watcherSummary"], false);
    assert!(event3["summary"].as_str().unwrap().contains("…（続きはスレッド参照）"));
}

#[test]
fn thread_watch_ensure_creates_dedupes_and_rearms_paused_job() {
    let dir = temp_dir("thread-ensure");
    let hermes_home = dir.join("hermes");
    let cron_dir = hermes_home.join("cron");
    let cache_dir = hermes_home.join("cache");
    fs::create_dir_all(&cron_dir).unwrap();
    fs::create_dir_all(&cache_dir).unwrap();
    let jobs_json = cron_dir.join("jobs.json");
    fs::write(&jobs_json, r#"{"jobs":[]}"#.as_bytes()).unwrap();

    let hermes_log = dir.join("hermes.log");
    let hermes = dir.join("fake-hermes");
    write_executable(
        &hermes,
        r#"#!/bin/sh
printf '%s
' "$*" >> "$FAKE_HERMES_LOG"
if [ "$1" = "cron" ] && [ "$2" = "create" ]; then
  echo "Created job ID: deadbeef1234"
fi
"#,
    );

    // 1) Create new watcher
    let out1 = Command::new(bin())
        .args([
            "thread-watch-ensure",
            "--thread-id",
            "mcp:launch:test-ensure-1",
            "--title",
            "Ensure Test",
            "--deliver",
            "discord:12345",
            "--hermes-home",
            hermes_home.to_str().unwrap(),
            "--hermes-bin",
            hermes.to_str().unwrap(),
        ])
        .env("FAKE_HERMES_LOG", &hermes_log)
        .output()
        .unwrap();
    assert!(out1.status.success(), "{}", String::from_utf8_lossy(&out1.stderr));
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    assert!(stdout1.contains("created job deadbeef1234"));
    let log1 = fs::read_to_string(&hermes_log).unwrap();
    assert!(log1.contains("cron create every 1m"));
    assert!(log1.contains("--repeat 1440"));
    assert!(log1.contains("--deliver discord:12345"));

    // Find generated script and verify JOB_ID was written
    let script_name = fs::read_dir(hermes_home.join("scripts"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .find(|n| n.starts_with("t3_watch_auto_"))
        .unwrap();
    let script_content = fs::read_to_string(hermes_home.join("scripts").join(&script_name)).unwrap();
    assert!(script_content.contains("THREAD_ID='mcp:launch:test-ensure-1'"));
    assert!(script_content.contains("JOB_ID='deadbeef1234'"));

    // 2) Simulate existing paused job + marker, then call with --rearm
    fs::write(
        &jobs_json,
        serde_json::json!({
            "jobs": [{
                "id": "deadbeef1234",
                "name": "t3-watch-ensure-test",
                "script": script_name,
                "enabled": false,
                "state": "paused",
                "schedule_display": "every 5m",
                "repeat": {"times": 288},
                "deliver": "discord:12345"
            }]
        })
        .to_string(),
    )
    .unwrap();
    let marker = cache_dir.join("t3_watch_done_mcp:launch:test-ensure-1.marker");
    fs::write(&marker, "completed\n").unwrap();
    fs::write(&hermes_log, "").unwrap();

    let out2 = Command::new(bin())
        .args([
            "thread-watch-ensure",
            "--thread-id",
            "mcp:launch:test-ensure-1",
            "--rearm",
            "--hermes-home",
            hermes_home.to_str().unwrap(),
            "--hermes-bin",
            hermes.to_str().unwrap(),
        ])
        .env("FAKE_HERMES_LOG", &hermes_log)
        .output()
        .unwrap();
    assert!(out2.status.success(), "{}", String::from_utf8_lossy(&out2.stderr));
    assert!(!marker.exists());
    let log2 = fs::read_to_string(&hermes_log).unwrap();
    assert!(log2.contains("cron edit deadbeef1234 --schedule every 1m --repeat 1440"));
    assert!(log2.contains("cron resume deadbeef1234"));
    assert!(!log2.contains("cron create"));
}
