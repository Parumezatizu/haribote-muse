use std::fs;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use serde::Serialize;

use crate::util::{
    create_parent_dir, expand_tilde, now_iso8601, run_command_timeout,
};

#[derive(Serialize)]
struct WatchState {
    healthy: bool,
    service: String,
    http: String,
    #[serde(rename = "checkedAt")]
    checked_at: String,
}

fn check_http(url: &str, timeout: Duration) -> (bool, String) {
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

fn check_service(service_name: &str) -> (bool, String, String) {
    let service = match run_command_timeout(
        "systemctl",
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
    let (http_ok, http) = check_http(
        &std::env::var("T3_HEALTH_URL").unwrap_or_else(|_| "http://127.0.0.1:3773/".to_string()),
        Duration::from_secs(4),
    );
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

pub fn run() -> i32 {
    let state_path = expand_tilde(
        &std::env::var("STATE_PATH")
            .unwrap_or_else(|_| "~/.hermes/cache/t3_service_watch_state.json".to_string()),
    );
    let service_name = std::env::var("T3_SERVICE_NAME")
        .unwrap_or_else(|_| "t3code.service".to_string());

    let (healthy, service, http) = check_service(&service_name);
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
        println!(
            "確認: systemctl --user status {service_name} / ss -ltnp | grep 3773"
        );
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
