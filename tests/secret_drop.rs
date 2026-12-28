use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use url::Url;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_muse-ops")
}

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "muse-ops-secret-drop-test-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn enabled_features_file(home: &Path) -> PathBuf {
    let path = home.join("features.json");
    fs::write(
        &path,
        r#"{"version":1,"profile":"custom","features":{"secret_drop":true}}"#,
    )
    .unwrap();
    path
}

struct Server {
    child: Child,
    url: Url,
    token: String,
    startup_lines: Vec<String>,
    _line_rx: mpsc::Receiver<String>,
    line_thread: Option<thread::JoinHandle<Vec<String>>>,
    err_thread: Option<thread::JoinHandle<String>>,
}

struct Finished {
    success: bool,
    stdout: String,
    stderr: String,
}

impl Server {
    fn start(home: &Path, extra_args: &[&str]) -> Self {
        let hermes_home = home.join("hermes");
        let features_file = enabled_features_file(home);
        let mut cmd = Command::new(bin());
        cmd.arg("secret-drop")
            .args(extra_args)
            .env("HOME", home)
            .env("HERMES_HOME", &hermes_home)
            .env("MUSE_OPS_FEATURES_FILE", &features_file)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn muse-ops secret-drop");
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, rx) = mpsc::channel::<String>();
        let line_thread = thread::spawn(move || {
            let mut all = Vec::new();
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(l) => {
                        let _ = tx.send(l.clone());
                        all.push(l);
                    }
                    Err(_) => break,
                }
            }
            all
        });
        let err_thread = thread::spawn(move || {
            let mut s = String::new();
            let mut reader = BufReader::new(stderr);
            let _ = reader.read_to_string(&mut s);
            s
        });

        let mut startup_lines = Vec::new();
        let mut url = None;
        let deadline = Instant::now() + Duration::from_secs(10);
        while url.is_none() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for startup URL");
            let line = rx.recv_timeout(remaining).unwrap_or_else(|_| {
                panic!("secret-drop exited before printing URL: {startup_lines:?}")
            });
            if let Some(rest) = line.strip_prefix("secret-drop url: ") {
                url = Some(Url::parse(rest.trim()).expect("valid startup URL"));
            }
            startup_lines.push(line);
        }
        let url = url.unwrap();
        let token = url
            .path()
            .strip_prefix("/s/")
            .expect("URL path /s/<token>")
            .to_string();
        Self {
            child,
            url,
            token,
            startup_lines,
            _line_rx: rx,
            line_thread: Some(line_thread),
            err_thread: Some(err_thread),
        }
    }

    fn port(&self) -> u16 {
        self.url.port().expect("explicit port in URL")
    }

    fn path(&self) -> String {
        self.url.path().to_string()
    }

    fn finish(mut self) -> Finished {
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(st) = self.child.try_wait().unwrap() {
                break st;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("secret-drop did not exit in time");
            }
            thread::sleep(Duration::from_millis(20));
        };
        let lines = self.line_thread.take().unwrap().join().unwrap();
        let all_stdout = if lines.is_empty() {
            String::new()
        } else {
            lines.join("\n") + "\n"
        };
        let stderr = self.err_thread.take().unwrap().join().unwrap();
        Finished {
            success: status.success(),
            stdout: all_stdout,
            stderr,
        }
    }

    fn kill(mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(t) = self.line_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.err_thread.take() {
            t.join().unwrap_or_default()
        } else {
            String::new()
        }
    }
}

#[derive(Debug)]
struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn raw_request(port: u16, raw: &[u8]) -> std::io::Result<Response> {
    let addr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(raw)?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes)?;
    let split = bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response has header/body separator");
    let head = String::from_utf8_lossy(&bytes[..split]).to_string();
    let body = String::from_utf8_lossy(&bytes[split + 4..]).to_string();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    Ok(Response {
        status,
        headers,
        body,
    })
}

fn get_req(port: u16, host: Option<&str>, path: &str) -> std::io::Result<Response> {
    let mut raw = format!("GET {path} HTTP/1.1\r\n");
    if let Some(h) = host {
        raw.push_str(&format!("Host: {h}\r\n"));
    }
    raw.push_str("\r\n");
    raw_request(port, raw.as_bytes())
}

fn post_req(port: u16, path: &str, content_type: &str, body: &str) -> std::io::Result<Response> {
    let host = format!("127.0.0.1:{port}");
    let raw = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    raw_request(port, raw.as_bytes())
}

