use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::time::Duration;

use clap::Args as ClapArgs;
use serde::{Deserialize, Serialize};

use crate::util::{
    atomic_write_0600, expand_tilde, hermes_home, nonempty_env, now_iso8601, run_command_timeout,
    with_file_lock,
};

const DEFAULT_SERVICE_NAME: &str = "t3code.service";
const DEFAULT_HEALTH_URL: &str = "http://127.0.0.1:3773/";
const DEFAULT_SYSTEMCTL_BIN: &str = "systemctl";

#[derive(ClapArgs, Debug, Default, Clone)]
pub struct Args {
    /// systemd user service name to monitor (overrides T3_SERVICE_NAME)
    #[arg(long)]
    pub service_name: Option<String>,
    /// HTTP/HTTPS health check URL (overrides T3_HEALTH_URL)
    #[arg(long)]
    pub health_url: Option<String>,
    /// State JSON file path (overrides STATE_PATH)
    #[arg(long)]
    pub state_path: Option<String>,
    /// Directory for default state JSON file when STATE_PATH is unset (overrides STATE_DIR)
    #[arg(long)]
    pub state_dir: Option<String>,
    /// Hermes home directory used for default state path (overrides HERMES_HOME)
    #[arg(long)]
    pub hermes_home: Option<String>,
    /// Path or command name for systemctl (overrides SYSTEMCTL_BIN)
    #[arg(long)]
    pub systemctl_bin: Option<String>,
    /// JSON config file listing multiple services (`{"services":[{"name","unit","url"}]}` or an array)
    #[arg(long)]
    pub config: Option<String>,
    /// Additional/standalone service target as `name:unit:url` (repeatable; unit or url may be empty)
    #[arg(long = "target", action = clap::ArgAction::Append)]
    pub targets: Vec<String>,
    /// Machine-readable JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
struct WatchState {
    #[serde(default)]
    healthy: bool,
    #[serde(default)]
    service: String,
    #[serde(default)]
    http: String,
    #[serde(rename = "checkedAt")]
    checked_at: String,
}

#[derive(Deserialize, Debug, Clone)]
struct TargetConfig {
    #[serde(default)]
    name: String,
    #[serde(default, alias = "serviceName", alias = "service_name")]
    unit: String,
    #[serde(default, alias = "health_url", alias = "healthUrl")]
    url: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ConfigRoot {
    File {
        #[serde(default)]
        services: Vec<TargetConfig>,
    },
    List(Vec<TargetConfig>),
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct TargetState {
    healthy: bool,
    name: String,
    #[serde(default)]
    unit: String,
    #[serde(default)]
    url: String,
    service: String,
    http: String,
    checked_at: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[serde(rename_all = "camelCase")]
struct MultiWatchState {
    #[serde(default = "default_multi_version")]
    version: u32,
    #[serde(default)]
    targets: BTreeMap<String, TargetState>,
}

fn default_multi_version() -> u32 {
    1
}

fn check_http(url: &str, timeout: Duration) -> (bool, String) {
    if url.starts_with("https://") {
        let agent = ureq::AgentBuilder::new().timeout(timeout).build();
        return match agent.get(url).set("User-Agent", "muse-ops").call() {
            Ok(resp) => {
                let code = resp.status();
                if (200..400).contains(&code) {
                    (true, format!("HTTP {code}"))
                } else {
                    (false, "HTTP error: HTTPError".to_string())
                }
            }
            Err(ureq::Error::Status(code, _)) => {
                if (200..400).contains(&code) {
                    (true, format!("HTTP {code}"))
                } else {
                    (false, "HTTP error: HTTPError".to_string())
                }
            }
            Err(ureq::Error::Transport(_)) => (false, "HTTP error: URLError".to_string()),
        };
    }
    match http_get_status(url, timeout) {
        Ok(code) => {
            let ok = (200..400).contains(&code);
            if ok {
                (true, format!("HTTP {code}"))
            } else {
                (false, "HTTP error: HTTPError".to_string())
            }
        }
        Err(_) => (false, "HTTP error: URLError".to_string()),
    }
}

fn extract_url_port(url: &str) -> Option<u16> {
    let (default_port, rest) = if let Some(r) = url.strip_prefix("http://") {
        (80, r)
    } else if let Some(r) = url.strip_prefix("https://") {
        (443, r)
    } else {
        return None;
    };
    let authority = match rest.find('/') {
        Some(idx) => &rest[..idx],
        None => rest,
    };
    match split_authority(authority) {
        Ok((_, 80)) if default_port == 443 && !authority.ends_with(":80") => Some(443),
        Ok((_, port)) => Some(port),
        Err(_) => None,
    }
}

fn http_get_status(url: &str, timeout: Duration) -> Result<u16, String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| "unsupported scheme".to_string())?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = split_authority(authority)?;
    let mut addrs = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| e.to_string())?;
    let addr = addrs.next().ok_or_else(|| "no address".to_string())?;

