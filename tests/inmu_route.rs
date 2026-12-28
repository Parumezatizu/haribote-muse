use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_muse-ops")
}

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "muse-ops-inmu-test-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn dataset_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("MUSE_INMU_ROUTE_TEST_DATA") {
        let p = PathBuf::from(dir);
        if p.join("tokenizer.json").is_file()
            && p.join("engram_router_memory.json").is_file()
            && p.join("engram_router_golden.json").is_file()
        {
            return Some(p);
        }
    }
    let home = std::env::var_os("HOME")?;
    let p = PathBuf::from(home).join(".local/share/muse-ops/inmu-route");
    if p.join("tokenizer.json").is_file()
        && p.join("engram_router_memory.json").is_file()
        && p.join("engram_router_golden.json").is_file()
    {
        Some(p)
    } else {
        None
    }
}

fn enabled_features_file() -> PathBuf {
    let path = temp_dir("features-enabled").join("features.json");
    fs::write(
        &path,
        r#"{"version":1,"profile":"custom","features":{"inmu_route":true}}"#,
    )
    .unwrap();
    path
}

fn run(args: &[&str], envs: &[(&str, &str)]) -> Output {
    let features_file = enabled_features_file();
    let mut cmd = Command::new(bin());
    cmd.args(args)
        .env_remove("MUSE_INMU_MEMORY")
        .env_remove("MUSE_INMU_TOKENIZER")
        .env_remove("MUSE_INMU_BASE_URL")
        .env_remove("MUSE_INMU_MODEL")
        .env_remove("MUSE_INMU_TIMEOUT_SECS")
        .env("MUSE_OPS_FEATURES_FILE", &features_file);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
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

struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<serde_json::Value>>>,
}

fn spawn_mock_server(status: u16, body: String, delay_ms: u64) -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let reqs = Arc::clone(&requests);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let reqs = Arc::clone(&reqs);
            let body = body.clone();
            thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                while header_end.is_none() {
                    match stream.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                            }
                        }
                        Err(_) => break,
                    }
                }
                if let Some(he) = header_end {
                    let headers = String::from_utf8_lossy(&buf[..he]).to_string();
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            let lower = line.to_ascii_lowercase();
                            lower
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    while buf.len() < he + content_length {
                        match stream.read(&mut tmp) {
                            Ok(0) => break,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                            Err(_) => break,
                        }
                    }
                    let body_bytes = &buf[he..(he + content_length).min(buf.len())];
                    let parsed: serde_json::Value =
                        serde_json::from_slice(body_bytes).unwrap_or(serde_json::Value::Null);
                    reqs.lock().unwrap().push(serde_json::json!({
                        "headers": headers,
                        "body": parsed,
                    }));
                }
                if delay_ms > 0 {
                    thread::sleep(Duration::from_millis(delay_ms));
                }
                let reason = match status {
                    200 => "OK",
                    500 => "Internal Server Error",
                    503 => "Service Unavailable",
                    _ => "Status",
                };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            });
        }
    });
    MockServer {
        base_url: format!("http://127.0.0.1:{port}"),
        requests,
    }
}

#[test]
fn inmu_route_help_lists_examples_and_flags() {
    let out = run(&["inmu-route", "--help"], &[]);
    assert!(out.status.success(), "stderr={}", stderr(&out));
    let help = stdout(&out);
    assert!(help.contains("Examples:"), "{help}");
    assert!(help.contains("inmu-route ask"), "{help}");

    let ask = run(&["inmu-route", "ask", "--help"], &[]);
    assert!(ask.status.success(), "stderr={}", stderr(&ask));
    let help = stdout(&ask);
    for flag in [
        "--memory",
        "--tokenizer",
        "--base-url",
        "--model",
        "--max-tokens",
        "--timeout-secs",
        "--mode",
        "--json",
        "--verbose",
    ] {
        assert!(help.contains(flag), "missing {flag} in help:\n{help}");
    }
    assert!(help.contains("MUSE_INMU_MEMORY"), "{help}");
    assert!(help.contains("MUSE_INMU_TOKENIZER"), "{help}");
    assert!(help.contains("MUSE_INMU_BASE_URL"), "{help}");
}