fn form_body(identifier: &str, password: &str) -> String {
    let enc = |s: &str| -> String {
        let mut out = String::new();
        for b in s.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(b as char)
                }
                _ => out.push_str(&format!("%{b:02X}")),
            }
        }
        out
    };
    format!("identifier={}&password={}", enc(identifier), enc(password))
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn assert_tree_has_no_bytes(root: &Path, needles: &[&str]) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let bytes = fs::read(&path).unwrap_or_default();
                for needle in needles {
                    assert!(
                        !bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                        "found forbidden bytes in {}",
                        path.display()
                    );
                }
            }
        }
    }
}

#[test]
fn end_to_end_form_post_saves_to_vault_and_leaks_nothing() {
    let home = temp_dir("e2e");
    let hermes_home = home.join("hermes");
    let identifier = "dummy-user@example.test";
    let password = "DUMMY-PIXAI-PASSWORD-7f3c9a1e";

    let server = Server::start(
        &home,
        &[
            "--site",
            "https://pixai.art/login",
            "--label",
            "PixAI",
            "--ttl",
            "15",
            "--port",
            "0",
        ],
    );
    assert!(server.url.as_str().starts_with("http://127.0.0.1:"));
    assert_eq!(server.token.len(), 43);
    assert!(
        server
            .token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    );
    let startup = server.startup_lines.join("\n");
    assert!(startup.contains("site: https://pixai.art"));
    assert!(startup.contains("label: PixAI"));
    assert!(!startup.contains(password));
    assert!(!startup.contains(identifier));

    let port = server.port();
    let host = format!("127.0.0.1:{port}");
    let path = server.path();

    // Secrets are not present in the live process argv or environment either.
    #[cfg(target_os = "linux")]
    {
        let pid = server.child.id();
        let cmdline = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let environ = fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
        for needle in [password, identifier] {
            assert!(
                !cmdline
                    .windows(needle.len())
                    .any(|w| w == needle.as_bytes())
            );
            assert!(
                !environ
                    .windows(needle.len())
                    .any(|w| w == needle.as_bytes())
            );
        }
    }

    // GET form: headers + Japanese form, no external assets.
    let form = get_req(port, Some(&host), &path).unwrap();
    assert_eq!(form.status, 200, "{form:?}");
    let cache = form.header("cache-control").unwrap_or("");
    assert!(cache.contains("no-store"), "cache-control={cache}");
    let csp = form.header("content-security-policy").unwrap_or("");
    assert!(csp.contains("default-src 'none'"), "csp={csp}");
    assert!(csp.contains("style-src 'unsafe-inline'"), "csp={csp}");
    assert!(csp.contains("form-action 'self'"), "csp={csp}");
    assert_eq!(form.header("x-frame-options"), Some("DENY"));
    assert_eq!(form.header("referrer-policy"), Some("no-referrer"));
    assert_eq!(form.header("x-content-type-options"), Some("nosniff"));
    assert!(form.body.contains("lang=\"ja\""));
    assert!(form.body.contains("type=\"password\""));
    assert!(form.body.contains("name=\"identifier\""));
    assert!(form.body.contains("保存"));
    assert!(form.body.contains("PixAI"));
    assert!(!form.body.contains("<script"));
    assert!(!form.body.contains("src="));
    assert!(!form.body.contains(&server.token));
    assert!(!form.body.contains(password));
    assert!(!form.body.contains(identifier));

    // POST credentials.
    let body = form_body(identifier, password);
    let post = post_req(port, &path, "application/x-www-form-urlencoded", &body).unwrap();
    assert_eq!(post.status, 200, "{post:?}");
    assert!(
        post.body.contains("保存しました（handle: vault_"),
        "{}",
        post.body
    );
    let handle = post
        .body
        .split("handle: ")
        .nth(1)
        .unwrap()
        .split('）')
        .next()
        .unwrap()
        .to_string();
    assert_eq!(handle.len(), "vault_".len() + 12);
    assert!(
        handle
            .trim_start_matches("vault_")
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
    );
    assert!(!post.body.contains(password));
    assert!(!post.body.contains(identifier));
    assert!(!post.body.contains(&server.token));

    let finished = server.finish();
    assert!(finished.success, "stderr={}", finished.stderr);
    assert!(finished.stderr.is_empty(), "stderr={}", finished.stderr);
    assert!(!finished.stdout.contains(password));
    assert!(!finished.stdout.contains(identifier));
    let handle_lines: Vec<&str> = finished
        .stdout
        .lines()
        .filter(|l| l.starts_with("vault_"))
        .collect();
    assert_eq!(handle_lines, vec![handle.as_str()]);
    assert_eq!(finished.stdout.lines().last(), Some(handle.as_str()));

    // Vault files: correct location, private modes, encrypted content only.
    let vault_dir = hermes_home.join("vault");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = fs::metadata(&vault_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        for name in ["vault.key", "vault.json.enc"] {
            let mode = fs::metadata(vault_dir.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "{name} mode");
        }
    }
    let mut file_names: Vec<String> = fs::read_dir(&vault_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    file_names.sort();
    assert_eq!(
        file_names,
        vec![
            ".vault.lock".to_string(),
            "vault.json.enc".to_string(),
            "vault.key".to_string()
        ]
    );
    let vault_bytes = fs::read(vault_dir.join("vault.json.enc")).unwrap();
    assert!(
        !vault_bytes
            .windows(password.len())
            .any(|w| w == password.as_bytes())
    );
    assert!(
        !vault_bytes
            .windows(identifier.len())
            .any(|w| w == identifier.as_bytes())
    );
    // No plaintext secret anywhere in the generated tree (no logs/temp files).
    assert_tree_has_no_bytes(&home, &[password, identifier]);

    // Reusing the one-time URL after success is rejected (process exited).
    let reuse = post_req(port, &path, "application/x-www-form-urlencoded", &body);
    assert!(
        reuse.is_err(),
        "reused token unexpectedly answered: {reuse:?}"
    );

    // Real Hermes CLI compatibility (if hermes is installed on this host).
    if let Some(hermes) = find_on_path("hermes") {
        let out = Command::new(hermes)
            .args(["vault", "list"])
            .env("HOME", &home)
            .env("HERMES_HOME", &hermes_home)
            .env("COLUMNS", "200")
            .output()
            .expect("run hermes vault list");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "hermes vault list failed: stdout={stdout} stderr={stderr}"
        );
        assert!(stdout.contains(&handle), "handle missing: {stdout}");
        assert!(stdout.contains("PixAI"), "label missing: {stdout}");
        assert!(
            stdout.contains("https://pixai.art"),
            "origin missing: {stdout}"
        );
        assert!(!stdout.contains(password), "password leaked: {stdout}");
        assert!(!stderr.contains(password), "password leaked: {stderr}");

        // Clean up like `hermes vault rm <handle>` would.
        let rm = Command::new("hermes")
            .args(["vault", "rm", &handle])
            .env("HOME", &home)
            .env("HERMES_HOME", &hermes_home)
            .env("COLUMNS", "200")
            .output()
            .expect("run hermes vault rm");
        assert!(rm.status.success());
        let list_after = Command::new("hermes")
            .args(["vault", "list"])
            .env("HOME", &home)
            .env("HERMES_HOME", &hermes_home)
            .env("COLUMNS", "200")
            .output()
            .expect("run hermes vault list after rm");
        let stdout_after = String::from_utf8_lossy(&list_after.stdout);
        assert!(!stdout_after.contains(&handle), "{stdout_after}");
    }

    let _ = fs::remove_dir_all(home);
}

