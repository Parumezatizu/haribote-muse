use std::fs;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use clap::Args as ClapArgs;
use serde::Serialize;

use crate::util::{
    create_parent_dir, expand_tilde, hermes_home, nonempty_env, now_iso8601, run_command_timeout,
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
}

#[derive(Serialize)]
struct WatchState {
    healthy: bool,
    service: String,
    http: String,
    #[serde(rename = "checkedAt")]
    checked_at: String,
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

fn write_state(
    path: &std::path::Path,
    healthy: bool,
    service: &str,
    http: &str,
) {
    if create_parent_dir(path).is_err() {
        return;
    }
    let state = WatchState {
        healthy,
        service: service.to_string(),
        http: http.to_string(),
        checked_at: now_iso8601(),
    };
    if let Ok(json) = serde_json::to_string_pretty(&state) {
        let _ = fs::write(path, json);
    }
}

pub fn run(args: &Args) -> i32 {
    let state_path = args
        .state_path
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(expand_tilde)
        .or_else(|| nonempty_env("STATE_PATH").map(|v| expand_tilde(&v)))
        .unwrap_or_else(|| {
            let state_dir = args
                .state_dir
                .as_deref()
                .filter(|v| !v.is_empty())
                .map(expand_tilde)
                .or_else(|| nonempty_env("STATE_DIR").map(|v| expand_tilde(&v)))
                .unwrap_or_else(|| hermes_home(args.hermes_home.as_deref()).join("cache"));
            state_dir.join("t3_service_watch_state.json")
        });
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
    let systemctl_bin = args
        .systemctl_bin
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(|v| expand_tilde(v).to_string_lossy().into_owned())
        .or_else(|| nonempty_env("SYSTEMCTL_BIN").map(|v| expand_tilde(&v).to_string_lossy().into_owned()))
        .unwrap_or_else(|| DEFAULT_SYSTEMCTL_BIN.to_string());

    let (healthy, service, http) = check_service(&systemctl_bin, &service_name, &health_url);
    let prev = read_state(&state_path);
    let prev_healthy = prev
        .as_ref()
        .and_then(|v| v.get("healthy"))
        .and_then(|v| v.as_bool());
    write_state(&state_path, healthy, &service, &http);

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
        let port_hint = extract_url_port(&health_url)
            .map(|p| format!(" / ss -ltnp | grep {p}"))
            .unwrap_or_default();
        println!("確認: systemctl --user status {service_name}{port_hint}");
    }
    0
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
}
