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
        vec!["service-watch", "--help"],
        vec!["tailnet-forward", "--help"],
        vec!["discord-profile", "--help"],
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

    let run = || {
        Command::new(bin())
            .arg("thread-watch")
            .env("THREAD_ID", "thread-123")
            .env("JOB_ID", "job-999")
            .env("T3_BIN", &t3)
            .env("HERMES_BIN", &hermes)
            .env("STATE_DIR", &state_dir)
            .env("FAKE_T3_JSON", &t3_json)
            .env("FAKE_HERMES_LOG", &hermes_log)
            .output()
            .unwrap()
    };

    let first = run();
    assert!(first.status.success());
    let stdout = String::from_utf8_lossy(&first.stdout);
    assert!(stdout.contains("✅ T3 Code「Rust port」が終了しました（status: completed）"));
    assert!(stdout.contains("https://example.test/thread/abc"));
    assert!(stdout.contains("all done"));
    assert!(!stdout.contains("first\n"));
    assert!(state_dir.join("t3_watch_done_thread-123.marker").exists());
    assert_eq!(fs::read_to_string(&hermes_log).unwrap().trim(), "cron pause job-999");

    let second = run();
    assert!(second.status.success());
    assert!(second.stdout.is_empty());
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
            .env("FAKE_T3_JSON", &t3_json)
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
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(state["healthy"], false);
    assert_eq!(state["http"], "HTTP error: URLError");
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