#[test]
fn invalid_inputs_are_rejected_without_consuming_token() {
    let home = temp_dir("reject");
    let mut server = Server::start(
        &home,
        &[
            "--site",
            "https://pixai.art",
            "--label",
            "PixAI",
            "--ttl",
            "20",
            "--port",
            "0",
        ],
    );
    let port = server.port();
    let host = format!("127.0.0.1:{port}");
    let path = server.path();
    let wrong_path = format!("/s/{}", "A".repeat(43));
    let mut altered = server.token.clone();
    altered.pop();
    altered.push(if altered.ends_with('A') { 'B' } else { 'A' });
    let altered_path = format!("/s/{altered}");
    let secret = "DUMMY-REJECT-PASS-1234";
    let body = form_body("dummy@example.test", secret);

    // Host header allow-list.
    assert_eq!(
        get_req(port, Some("evil.example:80"), &path)
            .unwrap()
            .status,
        400
    );
    assert_eq!(get_req(port, None, &path).unwrap().status, 400);
    assert_eq!(
        get_req(port, Some(&format!("127.0.0.1:{}", port + 1)), &path)
            .unwrap()
            .status,
        400
    );

    // Invalid token (wrong, altered, or missing) is rejected.
    assert_eq!(get_req(port, Some(&host), &wrong_path).unwrap().status, 403);
    assert_eq!(
        get_req(port, Some(&host), &altered_path).unwrap().status,
        403
    );
    assert_eq!(get_req(port, Some(&host), "/").unwrap().status, 404);
    let wrong_post = post_req(
        port,
        &wrong_path,
        "application/x-www-form-urlencoded",
        &body,
    )
    .unwrap();
    assert_eq!(wrong_post.status, 403);
    assert!(!wrong_post.body.contains(secret));

    // Valid token still works after rejected attempts.
    assert_eq!(get_req(port, Some(&host), &path).unwrap().status, 200);

    // Method / headers / body validation.
    let put_raw = format!("PUT {path} HTTP/1.1\r\nHost: {host}\r\n\r\n");
    assert_eq!(raw_request(port, put_raw.as_bytes()).unwrap().status, 405);
    let ct = post_req(port, &path, "text/plain", &body).unwrap();
    assert_eq!(ct.status, 415);
    let no_len = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/x-www-form-urlencoded\r\n\r\n"
    );
    assert_eq!(raw_request(port, no_len.as_bytes()).unwrap().status, 411);
    let chunked = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/x-www-form-urlencoded\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
    );
    assert_eq!(raw_request(port, chunked.as_bytes()).unwrap().status, 400);
    let empty_pw = post_req(
        port,
        &path,
        "application/x-www-form-urlencoded",
        "identifier=dummy&password=",
    )
    .unwrap();
    assert_eq!(empty_pw.status, 400);
    let empty_id = post_req(
        port,
        &path,
        "application/x-www-form-urlencoded",
        "password=dummy",
    )
    .unwrap();
    assert_eq!(empty_id.status, 400);
    let bad_pct = post_req(
        port,
        &path,
        "application/x-www-form-urlencoded",
        "identifier=dummy&password=%ZZ",
    )
    .unwrap();
    assert_eq!(bad_pct.status, 400);
    let too_big = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n",
        64 * 1024 + 1
    );
    let big = raw_request(port, too_big.as_bytes()).unwrap();
    assert_eq!(big.status, 413);
    assert!(!big.body.contains(secret));

    // None of the rejected requests consumed the token; valid form still served.
    let still = get_req(port, Some(&host), &path).unwrap();
    assert_eq!(still.status, 200);
    assert!(!still.body.contains(secret));
    assert!(server.child.try_wait().unwrap().is_none());

    let stderr = server.kill();
    assert!(!stderr.contains(secret));
    let _ = fs::remove_dir_all(home);
}

