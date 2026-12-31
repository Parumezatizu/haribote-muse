use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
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
        "muse-ops-mcp-test-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<String>,
    reader: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
    stderr_buf: Arc<Mutex<String>>,
    next_id: u64,
}

impl Server {
    fn spawn(home: &Path, extra_args: &[&str]) -> Server {
        let mut cmd = Command::new(bin());
        cmd.arg("mcp")
            .args(extra_args)
            .env("HOME", home)
            .env_remove("MUSE_OPS_TASKS_DIR")
            .env_remove("MUSE_OPS_TODO_FILE")
            .env_remove("MUSE_OPS_EVENTS_FILE")
            .env_remove("MUSE_OPS_HERMES_HOME")
            .env_remove("HERMES_HOME")
            .env_remove("MUSE_OPS_FEATURES_FILE")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(line) => {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let stderr_clone = Arc::clone(&stderr_buf);
        let stderr_thread = thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut buf = String::new();
            let _ = reader.read_to_string(&mut buf);
            if let Ok(mut guard) = stderr_clone.lock() {
                guard.push_str(&buf);
            }
        });
        Server {
            child,
            stdin: Some(stdin),
            rx,
            reader: Some(reader),
            stderr_thread: Some(stderr_thread),
            stderr_buf,
            next_id: 1,
        }
    }

    fn stderr_text(&self) -> String {
        self.stderr_buf
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    fn send_raw(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("stdin closed");
        stdin.write_all(line.as_bytes()).unwrap();
        if !line.ends_with('\n') {
            stdin.write_all(b"\n").unwrap();
        }
        stdin.flush().unwrap();
    }

    fn recv_raw(&mut self) -> String {
        match self.rx.recv_timeout(Duration::from_secs(5)) {
            Ok(line) => line,
            Err(err) => panic!(
                "timed out waiting for stdout line: {err}; stderr={}",
                self.stderr_text()
            ),
        }
    }

    fn recv_json(&mut self) -> serde_json::Value {
        let line = self.recv_raw();
        serde_json::from_str(&line).unwrap_or_else(|e| {
            panic!(
                "stdout line is not valid JSON: {e}\nline={line}\nstderr={}",
                self.stderr_text()
            )
        })
    }

    fn request(&mut self, method: &str, params: serde_json::Value) -> serde_json::Value {
        let id = self.next_id;
        self.next_id += 1;
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        self.send_raw(&msg.to_string());
        let response = self.recv_json();
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], id, "response={response}");
        response
    }

    fn initialize(&mut self) -> serde_json::Value {
        let response = self.request(
            "initialize",
            serde_json::json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "mcp-test", "version": "0.1"}
            }),
        );
        self.send_raw(
            &serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
                .to_string(),
        );
        response
    }

    fn tools_list(&mut self) -> Vec<serde_json::Value> {
        let response = self.request("tools/list", serde_json::json!({}));
        response["result"]["tools"]
            .as_array()
            .cloned()
            .unwrap_or_else(|| panic!("tools/list missing tools array: {response}"))
    }

    fn call_tool(&mut self, name: &str, arguments: serde_json::Value) -> serde_json::Value {
        let response = self.request(
            "tools/call",
            serde_json::json!({"name": name, "arguments": arguments}),
        );
        let result = response
            .get("result")
            .cloned()
            .unwrap_or_else(|| panic!("tools/call missing result: {response}"));
        assert!(
            result["content"].is_array(),
            "result missing content array: {result}"
        );
        assert_eq!(result["content"][0]["type"], "text");
        if result["isError"] == false {
            let text = result["content"][0]["text"].as_str().unwrap();
            let parsed: serde_json::Value = serde_json::from_str(text)
                .unwrap_or_else(|e| panic!("content text is not valid JSON: {e}\ntext={text}"));
            assert_eq!(
                parsed, result["structuredContent"],
                "content text and structuredContent should match"
            );
        } else {
            assert!(result["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("error: "));
        }
        result
    }

    fn finish(&mut self) -> std::process::ExitStatus {
        self.stdin.take();
        let deadline = Instant::now() + Duration::from_secs(3);
        let status = loop {
            match self.child.try_wait().unwrap() {
                Some(status) => break status,
                None if Instant::now() >= deadline => {
                    let _ = self.child.kill();
                    break self.child.wait().unwrap();
                }
                None => thread::sleep(Duration::from_millis(20)),
            }
        };
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
        status
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            self.stdin.take();
            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline {
                if self.child.try_wait().ok().flatten().is_some() {
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

struct Paths {
    home: PathBuf,
    tasks_dir: PathBuf,
    todo_file: PathBuf,
    events_file: PathBuf,
    hermes_home: PathBuf,
}

fn isolated_paths(name: &str) -> Paths {
    let home = temp_dir(name);
    let tasks_dir = home.join("tasks");
    let todo_file = home.join("config/todo.json");
    let events_file = home.join("data/events.jsonl");
    let hermes_home = home.join("hermes");
    fs::create_dir_all(&tasks_dir).unwrap();
    fs::create_dir_all(todo_file.parent().unwrap()).unwrap();
    fs::create_dir_all(events_file.parent().unwrap()).unwrap();
    fs::create_dir_all(&hermes_home).unwrap();
    Paths {
        home,
        tasks_dir,
        todo_file,
        events_file,
        hermes_home,
    }
}

fn spawn_with_paths(paths: &Paths, extra: &[&str]) -> Server {
    let mut args = vec![
        "--tasks-dir".to_string(),
        paths.tasks_dir.to_string_lossy().into_owned(),
        "--todo-file".to_string(),
        paths.todo_file.to_string_lossy().into_owned(),
        "--events-file".to_string(),
        paths.events_file.to_string_lossy().into_owned(),
        "--hermes-home".to_string(),
        paths.hermes_home.to_string_lossy().into_owned(),
    ];
    args.extend(extra.iter().map(|s| s.to_string()));
    let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    Server::spawn(&paths.home, &refs)
}

fn tool_names(tools: &[serde_json::Value]) -> Vec<String> {
    let mut names: Vec<String> = tools
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    names
}

#[test]
fn initialize_echoes_protocol_and_read_only_filters_tools() {
    let paths = isolated_paths("read-only");
    let mut server = spawn_with_paths(&paths, &["--read-only"]);

    let init = server.initialize();
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "muse-ops");
    assert_eq!(
        init["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(
        init["result"]["capabilities"]["tools"]["listChanged"],
        false
    );

    // notifications/initialized produced no response: the next line is the ping response.
    let pong = server.request("ping", serde_json::json!({}));
    assert_eq!(pong["result"], serde_json::json!({}));

    let tools = server.tools_list();
    assert_eq!(
        tool_names(&tools),
        vec![
            "muse_cron_list",
            "muse_inbox_list",
            "muse_task_get",
            "muse_tasks_list",
            "muse_todo_list",
        ]
    );
    for tool in &tools {
        assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
    }

    let rejected = server.call_tool("muse_todo_create", serde_json::json!({"title": "x"}));
    assert_eq!(rejected["isError"], true);
    assert!(rejected["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("read-only"));

    assert!(server.finish().success());
}

#[test]
fn normal_mode_lists_all_ten_tools_with_object_schemas() {
    let paths = isolated_paths("all-tools");
    let mut server = spawn_with_paths(&paths, &[]);
    server.initialize();
    let tools = server.tools_list();
    assert_eq!(
        tool_names(&tools),
        vec![
            "muse_cron_list",
            "muse_inbox_dismiss",
            "muse_inbox_list",
            "muse_inbox_verify",
            "muse_task_get",
            "muse_task_note",
            "muse_tasks_list",
            "muse_todo_create",
            "muse_todo_list",
            "muse_todo_update",
        ]
    );
    for tool in &tools {
        assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
        assert!(tool["description"].as_str().unwrap().len() > 10);
    }
    assert!(server.finish().success());
}

#[test]
fn all_tools_work_and_persist_to_isolated_files() {
    let paths = isolated_paths("workflow");
    let mut server = spawn_with_paths(&paths, &[]);
    server.initialize();

    // --- create ---
    let created = server.call_tool(
        "muse_todo_create",
        serde_json::json!({
            "title": "MCP task",
            "project": "alpha-project",
            "note": "first note",
            "link": "https://example.test/x",
            "owner": "muse"
        }),
    );
    assert_eq!(created["isError"], false);
    let task = &created["structuredContent"];
    let id = task["id"].as_str().unwrap().to_string();
    assert_eq!(task["title"], "MCP task");
    assert_eq!(task["status"], "backlog");
    assert_eq!(task["project"], "alpha-project");
    assert_eq!(task["note"], "first note");
    assert_eq!(task["links"], serde_json::json!(["https://example.test/x"]));
    assert_eq!(task["threadIds"], serde_json::json!([]));
    assert_eq!(task["source"], "manual");
    let task_file = paths.tasks_dir.join(&id).join("task.json");
    assert!(task_file.is_file());

    // Legacy mirror written immediately when todo file is present.
    let mirror: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&paths.todo_file).unwrap()).unwrap();
    let mirror_task = mirror["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id.as_str())
        .unwrap();
    assert_eq!(mirror_task["status"], "backlog");
    assert_eq!(mirror_task["link"], "https://example.test/x");

    let second = server.call_tool(
        "muse_todo_create",
        serde_json::json!({"title": "Second task", "status": "active", "project": "beta"}),
    );
    assert_eq!(second["isError"], false);
    assert_eq!(second["structuredContent"]["status"], "active");
    let second_id = second["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // --- todo list filtering ---
    let listed = server.call_tool("muse_todo_list", serde_json::json!({}));
    assert_eq!(listed["isError"], false);
    assert_eq!(listed["structuredContent"]["count"], 2);
    let listed_items = listed["structuredContent"]["tasks"].as_array().unwrap();
    let first_item = listed_items
        .iter()
        .find(|t| t["id"] == id.as_str())
        .unwrap();
    assert_eq!(first_item["title"], "MCP task");
    assert_eq!(first_item["project"], "alpha-project");
    assert_eq!(first_item["note"], "first note");
    assert_eq!(
        first_item["links"],
        serde_json::json!(["https://example.test/x"])
    );
    assert_eq!(first_item["threadIds"], serde_json::json!([]));
    assert!(first_item["updatedAt"].as_str().unwrap().len() > 10);

    let by_status = server.call_tool("muse_todo_list", serde_json::json!({"status": ["active"]}));
    assert_eq!(by_status["structuredContent"]["count"], 1);
    assert_eq!(
        by_status["structuredContent"]["tasks"][0]["id"],
        second_id.as_str()
    );
    let by_project = server.call_tool("muse_todo_list", serde_json::json!({"project": "ALPH"}));
    assert_eq!(by_project["structuredContent"]["count"], 1);
    assert_eq!(
        by_project["structuredContent"]["tasks"][0]["id"],
        id.as_str()
    );

    // --- tasks list ---
    let tasks = server.call_tool("muse_tasks_list", serde_json::json!({}));
    assert_eq!(tasks["isError"], false);
    assert_eq!(tasks["structuredContent"]["count"], 2);
    let record = tasks["structuredContent"]["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id.as_str())
        .unwrap()
        .clone();
    assert_eq!(record["source"], "manual");
    assert!(record["createdAt"].as_str().is_some());

    let limited = server.call_tool("muse_tasks_list", serde_json::json!({"limit": 1}));
    assert_eq!(limited["structuredContent"]["count"], 1);
    let manual_only = server.call_tool(
        "muse_tasks_list",
        serde_json::json!({"source": "manual", "status": "backlog"}),
    );
    assert_eq!(manual_only["structuredContent"]["count"], 1);
    let t3_only = server.call_tool("muse_tasks_list", serde_json::json!({"source": "t3"}));
    assert_eq!(t3_only["structuredContent"]["count"], 0);

    // --- update ---
    let updated = server.call_tool(
        "muse_todo_update",
        serde_json::json!({"id": id, "status": "done", "note": "updated note"}),
    );
    assert_eq!(updated["isError"], false);
    assert_eq!(updated["structuredContent"]["status"], "done");
    assert_eq!(updated["structuredContent"]["note"], "updated note");
    assert!(updated["structuredContent"]["closedAt"].is_string());
    let mirror: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&paths.todo_file).unwrap()).unwrap();
    let mirror_task = mirror["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id.as_str())
        .unwrap();
    assert_eq!(mirror_task["status"], "done");
    assert_eq!(mirror_task["note"], "updated note");

    let no_change = server.call_tool(
        "muse_todo_update",
        serde_json::json!({"id": id, "note": ""}),
    );
    assert_eq!(no_change["isError"], true);
    let bad_status = server.call_tool(
        "muse_todo_update",
        serde_json::json!({"id": id, "status": "bogus"}),
    );
    assert_eq!(bad_status["isError"], true);

    // --- note ---
    let noted = server.call_tool(
        "muse_task_note",
        serde_json::json!({"id": id, "text": "second note"}),
    );
    assert_eq!(noted["isError"], false);
    assert_eq!(noted["structuredContent"]["note"], "second note");

    // --- task get ---
    let brief_path = paths.tasks_dir.join(&id).join("brief.md");
    let mut big_brief = fs::read_to_string(&brief_path).unwrap_or_default();
    big_brief.push_str(&"x".repeat(40 * 1024));
    fs::write(&brief_path, &big_brief).unwrap();
    let got = server.call_tool("muse_task_get", serde_json::json!({"id": id}));
    assert_eq!(got["isError"], false);
    let detail = &got["structuredContent"];
    assert_eq!(detail["task"]["id"], id.as_str());
    assert_eq!(detail["task"]["note"], "second note");
    assert_eq!(detail["artifacts"], serde_json::json!([]));
    let logs = detail["logs"].as_array().unwrap();
    assert!(logs.iter().any(|l| l["kind"] == "status"));
    assert!(logs.iter().any(|l| l["kind"] == "note"));
    assert!(detail["brief"].as_str().unwrap().len() <= 32 * 1024);

    let one_log = server.call_tool(
        "muse_task_get",
        serde_json::json!({"id": id, "logLimit": 1}),
    );
    assert_eq!(
        one_log["structuredContent"]["logs"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let missing = server.call_tool("muse_task_get", serde_json::json!({"id": "does-not-exist"}));
    assert_eq!(missing["isError"], true);

    // --- inbox ---
    let events_text = [
        serde_json::json!({
            "threadId": "thread-older",
            "title": "Older",
            "status": "completed",
            "completedAt": "2026-01-01T00:00:00Z",
            "state": "unprocessed",
            "updatedAt": "2026-01-01T00:00:00Z"
        })
        .to_string(),
        serde_json::json!({
            "threadId": "thread-empty-a",
            "title": "Empty A",
            "status": "completed",
            "completedAt": "",
            "state": "unprocessed",
            "updatedAt": "2026-01-02T00:00:00Z"
        })
        .to_string(),
        serde_json::json!({
            "threadId": "thread-empty-b",
            "title": "Empty B",
            "status": "failed",
            "completedAt": "",
            "state": "unprocessed",
            "updatedAt": "2026-01-03T00:00:00Z"
        })
        .to_string(),
    ]
    .join("\n");
    fs::write(&paths.events_file, format!("{events_text}\n")).unwrap();

    let inbox = server.call_tool("muse_inbox_list", serde_json::json!({}));
    assert_eq!(inbox["isError"], false);
    assert_eq!(inbox["structuredContent"]["count"], 3);
    // Descending completedAt; among empty timestamps the tail-side entry is newer.
    assert_eq!(
        inbox["structuredContent"]["events"][0]["threadId"],
        "thread-older"
    );
    assert_eq!(
        inbox["structuredContent"]["events"][1]["threadId"],
        "thread-empty-b"
    );
    assert_eq!(
        inbox["structuredContent"]["events"][2]["threadId"],
        "thread-empty-a"
    );
    let failed_only = server.call_tool("muse_inbox_list", serde_json::json!({"status": "failed"}));
    assert_eq!(failed_only["structuredContent"]["count"], 1);
    let limited_inbox = server.call_tool("muse_inbox_list", serde_json::json!({"limit": 1}));
    assert_eq!(limited_inbox["structuredContent"]["count"], 1);

    let verified = server.call_tool(
        "muse_inbox_verify",
        serde_json::json!({"thread_id": "thread-older"}),
    );
    assert_eq!(verified["isError"], false);
    assert_eq!(verified["structuredContent"]["state"], "verified");
    assert_eq!(verified["structuredContent"]["verified"], true);
    let persisted = events::read_events(&paths.events_file);
    let older = persisted
        .iter()
        .find(|e| e["threadId"] == "thread-older")
        .unwrap();
    assert_eq!(older["state"], "verified");

    let dismissed = server.call_tool(
        "muse_inbox_dismiss",
        serde_json::json!({"thread_id": "thread-empty-b", "reason": "duplicate"}),
    );
    assert_eq!(dismissed["isError"], false);
    assert_eq!(dismissed["structuredContent"]["state"], "dismissed");
    assert_eq!(dismissed["structuredContent"]["dismissReason"], "duplicate");
    let persisted = events::read_events(&paths.events_file);
    let newer = persisted
        .iter()
        .find(|e| e["threadId"] == "thread-empty-b")
        .unwrap();
    assert_eq!(newer["state"], "dismissed");

    let verified_only =
        server.call_tool("muse_inbox_list", serde_json::json!({"state": "verified"}));
    assert_eq!(verified_only["structuredContent"]["count"], 1);
    let missing_verify = server.call_tool(
        "muse_inbox_verify",
        serde_json::json!({"thread_id": "nope"}),
    );
    assert_eq!(missing_verify["isError"], true);

    // --- cron ---
    let cron_dir = paths.hermes_home.join("cron");
    fs::create_dir_all(&cron_dir).unwrap();
    let long_prompt = "p".repeat(800);
    let jobs = serde_json::json!({
        "jobs": [
            {
                "id": "j1",
                "name": "Job One",
                "enabled": true,
                "state": "scheduled",
                "schedule": {"display": "every 5m", "cron": "*/5 * * * *"},
                "script": "/tmp/job1.sh",
                "prompt": long_prompt,
                "next_run_at": "2026-12-31T00:00:00Z",
                "last_run_at": null,
                "repeat": {"times": 5, "completed": 1}
            },
            {
                "id": "j2",
                "name": "Disabled Job",
                "enabled": false,
                "state": "paused",
                "schedule_display": "every 1h",
                "script": "/tmp/job2.sh",
                "prompt": "short"
            }
        ]
    });
    fs::write(cron_dir.join("jobs.json"), jobs.to_string()).unwrap();

    let cron = server.call_tool("muse_cron_list", serde_json::json!({}));
    assert_eq!(cron["isError"], false);
    assert_eq!(cron["structuredContent"]["count"], 2);
    let job1 = &cron["structuredContent"]["jobs"][0];
    assert_eq!(job1["id"], "j1");
    assert_eq!(job1["name"], "Job One");
    assert_eq!(job1["enabled"], true);
    assert_eq!(job1["state"], "scheduled");
    assert_eq!(job1["schedule"], "every 5m");
    assert_eq!(job1["script"], "/tmp/job1.sh");
    assert_eq!(job1["prompt"].as_str().unwrap().chars().count(), 500);
    assert_eq!(job1["next_run_at"], "2026-12-31T00:00:00Z");
    assert_eq!(job1["repeat"]["times"], 5);
    let job2 = &cron["structuredContent"]["jobs"][1];
    assert_eq!(job2["schedule"], "every 1h");

    let enabled_only = server.call_tool("muse_cron_list", serde_json::json!({"enabledOnly": true}));
    assert_eq!(enabled_only["structuredContent"]["count"], 1);
    let exclude_disabled = server.call_tool(
        "muse_cron_list",
        serde_json::json!({"includeDisabled": false}),
    );
    assert_eq!(exclude_disabled["structuredContent"]["count"], 1);

    assert!(server.finish().success());
}

#[test]
fn missing_cron_file_returns_empty_list_with_note() {
    let paths = isolated_paths("cron-missing");
    let mut server = spawn_with_paths(&paths, &[]);
    server.initialize();
    let cron = server.call_tool("muse_cron_list", serde_json::json!({}));
    assert_eq!(cron["isError"], false);
    assert_eq!(cron["structuredContent"]["jobs"], serde_json::json!([]));
    assert!(cron["structuredContent"]["note"]
        .as_str()
        .unwrap()
        .contains("not found"));
    assert!(server.finish().success());
}

#[test]
fn protocol_errors_and_tool_argument_errors_do_not_crash_server() {
    let paths = isolated_paths("errors");
    let mut server = spawn_with_paths(&paths, &[]);
    server.initialize();

    let unknown = server.request("bogus/method", serde_json::json!({}));
    assert_eq!(unknown["error"]["code"], -32601);

    server.send_raw("{not valid json");
    let parse_error = server.recv_json();
    assert_eq!(parse_error["error"]["code"], -32700);
    assert!(parse_error["id"].is_null());

    let unknown_tool = server.call_tool("muse_no_such_tool", serde_json::json!({}));
    assert_eq!(unknown_tool["isError"], true);

    let bad_type = server.call_tool("muse_todo_create", serde_json::json!({"title": 123}));
    assert_eq!(bad_type["isError"], true);

    let missing_title = server.call_tool("muse_todo_create", serde_json::json!({}));
    assert_eq!(missing_title["isError"], true);

    let bad_args = server.call_tool("muse_todo_list", serde_json::json!(["not-an-object"]));
    assert_eq!(bad_args["isError"], true);

    let bad_status = server.call_tool(
        "muse_todo_create",
        serde_json::json!({"title": "x", "status": "invalid"}),
    );
    assert_eq!(bad_status["isError"], true);

    // Server is still alive after all error cases.
    let pong = server.request("ping", serde_json::json!({}));
    assert_eq!(pong["result"], serde_json::json!({}));
    assert!(server.finish().success());
}

#[test]
fn allow_tools_and_enable_tool_alias_restrict_exposed_tools() {
    let paths = isolated_paths("allow");
    let mut server = spawn_with_paths(&paths, &["--allow-tools", "muse_todo_list,muse_task_note"]);
    server.initialize();
    let tools = server.tools_list();
    assert_eq!(tool_names(&tools), vec!["muse_task_note", "muse_todo_list"]);
    let listed = server.call_tool("muse_todo_list", serde_json::json!({}));
    assert_eq!(listed["isError"], false);
    let blocked = server.call_tool("muse_tasks_list", serde_json::json!({}));
    assert_eq!(blocked["isError"], true);
    assert!(server.finish().success());

    let paths_alias = isolated_paths("enable-alias");
    let mut server = spawn_with_paths(&paths_alias, &["--enable-tool", "muse_tasks_list"]);
    server.initialize();
    let tools = server.tools_list();
    assert_eq!(tool_names(&tools), vec!["muse_tasks_list"]);
    let blocked = server.call_tool("muse_todo_list", serde_json::json!({}));
    assert_eq!(blocked["isError"], true);
    assert!(server.finish().success());
}

#[test]
fn mcp_command_is_gated_by_mcp_server_feature() {
    let paths = isolated_paths("feature-gate");
    let features_file = paths.home.join("features.json");
    fs::write(
        &features_file,
        serde_json::json!({
            "version": 1,
            "profile": "custom",
            "features": {"mcp_server": false}
        })
        .to_string(),
    )
    .unwrap();
    let out = Command::new(bin())
        .arg("mcp")
        .env("HOME", &paths.home)
        .env("MUSE_OPS_FEATURES_FILE", &features_file)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("feature 'mcp_server' is disabled"),
        "stderr={stderr}"
    );
    assert!(
        stderr.contains("muse-ops features enable mcp_server"),
        "stderr={stderr}"
    );
}

// Minimal local event reader so this test does not depend on crate internals.
mod events {
    use super::*;

    pub fn read_events(path: &Path) -> Vec<serde_json::Value> {
        let text = fs::read_to_string(path).unwrap_or_default();
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}