#[test]
fn feature_toggle_catalog_profiles_and_disabled_gate() {
    let dir = temp_dir("gate");
    let features_file = dir.join("features.json");
    let out = run(
        &[
            "--features-file",
            features_file.to_str().unwrap(),
            "features",
            "list",
            "--json",
        ],
        &[],
    );
    // Note: run() sets MUSE_OPS_FEATURES_FILE to an enabled file, but the CLI flag wins.
    assert!(out.status.success(), "stderr={}", stderr(&out));
    let list = json(&out);
    let entries = list["features"].as_array().unwrap();
    let inmu = entries
        .iter()
        .find(|f| f["id"] == "inmu_route")
        .expect("inmu_route catalog entry");
    assert_eq!(inmu["commands"], serde_json::json!(["inmu-route"]));
    assert_eq!(inmu["default"], false);
    assert_eq!(inmu["enabled"], false);
    let full = list["profiles"]["full"].as_array().unwrap();
    assert!(full.iter().any(|v| v == "inmu_route"));

    // Enabling via features.json works, and disabling gates the explicit CLI with exit 3.
    fs::write(
        &features_file,
        r#"{"version":1,"profile":"custom","features":{"inmu_route":true}}"#,
    )
    .unwrap();
    let enabled = run(
        &[
            "--features-file",
            features_file.to_str().unwrap(),
            "features",
            "is-enabled",
            "inmu_route",
        ],
        &[],
    );
    assert_eq!(enabled.status.code(), Some(0), "stderr={}", stderr(&enabled));
    fs::write(
        &features_file,
        r#"{"version":1,"profile":"custom","features":{"inmu_route":false}}"#,
    )
    .unwrap();
    let gated = run(
        &[
            "--features-file",
            features_file.to_str().unwrap(),
            "inmu-route",
            "ask",
            "114514の読み方教えて",
        ],
        &[],
    );
    assert_eq!(gated.status.code(), Some(3), "stderr={}", stderr(&gated));
    assert!(gated.stdout.is_empty());
    let err = stderr(&gated);
    assert!(err.contains("feature 'inmu_route' is disabled"), "{err}");
    assert!(err.contains("muse-ops features enable inmu_route"), "{err}");
}

#[test]
fn fallback_gay_mode_posts_chat_completion_and_prints_json_and_plain() {
    let mock = spawn_mock_server(
        200,
        r#"{"choices":[{"message":{"role":"assistant","content":"フォールバック応答だよ"}}]}"#.to_string(),
        0,
    );
    let out = run(
        &[
            "inmu-route",
            "ask",
            "朝のあいさつは？",
            "--mode",
            "gay",
            "--base-url",
            &mock.base_url,
            "--model",
            "test-model",
            "--max-tokens",
            "17",
            "--timeout-secs",
            "5",
            "--memory",
            "/nonexistent/memory.json",
            "--tokenizer",
            "/nonexistent/tokenizer.json",
            "--json",
        ],
        &[],
    );
    assert!(out.status.success(), "stderr={}", stderr(&out));
    let v = json(&out);
    assert_eq!(v["route"], "gay");
    assert_eq!(v["answer"], "フォールバック応答だよ");
    assert_eq!(v["prompt"], "朝のあいさつは？");
    assert_eq!(v["engramer_tokens"], serde_json::json!([]));
    assert_eq!(v["engramer_hit"], false);
    assert_eq!(v["fallback_used"], true);
    assert_eq!(v["fallback_reason"], "mode_gay");
    assert!(v.get("error").is_none());

    let requests = mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let req = &requests[0];
    assert!(req["headers"]
        .as_str()
        .unwrap()
        .starts_with("POST /v1/chat/completions HTTP/1.1"));
    let body = &req["body"];
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["max_tokens"], 17);
    assert_eq!(body["stream"], false);
    assert_eq!(body["messages"][0]["role"], "user");
    assert_eq!(body["messages"][0]["content"], "朝のあいさつは？");
    drop(requests);

    // Plain output is only the answer text.
    let mock2 = spawn_mock_server(
        200,
        r#"{"choices":[{"message":{"content":"プレーン応答"}}]}"#.to_string(),
        0,
    );
    let plain = run(
        &[
            "inmu-route",
            "ask",
            "hi",
            "--mode",
            "gay",
            "--base-url",
            &mock2.base_url,
        ],
        &[],
    );
    assert!(plain.status.success(), "stderr={}", stderr(&plain));
    assert_eq!(stdout(&plain), "プレーン応答\n");
}