#[test]
fn ttl_expiry_ends_server_and_rejects_requests() {
    let home = temp_dir("ttl");
    let server = Server::start(
        &home,
        &[
            "--site",
            "https://pixai.art",
            "--label",
            "PixAI",
            "--ttl",
            "1",
            "--port",
            "0",
        ],
    );
    let port = server.port();
    let path = server.path();
    let host = format!("127.0.0.1:{port}");
    assert_eq!(get_req(port, Some(&host), &path).unwrap().status, 200);

    thread::sleep(Duration::from_millis(1300));
    let finished = server.finish();
    assert!(!finished.success);
    assert!(
        finished.stderr.contains("TTL expired"),
        "stderr={}",
        finished.stderr
    );
    assert!(!finished.stdout.contains("vault_"));
    let refused = get_req(port, Some(&host), &path);
    assert!(
        refused.is_err(),
        "server should be gone after TTL: {refused:?}"
    );

    // No vault files should have been created without a submission.
    assert!(
        !home
            .join("hermes")
            .join("vault")
            .join("vault.json.enc")
            .exists()
    );
    let _ = fs::remove_dir_all(home);
}

#[test]
fn vault_save_failure_reports_reason_without_secret_and_consumes_token() {
    let home = temp_dir("save-fail");
    let hermes_home = home.join("hermes");
    let identifier = "dummy-fail@example.test";
    let password = "DUMMY-FAIL-PASSWORD-5678";
    let server = Server::start(
        &home,
        &[
            "--site",
            "https://pixai.art",
            "--label",
            "PixAI",
            "--ttl",
            "15",
            "--port",
            "0",
        ],
    );
    // Break the vault after startup (preflight passed) so the POST fails at save time.
    let vault_dir = hermes_home.join("vault");
    fs::create_dir_all(&vault_dir).unwrap();
    fs::write(vault_dir.join("vault.key"), "not-a-valid-fernet-key").unwrap();

    let port = server.port();
    let path = server.path();
    let body = form_body(identifier, password);
    let resp = post_req(port, &path, "application/x-www-form-urlencoded", &body).unwrap();
    assert_eq!(resp.status, 500, "{resp:?}");
    assert!(resp.body.contains("保存に失敗しました"), "{}", resp.body);
    assert!(resp.body.contains("vault.key"), "{}", resp.body);
    assert!(!resp.body.contains(password));
    assert!(!resp.body.contains(identifier));
    assert!(!resp.body.contains(&server.token));

    let finished = server.finish();
    assert!(!finished.success);
    assert!(
        finished.stderr.contains("save failed"),
        "{}",
        finished.stderr
    );
    assert!(!finished.stdout.contains(password));
    assert!(!finished.stdout.contains(identifier));
    assert!(!finished.stderr.contains(password));
    assert!(!finished.stderr.contains(identifier));
    assert!(!finished.stdout.contains("vault_"));
    assert!(!vault_dir.join("vault.json.enc").exists());
    let _ = fs::remove_dir_all(home);
}