    let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| e.to_string())?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\nUser-Agent: muse-ops\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| e.to_string())?;

    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = match stream.read(&mut chunk) {
            Ok(n) => n,
            Err(e) => return Err(e.to_string()),
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= 16 * 1024 {
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf);
    let first_line = head.lines().next().ok_or_else(|| "empty response".to_string())?;
    let mut parts = first_line.split_whitespace();
    let _version = parts.next().ok_or_else(|| "bad status line".to_string())?;
    let code = parts
        .next()
        .ok_or_else(|| "bad status line".to_string())?
        .parse::<u16>()
        .map_err(|e| e.to_string())?;
    Ok(code)
}

fn split_authority(authority: &str) -> Result<(String, u16), String> {
    if let Some(rest) = authority.strip_prefix('[') {
        // [IPv6] or [IPv6]:port
        let end = rest.find(']').ok_or_else(|| "bad IPv6 authority".to_string())?;
        let host = rest[..end].to_string();
        let after = &rest[end + 1..];
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>().map_err(|e| e.to_string())?
        } else if after.is_empty() {
            80
        } else {
            return Err("bad authority".to_string());
        };
        return Ok((host, port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => {
            let port = port.parse::<u16>().map_err(|e| e.to_string())?;
            Ok((host.to_string(), port))
        }
        _ => Ok((authority.to_string(), 80)),
    }
}

fn check_service(systemctl_bin: &str, service_name: &str, health_url: &str) -> (bool, String, String) {
    let service = match run_command_timeout(
        systemctl_bin,
        &["--user", "is-active", service_name],
        Duration::from_secs(10),
    ) {
        Ok(output) => {
            let trimmed = output.stdout.trim();
            if trimmed.is_empty() {
                "unknown".to_string()
            } else {
                trimmed.to_string()
            }
        }
        Err(err) => format!("check-error: {err}"),
    };
    let (http_ok, http) = check_http(health_url, Duration::from_secs(4));
    let healthy = service == "active" && http_ok;
    (healthy, service, http)
}

fn read_state(path: &std::path::Path) -> Option<serde_json::Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_state(path: &std::path::Path, healthy: bool, service: &str, http: &str) {
    let state = WatchState {
        healthy,
        service: service.to_string(),
        http: http.to_string(),
        checked_at: now_iso8601(),
    };
    if let Ok(mut json) = serde_json::to_string_pretty(&state) {
        json.push('\n');
        let _ = atomic_write_0600(path, json.as_bytes());
    }
}

fn parse_target_spec(spec: &str) -> Result<TargetConfig, String> {
    let raw = spec.trim();
    if raw.is_empty() {
        return Err("empty --target".to_string());
    }
    let parts: Vec<&str> = raw.splitn(3, ':').collect();
    if parts.len() < 2 {
        return Err(format!(
            "invalid --target '{spec}' (expected name:unit:url or name:unit)"
        ));
    }
    let mut target = TargetConfig {
        name: parts[0].trim().to_string(),
        unit: parts[1].trim().to_string(),
        url: parts.get(2).map(|s| s.trim()).unwrap_or("").to_string(),
    };
    if target.name.is_empty() {
        target.name = if !target.unit.is_empty() {
            target.unit.clone()
        } else {
            target.url.clone()
        };
    }
    if target.unit.is_empty() && target.url.is_empty() {
        return Err(format!(
            "invalid --target '{spec}' (unit and url are both empty)"
        ));
    }
    Ok(target)
}

fn load_targets(args: &Args) -> Result<Vec<TargetConfig>, String> {
    let mut targets: Vec<TargetConfig> = Vec::new();
    if let Some(path) = args.config.as_deref().filter(|s| !s.trim().is_empty()) {
        let resolved = expand_tilde(path);
        let text = fs::read_to_string(&resolved)
            .map_err(|e| format!("failed to read config {}: {e}", resolved.display()))?;
        let root: ConfigRoot = serde_json::from_str(&text)
            .map_err(|e| format!("invalid service-watch config {}: {e}", resolved.display()))?;
        let list = match root {
            ConfigRoot::List(v) => v,
            ConfigRoot::File { services } => services,
        };
        for mut t in list {
            t.name = t.name.trim().to_string();
            t.unit = t.unit.trim().to_string();
            t.url = t.url.trim().to_string();
            if t.unit.is_empty() && t.url.is_empty() {
                return Err("service-watch config entry has neither unit nor url".to_string());
            }
            if t.name.is_empty() {
                t.name = if !t.unit.is_empty() {
                    t.unit.clone()
                } else {
                    t.url.clone()
                };
            }
            targets.push(t);
        }
    }
    for spec in &args.targets {
        targets.push(parse_target_spec(spec)?);
    }
    // Deduplicate by name (later entries override earlier ones).
    let mut by_name: BTreeMap<String, TargetConfig> = BTreeMap::new();
    for t in targets {
        by_name.insert(t.name.clone(), t);
    }
    Ok(by_name.into_values().collect())
}

fn run_single(
    args: &Args,
    state_path: PathBuf,
    systemctl_bin: &str,
    service_name: &str,
    health_url: &str,
) -> i32 {
    let (healthy, service, http) = check_service(systemctl_bin, service_name, health_url);
    let prev_healthy = with_file_lock(&state_path, || {
        let prev = read_state(&state_path);
        let prev_h = prev
            .as_ref()
            .and_then(|v| v.get("healthy"))
            .and_then(|v| v.as_bool());
        write_state(&state_path, healthy, &service, &http);
        Ok(prev_h)
    })
    .unwrap_or(None);

    if args.json {
        let out = serde_json::json!({
            "targets": [{
                "name": "t3code",
                "unit": service_name,
                "url": health_url,
                "healthy": healthy,
                "service": service,
                "http": http,
            }],
            "transitions": transition_names("t3code", prev_healthy, healthy),
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        return 0;
    }

    if healthy {
        if prev_healthy == Some(false) {
            println!("✅ T3 Code が復旧しました");
            println!("service={service} / {http}");
        }
        return 0;
    }

    if prev_healthy != Some(false) {
        println!("⚠️ T3 Code がダウンしています");
        println!("service={service} / {http}");
        let port_hint = extract_url_port(health_url)
            .map(|p| format!(" / ss -ltnp | grep {p}"))
            .unwrap_or_default();
        println!("確認: systemctl --user status {service_name}{port_hint}");
    }
    0
}

fn transition_names(name: &str, prev: Option<bool>, now: bool) -> Vec<serde_json::Value> {
    let from = match prev {
        Some(true) => "healthy",
        Some(false) => "down",
        None => "unknown",
    };
    let to = if now { "healthy" } else { "down" };
    if prev == Some(now) {
        Vec::new()
    } else if prev == Some(true) && !now {
        vec![serde_json::json!({"name": name, "from": from, "to": to, "event": "down"})]
    } else if prev == Some(false) && now {
        vec![serde_json::json!({"name": name, "from": from, "to": to, "event": "recovered"})]
    } else {
        vec![serde_json::json!({"name": name, "from": from, "to": to, "event": "initial"})]
    }
}

fn check_target(systemctl_bin: &str, target: &TargetConfig) -> (bool, String, String) {
    let service = if target.unit.is_empty() {
        "skipped".to_string()
    } else {
        match run_command_timeout(
            systemctl_bin,
            &["--user", "is-active", &target.unit],
            Duration::from_secs(10),
        ) {
            Ok(output) => {
                let trimmed = output.stdout.trim();
                if trimmed.is_empty() {
                    "unknown".to_string()
                } else {
                    trimmed.to_string()
                }
            }
            Err(err) => format!("check-error: {err}"),
        }
    };
    let (http_ok, http) = if target.url.is_empty() {
        (true, "skipped".to_string())
    } else {
        check_http(&target.url, Duration::from_secs(4))
    };
    let unit_ok = target.unit.is_empty() || service == "active";
    let healthy = unit_ok && http_ok;
    (healthy, service, http)
}

fn read_multi_state(path: &std::path::Path) -> MultiWatchState {
    let Ok(text) = fs::read_to_string(path) else {
        return MultiWatchState::default();
    };
    if text.trim().is_empty() {
        return MultiWatchState::default();
    }
    let mut state: MultiWatchState = serde_json::from_str(&text).unwrap_or_default();
    if state.version == 0 {
        state.version = default_multi_version();
    }
    state
}

fn write_multi_state(path: &std::path::Path, state: &MultiWatchState) {
    if let Ok(mut json) = serde_json::to_string_pretty(state) {
        json.push('\n');
        let _ = atomic_write_0600(path, json.as_bytes());
    }
}

fn run_multi(
    args: &Args,
    state_path: PathBuf,
    systemctl_bin: &str,
    targets: &[TargetConfig],
) -> i32 {
    let mut results: Vec<(TargetConfig, bool, String, String)> = Vec::with_capacity(targets.len());
    for t in targets {
        let (healthy, service, http) = check_target(systemctl_bin, t);
        results.push((t.clone(), healthy, service, http));
    }

    let mut transitions: Vec<serde_json::Value> = Vec::new();
    let mut prev_map: BTreeMap<String, bool> = BTreeMap::new();
    let lock_res = with_file_lock(&state_path, || {
        let mut state = read_multi_state(&state_path);
        for (t, healthy, service, http) in &results {
            let prev = state.targets.get(&t.name).map(|s| s.healthy);
            if let Some(p) = prev {
                prev_map.insert(t.name.clone(), p);
            }
            state.targets.insert(
                t.name.clone(),
                TargetState {
                    healthy: *healthy,
                    name: t.name.clone(),
                    unit: t.unit.clone(),
                    url: t.url.clone(),
                    service: service.clone(),
                    http: http.clone(),
                    checked_at: now_iso8601(),
                },
            );
        }
        state.version = default_multi_version();
        write_multi_state(&state_path, &state);
        Ok(())
    });
    if let Err(err) = lock_res {
        eprintln!("error: {err}");
        return 1;
    }

    for (t, healthy, _service, _http) in &results {
        let prev = prev_map.get(&t.name).copied();
        transitions.extend(transition_names(&t.name, prev, *healthy));
    }

    if args.json {
        let target_json: Vec<serde_json::Value> = results
            .iter()
            .map(|(t, healthy, service, http)| {
                serde_json::json!({
                    "name": t.name,
                    "unit": t.unit,
                    "url": t.url,
                    "healthy": healthy,
                    "service": service,
                    "http": http,
                })
            })
            .collect();
        let out = serde_json::json!({
            "targets": target_json,
            "transitions": transitions,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        return 0;
    }

    for (t, healthy, service, http) in &results {
        let prev = prev_map.get(&t.name).copied();
        if *healthy {
            if prev == Some(false) {
                println!("✅ {} が復旧しました", t.name);
                println!("service={service} / {http}");
            }
        } else if prev != Some(false) {
            println!("⚠️ {} がダウンしています", t.name);
            println!("service={service} / {http}");
            let port_hint = extract_url_port(&t.url)
                .map(|p| format!(" / ss -ltnp | grep {p}"))
                .unwrap_or_default();
            let unit = if t.unit.is_empty() {
                "(http only)".to_string()
            } else {
                t.unit.clone()
            };
            println!("確認: systemctl --user status {unit}{port_hint}");
        }
    }
    0
}

pub fn run(args: &Args) -> i32 {
    let systemctl_bin = args
        .systemctl_bin
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(|v| expand_tilde(v).to_string_lossy().into_owned())
        .or_else(|| {
            nonempty_env("SYSTEMCTL_BIN")
                .map(|v| expand_tilde(&v).to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| DEFAULT_SYSTEMCTL_BIN.to_string());

    let state_dir_default = || {
        args.state_dir
            .as_deref()
            .filter(|v| !v.is_empty())
            .map(expand_tilde)
            .or_else(|| nonempty_env("STATE_DIR").map(|v| expand_tilde(&v)))
            .unwrap_or_else(|| hermes_home(args.hermes_home.as_deref()).join("cache"))
    };
    let explicit_state_path = args
        .state_path
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(expand_tilde)
        .or_else(|| nonempty_env("STATE_PATH").map(|v| expand_tilde(&v)));

    let multi_mode = args.config.as_deref().filter(|s| !s.trim().is_empty()).is_some()
        || !args.targets.is_empty();
    if multi_mode {
        let targets = match load_targets(args) {
            Ok(t) => t,
            Err(err) => {
                eprintln!("error: {err}");
                return 1;
            }
        };
        if targets.is_empty() {
            eprintln!("error: no service targets configured");
            return 1;
        }
        let state_path = explicit_state_path
            .unwrap_or_else(|| state_dir_default().join("t3_services_watch_state.json"));
        return run_multi(args, state_path, &systemctl_bin, &targets);
    }

    let state_path = explicit_state_path
        .unwrap_or_else(|| state_dir_default().join("t3_service_watch_state.json"));
    let service_name = args
        .service_name
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| nonempty_env("T3_SERVICE_NAME"))
        .unwrap_or_else(|| DEFAULT_SERVICE_NAME.to_string());
    let health_url = args
        .health_url
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| nonempty_env("T3_HEALTH_URL"))
        .unwrap_or_else(|| DEFAULT_HEALTH_URL.to_string());
    run_single(args, state_path, &systemctl_bin, &service_name, &health_url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_authorities() {
        assert_eq!(split_authority("127.0.0.1:3773").unwrap(), ("127.0.0.1".to_string(), 3773));
        assert_eq!(split_authority("example.test").unwrap(), ("example.test".to_string(), 80));
        assert_eq!(split_authority("[::1]:8080").unwrap(), ("::1".to_string(), 8080));
        assert_eq!(split_authority("[::1]").unwrap(), ("::1".to_string(), 80));
    }

    #[test]
    fn parses_target_specs_with_urls() {
        let t = parse_target_spec("memory:t3-memory-daemon.service:http://127.0.0.1:18796/health").unwrap();
        assert_eq!(t.name, "memory");
        assert_eq!(t.unit, "t3-memory-daemon.service");
        assert_eq!(t.url, "http://127.0.0.1:18796/health");
        let http_only = parse_target_spec("web::http://127.0.0.1:8080/").unwrap();
        assert_eq!(http_only.unit, "");
        assert_eq!(http_only.url, "http://127.0.0.1:8080/");
        let unit_only = parse_target_spec("t3:t3code.service").unwrap();
        assert_eq!(unit_only.unit, "t3code.service");
        assert!(unit_only.url.is_empty());
        assert!(parse_target_spec("broken").is_err());
        assert!(parse_target_spec("x::").is_err());
    }
}