#[test]
fn fallback_http_error_is_nonzero_and_json_error_structure() {
    let mock = spawn_mock_server(503, r#"{"error":"overloaded"}"#.to_string(), 0);
    let out = run(
        &[
            "inmu-route",
            "ask",
            "テスト",
            "--mode",
            "gay",
            "--base-url",
            &mock.base_url,
            "--timeout-secs",
            "5",
            "--json",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(1));
    let v = json(&out);
    assert_eq!(v["route"], "gay");
    assert_eq!(v["fallback_used"], true);
    assert_eq!(v["answer"], "");
    let err = v["error"].as_str().expect("error field");
    assert!(err.contains("HTTP 503"), "{err}");
    assert!(err.contains("overloaded"), "{err}");
    assert!(stderr(&out).contains("HTTP 503"));
}

#[test]
fn fallback_timeout_is_nonzero_and_reports_error() {
    let mock = spawn_mock_server(200, r#"{"choices":[]}"#.to_string(), 3000);
    let started = Instant::now();
    let out = run(
        &[
            "inmu-route",
            "ask",
            "テスト",
            "--mode",
            "gay",
            "--base-url",
            &mock.base_url,
            "--timeout-secs",
            "1",
            "--json",
        ],
        &[],
    );
    let elapsed = started.elapsed();
    assert_eq!(out.status.code(), Some(1), "elapsed={elapsed:?}");
    assert!(
        elapsed < Duration::from_millis(2800),
        "timeout took too long: {elapsed:?}"
    );
    let v = json(&out);
    assert_eq!(v["fallback_used"], true);
    let err = v["error"].as_str().expect("error field");
    assert!(
        err.to_lowercase().contains("timed out") || err.to_lowercase().contains("timeout"),
        "error should mention timeout: {err}"
    );
    assert!(stderr(&out).contains("error:"));
}

#[test]
fn fallback_rejects_malformed_response() {
    let mock = spawn_mock_server(200, r#"{"choices":[]}"#.to_string(), 0);
    let out = run(
        &[
            "inmu-route",
            "ask",
            "テスト",
            "--mode",
            "gay",
            "--base-url",
            &mock.base_url,
            "--json",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(1));
    let v = json(&out);
    let err = v["error"].as_str().unwrap();
    assert!(err.contains("choices[0].message.content"), "{err}");
}

#[test]
fn environment_variables_are_used_when_flags_are_omitted() {
    // CLI > env > default precedence for --base-url / --model.
    let env_mock = spawn_mock_server(
        200,
        r#"{"choices":[{"message":{"content":"env応答"}}]}"#.to_string(),
        0,
    );
    let out = run(
        &["inmu-route", "ask", "テスト", "--mode", "gay", "--json"],
        &[
            ("MUSE_INMU_BASE_URL", &env_mock.base_url),
            ("MUSE_INMU_MODEL", "env-model"),
        ],
    );
    assert!(out.status.success(), "stderr={}", stderr(&out));
    let v = json(&out);
    assert_eq!(v["answer"], "env応答");
    let reqs = env_mock.requests.lock().unwrap();
    assert_eq!(reqs[0]["body"]["model"], "env-model");

    // CLI flag wins over env.
    let cli_mock = spawn_mock_server(
        200,
        r#"{"choices":[{"message":{"content":"cli応答"}}]}"#.to_string(),
        0,
    );
    let out = run(
        &[
            "inmu-route",
            "ask",
            "テスト",
            "--mode",
            "gay",
            "--base-url",
            &cli_mock.base_url,
            "--model",
            "cli-model",
            "--json",
        ],
        &[
            ("MUSE_INMU_BASE_URL", &env_mock.base_url),
            ("MUSE_INMU_MODEL", "env-model"),
        ],
    );
    assert!(out.status.success(), "stderr={}", stderr(&out));
    let reqs = cli_mock.requests.lock().unwrap();
    assert_eq!(reqs[0]["body"]["model"], "cli-model");
}

#[derive(serde::Deserialize)]
struct Golden {
    inmu: Vec<GoldenInmu>,
    general: Vec<GoldenGeneral>,
}

#[derive(serde::Deserialize)]
struct GoldenInmu {
    prompt: String,
    expected: String,
}

#[derive(serde::Deserialize)]
struct GoldenGeneral {
    prompt: String,
}

fn golden_path(dir: &Path) -> PathBuf {
    dir.join("engram_router_golden.json")
}

#[test]
fn engramer_mode_cli_matches_sample_and_general_misses() {
    let Some(dir) = dataset_dir() else {
        eprintln!("skipping dataset-backed inmu_route integration test: dataset not found");
        return;
    };
    let golden: Golden =
        serde_json::from_str(&fs::read_to_string(golden_path(&dir)).unwrap()).unwrap();
    let memory = dir.join("engram_router_memory.json");
    let tokenizer = dir.join("tokenizer.json");
    let memory_s = memory.to_str().unwrap();
    let tok_s = tokenizer.to_str().unwrap();

    let sample = &golden.inmu[0];
    let out = run(
        &[
            "inmu-route",
            "ask",
            &sample.prompt,
            "--mode",
            "engramer",
            "--memory",
            memory_s,
            "--tokenizer",
            tok_s,
            "--json",
        ],
        &[],
    );
    assert!(out.status.success(), "stderr={}", stderr(&out));
    let v = json(&out);
    assert_eq!(v["route"], "engramer");
    assert_eq!(v["answer"], sample.expected);
    assert_eq!(v["prompt"], sample.prompt);
    assert_eq!(v["engramer_hit"], true);
    assert_eq!(v["fallback_used"], false);
    assert!(
        !v["engramer_tokens"].as_array().unwrap().is_empty(),
        "engramer_tokens should contain generated ids"
    );
    assert!(v.get("fallback_reason").is_none());

    // Plain output is the answer only.
    let plain = run(
        &[
            "inmu-route",
            "ask",
            &sample.prompt,
            "--mode",
            "engramer",
            "--memory",
            memory_s,
            "--tokenizer",
            tok_s,
        ],
        &[],
    );
    assert!(plain.status.success(), "stderr={}", stderr(&plain));
    assert_eq!(stdout(&plain), format!("{}\n", sample.expected));

    // General prompt: engramer miss, no fallback call in forced engramer mode.
    let general = &golden.general[0];
    let miss = run(
        &[
            "inmu-route",
            "ask",
            &general.prompt,
            "--mode",
            "engramer",
            "--memory",
            memory_s,
            "--tokenizer",
            tok_s,
            "--json",
        ],
        &[],
    );
    assert!(miss.status.success(), "stderr={}", stderr(&miss));
    let mv = json(&miss);
    assert_eq!(mv["route"], "engramer");
    assert_eq!(mv["answer"], "");
    assert_eq!(mv["engramer_hit"], false);
    assert_eq!(mv["fallback_used"], false);
    assert_eq!(mv["fallback_reason"], "engramer_miss");
}

#[test]
fn auto_mode_routes_general_prompts_to_fallback() {
    let Some(dir) = dataset_dir() else {
        eprintln!("skipping dataset-backed auto fallback test: dataset not found");
        return;
    };
    let golden: Golden =
        serde_json::from_str(&fs::read_to_string(golden_path(&dir)).unwrap()).unwrap();
    let memory = dir.join("engram_router_memory.json");
    let tokenizer = dir.join("tokenizer.json");
    let mock = spawn_mock_server(
        200,
        r#"{"choices":[{"message":{"content":"gay側の応答"}}]}"#.to_string(),
        0,
    );
    let general = &golden.general[0];
    let out = run(
        &[
            "inmu-route",
            "ask",
            &general.prompt,
            "--mode",
            "auto",
            "--memory",
            memory.to_str().unwrap(),
            "--tokenizer",
            tokenizer.to_str().unwrap(),
            "--base-url",
            &mock.base_url,
            "--model",
            "gemma4-atmos-sft",
            "--json",
            "--verbose",
        ],
        &[],
    );
    assert!(out.status.success(), "stderr={}", stderr(&out));
    let v = json(&out);
    assert_eq!(v["route"], "gay");
    assert_eq!(v["answer"], "gay側の応答");
    assert_eq!(v["engramer_hit"], false);
    assert_eq!(v["fallback_used"], true);
    assert_eq!(v["fallback_reason"], "engramer_miss");
    assert_eq!(v["engramer_tokens"], serde_json::json!([]));
    assert!(stderr(&out).contains("[inmu-route]"), "verbose stderr missing");
    let reqs = mock.requests.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0]["body"]["messages"][0]["content"], general.prompt);
    assert_eq!(reqs[0]["body"]["model"], "gemma4-atmos-sft");

    // An inmu prompt in auto mode is handled by Engramer without touching the server.
    let mock2 = spawn_mock_server(500, "should not be called".to_string(), 0);
    let inmu = &golden.inmu[0];
    let out = run(
        &[
            "inmu-route",
            "ask",
            &inmu.prompt,
            "--mode",
            "auto",
            "--memory",
            memory.to_str().unwrap(),
            "--tokenizer",
            tokenizer.to_str().unwrap(),
            "--base-url",
            &mock2.base_url,
            "--json",
        ],
        &[],
    );
    assert!(out.status.success(), "stderr={}", stderr(&out));
    let v = json(&out);
    assert_eq!(v["route"], "engramer");
    assert_eq!(v["answer"], inmu.expected);
    assert_eq!(v["engramer_hit"], true);
    assert_eq!(v["fallback_used"], false);
    assert!(mock2.requests.lock().unwrap().is_empty());
}

/// Full golden verification through the real CLI binary. This is intentionally opt-in
/// because it spawns one process per golden case (1749+).
/// Run:
///   MUSE_INMU_FULL_GOLDEN=1 MUSE_INMU_ROUTE_TEST_DATA=<dataset-dir> \
///     cargo test --release --test inmu_route full_golden_cli -- --nocapture
#[test]
fn full_golden_cli_through_binary() {
    if std::env::var("MUSE_INMU_FULL_GOLDEN").ok().as_deref() != Some("1") {
        eprintln!("skipping full golden CLI test (set MUSE_INMU_FULL_GOLDEN=1 to run)");
        return;
    }
    let Some(dir) = dataset_dir() else {
        panic!("MUSE_INMU_FULL_GOLDEN=1 requires MUSE_INMU_ROUTE_TEST_DATA or the standard dataset dir");
    };
    let golden: Golden =
        serde_json::from_str(&fs::read_to_string(golden_path(&dir)).unwrap()).unwrap();
    let memory = dir.join("engram_router_memory.json");
    let tokenizer = dir.join("tokenizer.json");
    let memory_s = memory.to_str().unwrap().to_string();
    let tok_s = tokenizer.to_str().unwrap().to_string();

    let started = Instant::now();
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 16);
    let inmu_cases = Arc::new(golden.inmu);
    let next = Arc::new(Mutex::new(0usize));
    let failures = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut handles = Vec::new();
    for _ in 0..workers {
        let cases = Arc::clone(&inmu_cases);
        let next = Arc::clone(&next);
        let failures = Arc::clone(&failures);
        let memory_s = memory_s.clone();
        let tok_s = tok_s.clone();
        handles.push(thread::spawn(move || {
            loop {
                let i = {
                    let mut guard = next.lock().unwrap();
                    if *guard >= cases.len() {
                        break;
                    }
                    let i = *guard;
                    *guard += 1;
                    i
                };
                let case = &cases[i];
                let features_file = enabled_features_file();
                let out = Command::new(bin())
                    .args([
                        "inmu-route",
                        "ask",
                        &case.prompt,
                        "--mode",
                        "engramer",
                        "--memory",
                        &memory_s,
                        "--tokenizer",
                        &tok_s,
                        "--json",
                    ])
                    .env("MUSE_OPS_FEATURES_FILE", &features_file)
                    .output()
                    .unwrap();
                let ok = out.status.success()
                    && serde_json::from_slice::<serde_json::Value>(&out.stdout)
                        .map(|v| {
                            v["route"] == "engramer"
                                && v["answer"] == case.expected
                                && v["engramer_hit"] == true
                                && v["fallback_used"] == false
                        })
                        .unwrap_or(false);
                if !ok {
                    failures.lock().unwrap().push(format!(
                        "case {i} prompt={} expected={} status={:?} stdout={} stderr={}",
                        case.prompt,
                        case.expected,
                        out.status.code(),
                        stdout(&out),
                        stderr(&out)
                    ));
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let inmu_failures = failures.lock().unwrap().clone();
    assert!(
        inmu_failures.is_empty(),
        "inmu golden failures ({}): {:?}",
        inmu_failures.len(),
        &inmu_failures[..inmu_failures.len().min(5)]
    );

    let mut general_hits = 0usize;
    let features_file = enabled_features_file();
    for case in &golden.general {
        let out = Command::new(bin())
            .args([
                "inmu-route",
                "ask",
                &case.prompt,
                "--mode",
                "engramer",
                "--memory",
                &memory_s,
                "--tokenizer",
                &tok_s,
                "--json",
            ])
            .env("MUSE_OPS_FEATURES_FILE", &features_file)
            .output()
            .unwrap();
        assert!(out.status.success(), "stderr={}", stderr(&out));
        let v = json(&out);
        assert_eq!(v["engramer_hit"], false, "general prompt hit: {}", case.prompt);
        assert_eq!(v["answer"], "");
        if v["engramer_hit"] == true {
            general_hits += 1;
        }
    }
    eprintln!(
        "full golden CLI ok: inmu {}/{} matched, general {}/{} hits, workers={}, elapsed={:.2}s",
        inmu_cases.len(),
        inmu_cases.len(),
        general_hits,
        golden.general.len(),
        workers,
        started.elapsed().as_secs_f64()
    );
}