#[test]
fn bind_and_argument_validation_rejects_unsafe_targets() {
    let home = temp_dir("bind");
    let lan_ip = format!("{}.{}.{}.{}", 192, 168, 1, 20);
    for (args, expect) in [
        (
            vec![
                "secret-drop",
                "--site",
                "https://pixai.art",
                "--label",
                "PixAI",
                "--bind",
                "0.0.0.0",
                "--ttl",
                "5",
            ],
            "not allowed",
        ),
        (
            vec![
                "secret-drop",
                "--site",
                "https://pixai.art",
                "--label",
                "PixAI",
                "--bind",
                lan_ip.as_str(),
                "--ttl",
                "5",
            ],
            "not allowed",
        ),
        (
            vec![
                "secret-drop",
                "--site",
                "https://pixai.art",
                "--label",
                "PixAI",
                "--bind",
                "8.8.8.8",
                "--ttl",
                "5",
            ],
            "not allowed",
        ),
        (
            vec![
                "secret-drop",
                "--site",
                "https://pixai.art",
                "--label",
                "PixAI",
                "--bind",
                "not-an-ip",
                "--ttl",
                "5",
            ],
            "invalid --bind",
        ),
        (
            vec![
                "secret-drop",
                "--site",
                "https://pixai.art",
                "--label",
                "PixAI",
                "--ttl",
                "0",
            ],
            "--ttl",
        ),
        (
            vec![
                "secret-drop",
                "--site",
                "ftp://pixai.art",
                "--label",
                "PixAI",
            ],
            "--site",
        ),
    ] {
        let features_file = enabled_features_file(&home);
        let out = Command::new(bin())
            .args(&args)
            .env("HOME", &home)
            .env("HERMES_HOME", home.join("hermes"))
            .env("MUSE_OPS_FEATURES_FILE", &features_file)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        assert!(out.stdout.is_empty(), "args={args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(expect), "args={args:?} stderr={stderr}");
    }

    // Keychain-only vault is rejected up front without touching the URL/socket.
    let keychain_home = home.join("keychain-hermes");
    fs::create_dir_all(keychain_home.join("vault")).unwrap();
    fs::write(keychain_home.join("vault").join("vault.keyref"), "{}").unwrap();
    let features_file = enabled_features_file(&home);
    let out = Command::new(bin())
        .args([
            "secret-drop",
            "--site",
            "https://pixai.art",
            "--label",
            "PixAI",
            "--hermes-home",
            keychain_home.to_str().unwrap(),
        ])
        .env("HOME", &home)
        .env("MUSE_OPS_FEATURES_FILE", &features_file)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("keychain"), "stderr={stderr}");
    assert!(out.stdout.is_empty());
    assert!(!keychain_home.join("vault").join("vault.key").exists());
    let _ = fs::remove_dir_all(home);
}
