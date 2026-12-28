//! `muse-ops secret-drop` — one-time URL form that stores a login directly into the
//! local Hermes Vault without ever printing the submitted identifier/password.
//!
//! Security model (MVP):
//! - Listens on a loopback or Tailscale/tailnet address only. Plain HTTP is acceptable
//!   only because Tailscale carries it inside WireGuard; never expose it to the public
//!   internet or a LAN.
//! - Prints a single-use URL carrying a 256-bit CSPRNG token (base64url) to stdout.
//!   Only the SHA-256 of the token is kept in memory after startup; comparisons are
//!   constant-time.
//! - The HTTP server is hand-rolled and deliberately tiny: strict HTTP/1.1 parsing,
//!   Host allow-list, 64 KiB body limit, per-connection timeout, no access logging.
//! - The form response is self-contained (no external CDN / script) with `no-store`,
//!   CSP, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`.
//! - Secrets are held in `zeroize::Zeroizing` buffers, encrypted with Fernet using the
//!   same `~/.hermes/vault/vault.key` / `vault.json.enc` layout as `agent/vault_store.py`,
//!   and written atomically under the same `.vault.lock` flock. No plaintext secret is
//!   written to a temporary file, log, argument, or environment variable.

use std::io::{self, Write as _};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use clap::Args as ClapArgs;
use rand::RngCore;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use url::Url;
use zeroize::Zeroizing;

use crate::util::{hermes_home, now_iso8601};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_TTL_SECS: u64 = 86_400;

#[derive(ClapArgs, Debug, Clone)]
pub struct Args {
    /// Vault origin to bind the login to (e.g. https://pixai.art)
    #[arg(long)]
    pub site: String,
    /// Display label for the vault item (default: site host)
    #[arg(long)]
    pub label: Option<String>,
    /// Listen address: loopback or Tailscale/tailnet IP only (default: 127.0.0.1)
    #[arg(long, default_value = "127.0.0.1")]
    pub bind: String,
    /// Listen port (0 picks a free port automatically)
    #[arg(long, default_value_t = 0)]
    pub port: u16,
    /// Seconds before the one-time URL expires (1..=86400)
    #[arg(long, default_value_t = 180)]
    pub ttl: u64,
    /// Hermes home directory (overrides HERMES_HOME; vault is under <home>/vault)
    #[arg(long)]
    pub hermes_home: Option<String>,
}

struct Outcome {
    handle: Option<String>,
    error: Option<String>,
}

pub async fn run(args: &Args) -> i32 {
    // Never let a panic payload/backtrace risk echoing request data.
    std::panic::set_hook(Box::new(|_| {
        eprintln!("secret-drop: internal error");
    }));

    let prepared = match prepare(args) {
        Ok(v) => v,
        Err((code, msg)) => {
            eprintln!("secret-drop: {msg}");
            return code;
        }
    };

    let listener = match TcpListener::bind(SocketAddr::new(prepared.bind_ip, args.port)).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!(
                "secret-drop: failed to bind {}:{}: {err}",
                prepared.bind_ip, args.port
            );
            return 1;
        }
    };
    let local_addr = match listener.local_addr() {
        Ok(a) => a,
        Err(err) => {
            eprintln!("secret-drop: failed to resolve listen address: {err}");
            return 1;
        }
    };

    let token = generate_token();
    let token_hash = hash_token(&token);
    let state = Arc::new(ServerState {
        token_hash,
        used: AtomicBool::new(false),
        in_flight: AtomicBool::new(false),
    });

    let host_for_url = format_url_host(local_addr.ip(), local_addr.port());
    let url = Zeroizing::new(format!("http://{host_for_url}/s/{}", token.as_str()));
    let expected_hosts = expected_host_headers(local_addr.ip(), local_addr.port());
    let ctx = Ctx {
        state: Arc::clone(&state),
        expected_hosts,
        origin: Arc::from(prepared.origin),
        label: Arc::from(prepared.label),
        vault_dir: Arc::new(prepared.vault_dir),
    };
    let (tx, mut rx) = mpsc::channel::<Outcome>(4);

    println!("site: {}", ctx.origin);
    println!("label: {}", ctx.label);
    println!("expires_in: {}s", args.ttl);
    println!("secret-drop url: {}", url.as_str());
    if let Err(err) = io::stdout().flush() {
        eprintln!("secret-drop: failed to flush startup info: {err}");
        return 1;
    }
    drop(url);
    drop(token);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(args.ttl);
    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(sleep);

    loop {
        tokio::select! {
            outcome = rx.recv() => {
                return match outcome {
                    Some(o) => finish_outcome(o),
                    None => {
                        eprintln!("secret-drop: internal error");
                        1
                    }
                };
            }
            _ = &mut sleep => {
                if state.in_flight.load(Ordering::SeqCst) {
                    if let Ok(Some(o)) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                        return finish_outcome(o);
                    }
                }
                eprintln!("secret-drop: TTL expired before credentials were received");
                return 1;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _peer)) => {
                        let ctx = ctx.clone();
                        let tx = tx.clone();
                        tokio::spawn(async move {
                            let _ = tokio::time::timeout(
                                CONNECTION_TIMEOUT,
                                handle_connection(stream, ctx, tx),
                            )
                            .await;
                        });
                    }
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

fn finish_outcome(outcome: Outcome) -> i32 {
    if let Some(handle) = outcome.handle {
        println!("{handle}");
        let _ = io::stdout().flush();
        0
    } else {
        let reason = outcome
            .error
            .unwrap_or_else(|| "vault save failed".to_string());
        eprintln!("secret-drop: save failed: {reason}");
        1
    }
}

struct Prepared {
    bind_ip: IpAddr,
    origin: String,
    label: String,
    vault_dir: PathBuf,
}

fn prepare(args: &Args) -> Result<Prepared, (i32, String)> {
    let bind_ip: IpAddr = args.bind.trim().parse().map_err(|_| {
        (
            2,
            format!(
                "invalid --bind '{}': specify a loopback or Tailscale/tailnet IP",
                args.bind
            ),
        )
    })?;
    if !is_allowed_bind(bind_ip) {
        return Err((
            2,
            format!(
                "--bind {bind_ip} is not allowed: only loopback (127.0.0.0/8, ::1) or Tailscale/tailnet addresses (Tailscale CGNAT 100.64/10, fd7a:115c:a1e0::/48)"
            ),
        ));
    }
    if args.ttl == 0 || args.ttl > MAX_TTL_SECS {
        return Err((
            2,
            format!("--ttl must be between 1 and {MAX_TTL_SECS} seconds"),
        ));
    }
    let (origin, default_label) = normalize_site(&args.site).map_err(|e| (2, e))?;
    let label =
        validate_label(args.label.as_deref().unwrap_or(&default_label)).map_err(|e| (2, e))?;

    let home = hermes_home(args.hermes_home.as_deref());
    let vault_dir = home.join("vault");
    if let Err(err) = vault::preflight(&vault_dir) {
        return Err((1, err));
    }
    Ok(Prepared {
        bind_ip,
        origin,
        label,
        vault_dir,
    })
}

fn is_allowed_bind(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_loopback_or_tailnet_v4(v4),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || (v6.segments()[0] == 0xfd7a
                    && v6.segments()[1] == 0x115c
                    && v6.segments()[2] == 0xa1e0)
        }
    }
}

fn is_loopback_or_tailnet_v4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    ip.is_loopback() || (a == 100 && (64..=127).contains(&b))
}

fn normalize_site(raw: &str) -> Result<(String, String), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("--site is required (e.g. https://pixai.art)".to_string());
    }
    let parsed = Url::parse(trimmed)
        .map_err(|_| format!("invalid --site '{trimmed}': expected a URL with scheme and host"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("--site must use http:// or https://".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("--site must not contain credentials".to_string());
    }
    if parsed.host().is_none() {
        return Err("--site must include a host".to_string());
    }
    let origin = parsed.origin().ascii_serialization();
    let host = parsed
        .host_str()
        .map(str::to_string)
        .unwrap_or_else(|| origin.clone());
    Ok((origin, host))
}

fn validate_label(raw: &str) -> Result<String, String> {
    let label = raw.trim();
    if label.is_empty() {
        return Err("--label must not be empty".to_string());
    }
    if label.chars().any(|c| c.is_control()) {
        return Err("--label must not contain control characters".to_string());
    }
    if label.chars().count() > 200 {
        return Err("--label is too long (max 200 characters)".to_string());
    }
    Ok(label.to_string())
}

fn generate_token() -> Zeroizing<String> {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    Zeroizing::new(URL_SAFE_NO_PAD.encode(bytes))
}

fn hash_token(token: &str) -> [u8; 32] {
    let digest = Sha256::digest(token.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn format_url_host(ip: IpAddr, port: u16) -> String {
    let host = match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    };
    if port == 80 {
        host
    } else {
        format!("{host}:{port}")
    }
}

fn expected_host_headers(ip: IpAddr, port: u16) -> Vec<String> {
    let host = match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    };
    if port == 80 {
        vec![host.clone(), format!("{host}:80")]
    } else {
        vec![format!("{host}:{port}")]
    }
}

struct ServerState {
    token_hash: [u8; 32],
    used: AtomicBool,
    in_flight: AtomicBool,
}

impl ServerState {
    fn token_matches(&self, candidate: &str) -> bool {
        let digest = hash_token(candidate);
        bool::from(digest.ct_eq(&self.token_hash))
    }
}

#[derive(Clone)]
struct Ctx {
    state: Arc<ServerState>,
    expected_hosts: Vec<String>,
    origin: Arc<str>,
    label: Arc<str>,
    vault_dir: Arc<PathBuf>,
}

struct ParsedHead {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    leftover: Vec<u8>,
}

async fn handle_connection(mut stream: TcpStream, ctx: Ctx, tx: mpsc::Sender<Outcome>) {
    if let Err(status) = process_request(&mut stream, &ctx, &tx).await {
        let body = message_page(&escape_html(&error_message(status)));
        let _ = send_response(&mut stream, status, &body).await;
    }
}

async fn process_request(
    stream: &mut TcpStream,
    ctx: &Ctx,
    tx: &mpsc::Sender<Outcome>,
) -> Result<(), u16> {
    let head = read_head(stream).await?;

    let host = single_header(&head.headers, "host").ok_or(400u16)?;
    if !ctx
        .expected_hosts
        .iter()
        .any(|expected| host.eq_ignore_ascii_case(expected))
    {
        return Err(400);
    }
    if header_present(&head.headers, "transfer-encoding") {
        return Err(400);
    }

    let is_get = head.method == "GET";
    let is_post = head.method == "POST";
    if !is_get && !is_post {
        return Err(405);
    }

    let candidate = head.target.strip_prefix("/s/").ok_or(404u16)?;
    if candidate.is_empty()
        || candidate.contains('/')
        || candidate.contains('?')
        || candidate.contains('#')
    {
        return Err(404);
    }
    if !ctx.state.token_matches(candidate) {
        return Err(403);
    }

    if is_get {
        if let Some(len) = single_header(&head.headers, "content-length") {
            if len.trim() != "0" {
                return Err(400);
            }
        }
        let page = form_page(&ctx.label, &ctx.origin);
        let _ = send_response(stream, 200, &page).await;
        return Ok(());
    }

    let content_type = single_header(&head.headers, "content-type").ok_or(415u16)?;
    let media_type = content_type.split(';').next().unwrap_or("").trim();
    if !media_type.eq_ignore_ascii_case("application/x-www-form-urlencoded") {
        return Err(415);
    }
    let content_length = single_header(&head.headers, "content-length").ok_or(411u16)?;
    if content_length.is_empty() || !content_length.bytes().all(|b| b.is_ascii_digit()) {
        return Err(400);
    }
    let content_length: usize = content_length.parse().map_err(|_| 400u16)?;
    if content_length > MAX_BODY_BYTES {
        return Err(413);
    }

    let mut body = Zeroizing::new(Vec::with_capacity(content_length));
    if head.leftover.len() >= content_length {
        body.extend_from_slice(&head.leftover[..content_length]);
    } else {
        body.extend_from_slice(&head.leftover);
        let mut chunk = Zeroizing::new([0u8; 4096]);
        while body.len() < content_length {
            let want = (content_length - body.len()).min(chunk.len());
            let n = stream.read(&mut chunk[..want]).await.map_err(|_| 400u16)?;
            if n == 0 {
                return Err(400);
            }
            body.extend_from_slice(&chunk[..n]);
        }
    }

    let creds = parse_form(&body).map_err(|_| 400u16)?;

    // Consume the token atomically before any vault work. A syntactically valid POST
    // gets exactly one attempt; concurrent or replayed POSTs are rejected.
    if ctx
        .state
        .used
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err(409);
    }
    ctx.state.in_flight.store(true, Ordering::SeqCst);

    let vault_result = vault::add_login_item(
        &ctx.vault_dir,
        &ctx.origin,
        &ctx.label,
        &creds.identifier,
        &creds.password,
    );
    drop(creds);

    match vault_result {
        Ok(handle) => {
            let visible = format!("保存しました（handle: {handle}）");
            let page = message_page(&escape_html(&visible));
            let _ = send_response(stream, 200, &page).await;
            ctx.state.in_flight.store(false, Ordering::SeqCst);
            let _ = tx
                .send(Outcome {
                    handle: Some(handle),
                    error: None,
                })
                .await;
            Ok(())
        }
        Err(reason) => {
            let visible = format!("保存に失敗しました: {reason}");
            let page = message_page(&escape_html(&visible));
            let _ = send_response(stream, 500, &page).await;
            ctx.state.in_flight.store(false, Ordering::SeqCst);
            let _ = tx
                .send(Outcome {
                    handle: None,
                    error: Some(reason),
                })
                .await;
            Ok(())
        }
    }
}

async fn read_head(stream: &mut TcpStream) -> Result<ParsedHead, u16> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            if pos > MAX_HEADER_BYTES {
                return Err(431);
            }
            let header_bytes = buf[..pos].to_vec();
            let leftover = buf[pos + 4..].to_vec();
            let mut parsed = parse_head(&header_bytes)?;
            parsed.leftover = leftover;
            return Ok(parsed);
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err(431);
        }
        let n = stream.read(&mut chunk).await.map_err(|_| 400u16)?;
        if n == 0 {
            return Err(400);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_head(bytes: &[u8]) -> Result<ParsedHead, u16> {
    let text = std::str::from_utf8(bytes).map_err(|_| 400u16)?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next().ok_or(400u16)?;
    let mut parts = request_line.split(' ');
    let method = parts.next().ok_or(400u16)?;
    let target = parts.next().ok_or(400u16)?;
    let version = parts.next().ok_or(400u16)?;
    if parts.next().is_some() || version != "HTTP/1.1" {
        return Err(400);
    }
    if method.is_empty() || !method.bytes().all(|b| b.is_ascii_uppercase() || b == b'-') {
        return Err(400);
    }
    if target.is_empty()
        || !target.starts_with('/')
        || target
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || !b.is_ascii())
    {
        return Err(400);
    }

    let mut headers: Vec<(String, String)> = Vec::new();
    let mut seen_host = false;
    let mut seen_length = false;
    let mut seen_type = false;
    let mut seen_te = false;
    for line in lines {
        if line.is_empty() || line.starts_with(' ') || line.starts_with('\t') {
            return Err(400);
        }
        let (name, value) = line.split_once(':').ok_or(400u16)?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(400);
        }
        let value = value.trim_matches(|c| c == ' ' || c == '\t');
        if value.bytes().any(|b| b < 0x20 && b != b'\t') {
            return Err(400);
        }
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "host" => {
                if seen_host {
                    return Err(400);
                }
                seen_host = true;
            }
            "content-length" => {
                if seen_length {
                    return Err(400);
                }
                seen_length = true;
            }
            "content-type" => {
                if seen_type {
                    return Err(400);
                }
                seen_type = true;
            }
            "transfer-encoding" => {
                if seen_te {
                    return Err(400);
                }
                seen_te = true;
            }
            _ => {}
        }
        headers.push((lower, value.to_string()));
    }
    Ok(ParsedHead {
        method: method.to_string(),
        target: target.to_string(),
        headers,
        leftover: Vec::new(),
    })
}

fn header_present(headers: &[(String, String)], name: &str) -> bool {
    headers.iter().any(|(k, _)| k == name)
}

fn single_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

fn error_message(status: u16) -> String {
    match status {
        400 => "リクエストが不正です".to_string(),
        403 => "このURLは無効です".to_string(),
        404 => "見つかりません".to_string(),
        405 => "許可されていないメソッドです".to_string(),
        409 => "このURLは使用済みです".to_string(),
        411 => "Content-Length が必要です".to_string(),
        413 => "リクエストが大きすぎます".to_string(),
        415 => "対応していない Content-Type です".to_string(),
        431 => "ヘッダーが大きすぎます".to_string(),
        _ => "リクエストを処理できませんでした".to_string(),
    }
}

fn error_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        _ => "Internal Server Error",
    }
}

fn build_response(status: u16, body: &str) -> String {
    let bytes = body.as_bytes();
    format!(
        "HTTP/1.1 {status} {}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store, max-age=0\r\n\
         Pragma: no-cache\r\n\
         Referrer-Policy: no-referrer\r\n\
         X-Frame-Options: DENY\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'\r\n\
         Connection: close\r\n\
         \r\n{}",
        error_reason(status),
        bytes.len(),
        body
    )
}

async fn send_response(stream: &mut TcpStream, status: u16, body: &str) -> io::Result<()> {
    let response = build_response(status, body);
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await?;
    let _ = stream.shutdown().await;
    Ok(())
}

fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

const PAGE_STYLE: &str = "\
body{margin:0;padding:24px;background:#f5f6f8;color:#1b1f24;font-family:-apple-system,BlinkMacSystemFont,'Hiragino Sans','Noto Sans JP',sans-serif;line-height:1.6}\
main{max-width:420px;margin:0 auto;background:#fff;border-radius:12px;padding:24px;box-shadow:0 2px 12px rgba(0,0,0,.08)}\
h1{font-size:1.2rem;margin:0 0 8px}\
.site{color:#57606a;font-size:.9rem;word-break:break-all;margin:0 0 20px}\
label{display:block;font-size:.9rem;margin:14px 0 6px}\
input{box-sizing:border-box;width:100%;padding:12px;font-size:1rem;border:1px solid #c9d1d9;border-radius:8px;background:#fff}\
button{margin-top:20px;width:100%;padding:12px;font-size:1rem;font-weight:600;color:#fff;background:#1f6feb;border:0;border-radius:8px}\
.note{color:#57606a;font-size:.8rem;margin:16px 0 0}\
.msg{font-size:1rem;word-break:break-word;margin:0}";

fn html_document(title: &str, inner: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"ja\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<meta name=\"referrer\" content=\"no-referrer\"><title>{}</title>\
<style>{}</style></head><body><main>{}</main></body></html>",
        escape_html(title),
        PAGE_STYLE,
        inner
    )
}

fn form_page(label: &str, origin: &str) -> String {
    let inner = format!(
        "<h1>ログイン情報を保存</h1>\
<p class=\"site\">{} — {}</p>\
<form method=\"post\" action=\"\">\
<label for=\"identifier\">ログインID（メール / ユーザー名）</label>\
<input id=\"identifier\" name=\"identifier\" type=\"text\" autocomplete=\"username\" autocapitalize=\"none\" spellcheck=\"false\" required>\
<label for=\"password\">パスワード</label>\
<input id=\"password\" name=\"password\" type=\"password\" autocomplete=\"current-password\" required>\
<button type=\"submit\">保存</button>\
</form>\
<p class=\"note\">このURLは1回限り有効です。送信後は自動的に閉じます。</p>",
        escape_html(label),
        escape_html(origin)
    );
    html_document("ログイン情報を保存", &inner)
}

fn message_page(escaped_message: &str) -> String {
    html_document(
        "secret-drop",
        &format!("<p class=\"msg\">{escaped_message}</p>"),
    )
}

struct Credentials {
    identifier: Zeroizing<String>,
    password: Zeroizing<String>,
}

fn parse_form(body: &[u8]) -> Result<Credentials, ()> {
    let mut identifier: Option<Zeroizing<String>> = None;
    let mut password: Option<Zeroizing<String>> = None;
    for pair in body.split(|&b| b == b'&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_key, raw_value) = match pair.iter().position(|&b| b == b'=') {
            Some(idx) => (&pair[..idx], &pair[idx + 1..]),
            None => (pair, &b""[..]),
        };
        let key_bytes = percent_decode(raw_key)?;
        let key = std::str::from_utf8(&key_bytes).map_err(|_| ())?;
        match key {
            "identifier" => {
                if identifier.is_some() {
                    return Err(());
                }
                let decoded = percent_decode(raw_value)?;
                let text = String::from_utf8(decoded.to_vec()).map_err(|_| ())?;
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    return Err(());
                }
                identifier = Some(Zeroizing::new(trimmed.to_string()));
            }
            "password" => {
                if password.is_some() {
                    return Err(());
                }
                let decoded = percent_decode(raw_value)?;
                let text = String::from_utf8(decoded.to_vec()).map_err(|_| ())?;
                if text.is_empty() {
                    return Err(());
                }
                password = Some(Zeroizing::new(text));
            }
            _ => {}
        }
    }
    Ok(Credentials {
        identifier: identifier.ok_or(())?,
        password: password.ok_or(())?,
    })
}

fn percent_decode(input: &[u8]) -> Result<Zeroizing<Vec<u8>>, ()> {
    let mut out = Zeroizing::new(Vec::with_capacity(input.len()));
    let mut i = 0;
    while i < input.len() {
        match input[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= input.len() {
                    return Err(());
                }
                let hi = hex_value(input[i + 1]).ok_or(())?;
                let lo = hex_value(input[i + 2]).ok_or(())?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    Ok(out)
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

mod vault {
    use super::*;
    use std::fs::{self, File, OpenOptions};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::os::unix::io::AsRawFd;

    use aes::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
    use serde::Serializer;
    use serde::ser::{SerializeMap, SerializeSeq};

    type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;
    type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

    const KEYCHAIN_ERROR: &str = "the vault key is stored in the OS keychain; run `hermes vault key migrate --to file` first, then retry";

    pub fn preflight(vault_dir: &Path) -> Result<(), String> {
        let key_path = vault_dir.join("vault.key");
        let keyref_path = vault_dir.join("vault.keyref");
        let vault_path = vault_dir.join("vault.json.enc");
        if key_path.exists() {
            let key = read_key_file(&key_path)?;
            drop(key);
            return Ok(());
        }
        if keyref_path.exists() {
            return Err(KEYCHAIN_ERROR.to_string());
        }
        if vault_path.exists()
            && fs::metadata(&vault_path)
                .map(|m| m.len() > 0)
                .unwrap_or(false)
        {
            return Err(format!(
                "vault.key is missing while {} exists; refusing to create a new key over the existing vault",
                vault_path.display()
            ));
        }
        Ok(())
    }

    pub fn add_login_item(
        vault_dir: &Path,
        origin: &str,
        label: &str,
        identifier: &str,
        password: &str,
    ) -> Result<String, String> {
        ensure_private_dir(vault_dir)?;
        let _lock = lock_vault(vault_dir)?;
        let key = load_or_create_key(vault_dir)?;
        let items = read_items(vault_dir, &key)?;

        let mut id_bytes = [0u8; 6];
        rand::rngs::OsRng.fill_bytes(&mut id_bytes);
        let item_id = format!("vault_{}", hex::encode(id_bytes));
        let created_at = now_iso8601();
        let id_type = identifier_type(identifier);
        let new_item = NewLogin {
            id: &item_id,
            kind: "login",
            label,
            origin,
            created_at: &created_at,
            identifier_type: id_type,
            identifier,
            secret: NewSecret { password },
        };

        let payload = {
            let mut payload = Zeroizing::new(Vec::new());
            {
                let mut serializer = serde_json::Serializer::new(&mut *payload);
                VaultDoc {
                    existing: &items,
                    new: &new_item,
                }
                .serialize(&mut serializer)
                .map_err(|e| format!("failed to serialize vault data: {e}"))?;
            }
            payload
        };
        let encrypted = fernet_encrypt(&key, &payload)?;
        atomic_write_private_syncdir(&vault_dir.join("vault.json.enc"), encrypted.as_bytes())?;
        Ok(item_id)
    }

    fn identifier_type(identifier: &str) -> &'static str {
        if identifier.contains('@') {
            "email"
        } else if looks_like_phone(identifier) {
            "phone"
        } else {
            "username"
        }
    }

    fn looks_like_phone(identifier: &str) -> bool {
        let mut digits = 0usize;
        for (idx, ch) in identifier.chars().enumerate() {
            match ch {
                '0'..='9' => digits += 1,
                ' ' | '.' | '(' | ')' | '-' => {}
                '+' if idx == 0 || (idx == 1 && identifier.starts_with('(')) => {}
                _ => return false,
            }
        }
        digits >= 7
    }

    #[derive(Serialize)]
    struct NewSecret<'a> {
        password: &'a str,
    }

    #[derive(Serialize)]
    struct NewLogin<'a> {
        id: &'a str,
        kind: &'a str,
        label: &'a str,
        origin: &'a str,
        created_at: &'a str,
        identifier_type: &'a str,
        identifier: &'a str,
        secret: NewSecret<'a>,
    }

    struct ItemsWithNew<'a> {
        existing: &'a [Value],
        new: &'a NewLogin<'a>,
    }

    impl Serialize for ItemsWithNew<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut seq = serializer.serialize_seq(Some(self.existing.len() + 1))?;
            for item in self.existing {
                seq.serialize_element(item)?;
            }
            seq.serialize_element(self.new)?;
            seq.end()
        }
    }

    struct VaultDoc<'a> {
        existing: &'a [Value],
        new: &'a NewLogin<'a>,
    }

    impl Serialize for VaultDoc<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(2))?;
            map.serialize_entry("version", &1u8)?;
            map.serialize_entry(
                "items",
                &ItemsWithNew {
                    existing: self.existing,
                    new: self.new,
                },
            )?;
            map.end()
        }
    }

    fn ensure_private_dir(dir: &Path) -> Result<(), String> {
        fs::create_dir_all(dir)
            .map_err(|e| format!("failed to create vault directory {}: {e}", dir.display()))?;
        let meta = fs::metadata(dir)
            .map_err(|e| format!("failed to inspect vault directory {}: {e}", dir.display()))?;
        if !meta.is_dir() {
            return Err(format!("vault path {} is not a directory", dir.display()));
        }
        if meta.permissions().mode() & 0o777 != 0o700 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("failed to secure vault directory {}: {e}", dir.display()))?;
        }
        Ok(())
    }

    struct VaultLock {
        _file: File,
    }

    fn lock_vault(vault_dir: &Path) -> Result<VaultLock, String> {
        let path = vault_dir.join(".vault.lock");
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true);
        opts.mode(0o600);
        let file = opts
            .open(&path)
            .map_err(|e| format!("failed to open vault lock {}: {e}", path.display()))?;
        let fd = file.as_raw_fd();
        loop {
            // SAFETY: `fd` is a valid open descriptor for the lifetime of `file`.
            let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
            if rc == 0 {
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("failed to lock vault {}: {err}", path.display()));
        }
        Ok(VaultLock { _file: file })
    }

    fn read_key_file(path: &Path) -> Result<Zeroizing<Vec<u8>>, String> {
        let raw = Zeroizing::new(
            fs::read(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?,
        );
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        let trimmed = std::str::from_utf8(&raw)
            .map_err(|_| format!("{} is not a valid Fernet key", path.display()))?
            .trim();
        let decoded = URL_SAFE
            .decode(trimmed)
            .or_else(|_| URL_SAFE_NO_PAD.decode(trimmed))
            .map_err(|_| format!("{} is not a valid Fernet key", path.display()))?;
        if decoded.len() != 32 {
            return Err(format!("{} is not a valid Fernet key", path.display()));
        }
        Ok(Zeroizing::new(decoded))
    }

    fn load_or_create_key(vault_dir: &Path) -> Result<Zeroizing<Vec<u8>>, String> {
        let key_path = vault_dir.join("vault.key");
        let keyref_path = vault_dir.join("vault.keyref");
        let vault_path = vault_dir.join("vault.json.enc");
        if key_path.exists() {
            return read_key_file(&key_path);
        }
        if keyref_path.exists() {
            return Err(KEYCHAIN_ERROR.to_string());
        }
        if vault_path.exists()
            && fs::metadata(&vault_path)
                .map(|m| m.len() > 0)
                .unwrap_or(false)
        {
            return Err(format!(
                "vault.key is missing while {} exists; refusing to create a new key over the existing vault",
                vault_path.display()
            ));
        }
        let mut key = Zeroizing::new(vec![0u8; 32]);
        rand::rngs::OsRng.fill_bytes(&mut key[..]);
        let encoded = Zeroizing::new(URL_SAFE.encode(&key[..]));
        atomic_write_private_syncdir(&key_path, encoded.as_bytes())?;
        Ok(key)
    }

    fn read_items(vault_dir: &Path, key: &[u8]) -> Result<Vec<Value>, String> {
        let path = vault_dir.join("vault.json.enc");
        if !path.exists() {
            return Ok(Vec::new());
        }
        let blob = Zeroizing::new(
            fs::read(&path).map_err(|e| format!("failed to read {}: {e}", path.display()))?,
        );
        if blob.is_empty() {
            return Ok(Vec::new());
        }
        let text = std::str::from_utf8(&blob)
            .map_err(|_| "vault file is corrupted (not UTF-8)".to_string())?
            .trim();
        let plaintext = fernet_decrypt(key, text)?;
        let mut root: Value = serde_json::from_slice(&plaintext)
            .map_err(|_| "vault file is corrupted (invalid JSON)".to_string())?;
        let obj = root
            .as_object_mut()
            .ok_or_else(|| "vault file is corrupted (unexpected shape)".to_string())?;
        match obj.remove("items") {
            None => Ok(Vec::new()),
            Some(Value::Array(items)) => Ok(items),
            Some(_) => Err("vault file is corrupted (unexpected shape)".to_string()),
        }
    }

    fn atomic_write_private_syncdir(path: &Path, content: &[u8]) -> Result<(), String> {
        let parent = path
            .parent()
            .ok_or_else(|| "invalid vault path".to_string())?;
        ensure_private_dir(parent)?;
        let mut suffix = [0u8; 8];
        rand::rngs::OsRng.fill_bytes(&mut suffix);
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
        let tmp = parent.join(format!(
            ".{name}.tmp-{}-{}",
            std::process::id(),
            hex::encode(suffix)
        ));
        let result = (|| -> Result<(), String> {
            let mut opts = OpenOptions::new();
            opts.create_new(true).write(true);
            opts.mode(0o600);
            let mut file = opts
                .open(&tmp)
                .map_err(|e| format!("failed to create temporary vault file: {e}"))?;
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
            file.write_all(content)
                .map_err(|e| format!("failed to write temporary vault file: {e}"))?;
            file.flush()
                .map_err(|e| format!("failed to flush temporary vault file: {e}"))?;
            file.sync_all()
                .map_err(|e| format!("failed to sync temporary vault file: {e}"))?;
            drop(file);
            fs::rename(&tmp, path)
                .map_err(|e| format!("failed to replace {}: {e}", path.display()))?;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
            let dir = File::open(parent)
                .map_err(|e| format!("failed to open vault directory for fsync: {e}"))?;
            dir.sync_all()
                .map_err(|e| format!("failed to fsync vault directory: {e}"))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
        const BLOCK: usize = 64;
        let mut key_block = Zeroizing::new([0u8; BLOCK]);
        if key.len() > BLOCK {
            let digest = Sha256::digest(key);
            key_block[..32].copy_from_slice(&digest);
        } else {
            key_block[..key.len()].copy_from_slice(key);
        }
        let mut inner_pad = Zeroizing::new([0x36u8; BLOCK]);
        let mut outer_pad = Zeroizing::new([0x5cu8; BLOCK]);
        for i in 0..BLOCK {
            inner_pad[i] ^= key_block[i];
            outer_pad[i] ^= key_block[i];
        }
        let mut inner = Sha256::new();
        inner.update(&inner_pad[..]);
        inner.update(data);
        let inner_hash = inner.finalize();
        let mut outer = Sha256::new();
        outer.update(&outer_pad[..]);
        outer.update(inner_hash);
        let out = outer.finalize();
        let mut tag = [0u8; 32];
        tag.copy_from_slice(&out);
        tag
    }

    fn fernet_encrypt(key: &[u8], plaintext: &[u8]) -> Result<String, String> {
        if key.len() != 32 {
            return Err("vault key has an invalid length".to_string());
        }
        let signing_key = &key[..16];
        let encryption_key = &key[16..];
        let mut iv = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut iv);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "system clock is before UNIX epoch".to_string())?
            .as_secs();

        let pad_len = 16 - (plaintext.len() % 16);
        let mut buf = Zeroizing::new(vec![0u8; plaintext.len() + pad_len]);
        buf[..plaintext.len()].copy_from_slice(plaintext);
        let ct_len = {
            let enc = Aes128CbcEnc::new(encryption_key.into(), &iv.into());
            let ct = enc
                .encrypt_padded_mut::<Pkcs7>(&mut buf, plaintext.len())
                .map_err(|_| "vault encryption failed".to_string())?;
            ct.len()
        };

        let mut token = Vec::with_capacity(1 + 8 + 16 + ct_len + 32);
        token.push(0x80);
        token.extend_from_slice(&timestamp.to_be_bytes());
        token.extend_from_slice(&iv);
        token.extend_from_slice(&buf[..ct_len]);
        let tag = hmac_sha256(signing_key, &token);
        token.extend_from_slice(&tag);
        Ok(URL_SAFE.encode(&token))
    }

    fn fernet_decrypt(key: &[u8], token_b64: &str) -> Result<Zeroizing<Vec<u8>>, String> {
        const DECRYPT_ERROR: &str =
            "vault file could not be decrypted (key mismatch or corruption)";
        if key.len() != 32 {
            return Err("vault key has an invalid length".to_string());
        }
        let raw = URL_SAFE
            .decode(token_b64)
            .or_else(|_| URL_SAFE_NO_PAD.decode(token_b64))
            .map_err(|_| DECRYPT_ERROR.to_string())?;
        if raw.len() < 1 + 8 + 16 + 16 + 32 || raw[0] != 0x80 {
            return Err(DECRYPT_ERROR.to_string());
        }
        let (body, tag) = raw.split_at(raw.len() - 32);
        let expected_tag = hmac_sha256(&key[..16], body);
        if !bool::from(expected_tag.ct_eq(tag)) {
            return Err(DECRYPT_ERROR.to_string());
        }
        let mut iv = [0u8; 16];
        iv.copy_from_slice(&body[9..25]);
        let ciphertext = &body[25..];
        if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
            return Err(DECRYPT_ERROR.to_string());
        }
        let mut buf = Zeroizing::new(ciphertext.to_vec());
        let pt_len = {
            let dec = Aes128CbcDec::new((&key[16..]).into(), &iv.into());
            let pt = dec
                .decrypt_padded_mut::<Pkcs7>(&mut buf)
                .map_err(|_| DECRYPT_ERROR.to_string())?;
            pt.len()
        };
        buf.truncate(pt_len);
        Ok(buf)
    }

    #[cfg(test)]
    pub(super) fn decrypt_for_test(key: &[u8], token: &str) -> Result<Zeroizing<Vec<u8>>, String> {
        fernet_decrypt(key, token)
    }

    #[cfg(test)]
    pub(super) fn identifier_type_for_test(identifier: &str) -> &'static str {
        identifier_type(identifier)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const STATIC_KEY_B64: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    const STATIC_TOKEN: &str = "gAAAAABrMP5iFstWQvT27-ypZN-tdwBUBn8URzsHwftFN_FAK30vrw2uxzbBrHw4d48ThXvpGAzYkxDHCZbgGY8rkoEdM-vbBxmt3jF5QPjg90ACaSswu-DKfXaK2rGbQ_Ki_jKZdkk37SPnT9KJo1oOnufANlSK_0KGqtTN_n8EdlVBlg8oT7S-uz8c5K06hs45mEiUMnRCeqNW9V5b7P-2M5mltvXoc-J3w8Qf5Xwu5LG7O5f0NKyfdIVwiBnb3zgw-1Gs5yD5SVQ6-R-Y4kf8bjumSm0_exo1GsIKzx85Nsq9kNXfVTdKAjsrUDhIwEVNy1BhN2vkxVKdKk6vnu6ZuUseneD7D1bX7FbQoMcySjkP9rcPBbjex7yWLHRZnqtx6FvVUY5dmRaV1LUcLMa5YMqbvLdiF_IsYhX3BylK9dUsbORV2HR58Gp0dkcGrkMWlpwoh-Jg3ub35KyWPsYJlbsjzHc-Wg==";

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "secret-drop-unit-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn static_key() -> Vec<u8> {
        URL_SAFE.decode(STATIC_KEY_B64).unwrap()
    }

    #[test]
    fn bind_allow_list_only_loopback_and_tailnet() {
        let allowed: [IpAddr; 7] = [
            "127.0.0.1".parse().unwrap(),
            "127.42.0.9".parse().unwrap(),
            "::1".parse().unwrap(),
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(100, 125, 43, 109)),
            IpAddr::V4(Ipv4Addr::new(100, 127, 255, 254)),
            "fd7a:115c:a1e0::1".parse().unwrap(),
        ];
        for ip in allowed {
            assert!(is_allowed_bind(ip), "{ip} should be allowed");
        }
        let denied: [IpAddr; 10] = [
            "0.0.0.0".parse().unwrap(),
            "::".parse().unwrap(),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)),
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(100, 63, 255, 255)),
            IpAddr::V4(Ipv4Addr::new(100, 128, 0, 1)),
            "8.8.8.8".parse().unwrap(),
            "fd00::1".parse().unwrap(),
            "fe80::1".parse().unwrap(),
        ];
        for ip in denied {
            assert!(!is_allowed_bind(ip), "{ip} should be denied");
        }
    }

    #[test]
    fn origin_normalization_matches_vault_rules() {
        assert_eq!(
            normalize_site("https://pixai.art/login?x=1").unwrap().0,
            "https://pixai.art"
        );
        assert_eq!(
            normalize_site("https://PIXAI.ART:443/").unwrap().0,
            "https://pixai.art"
        );
        assert_eq!(
            normalize_site("http://example.com:80/a").unwrap().0,
            "http://example.com"
        );
        assert_eq!(
            normalize_site("http://example.com:8080/a").unwrap().0,
            "http://example.com:8080"
        );
        assert_eq!(
            normalize_site("https://[FD00:0DB8:0:0::1]:443/x")
                .unwrap()
                .0,
            "https://[fd00:db8::1]"
        );
        assert!(normalize_site("").is_err());
        assert!(normalize_site("pixai.art").is_err());
        assert!(normalize_site("ftp://example.com").is_err());
        assert!(normalize_site("https://user:pass@example.com").is_err());
    }

    #[test]
    fn token_comparison_is_exact_and_token_is_high_entropy() {
        let token = generate_token();
        assert_eq!(token.len(), 43);
        assert!(
            token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        let state = ServerState {
            token_hash: hash_token(&token),
            used: AtomicBool::new(false),
            in_flight: AtomicBool::new(false),
        };
        assert!(state.token_matches(&token));
        assert!(!state.token_matches(""));
        assert!(!state.token_matches(&token[..token.len() - 1]));
        let mut altered = token.to_string();
        altered.push('A');
        assert!(!state.token_matches(&altered));
        let other = generate_token();
        assert_ne!(token.as_str(), other.as_str());
    }

    #[test]
    fn token_can_only_be_claimed_once() {
        let state = ServerState {
            token_hash: hash_token("dummy-token"),
            used: AtomicBool::new(false),
            in_flight: AtomicBool::new(false),
        };
        assert!(
            state
                .used
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        );
        assert!(
            state
                .used
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        );
        assert!(state.used.load(Ordering::SeqCst));
    }

    #[test]
    fn fernet_decrypts_python_cryptography_vector_and_roundtrips() {
        let key = static_key();
        let plaintext =
            vault::decrypt_for_test(&key, STATIC_TOKEN).expect("static Python Fernet token");
        let root: Value = serde_json::from_slice(&plaintext).unwrap();
        assert_eq!(root["version"], 1);
        assert_eq!(root["items"][0]["id"], "vault_testexisting001");
        assert_eq!(root["items"][0]["identifier"], "existing@example.test");
        assert_eq!(
            root["items"][0]["secret"]["password"],
            "dummy-existing-pass"
        );

        // Roundtrip through our encryptor/decryptor and tamper detection.
        let dir = temp_dir("fernet-roundtrip");
        let vault_dir = dir.join("vault");
        fs::create_dir_all(&vault_dir).unwrap();
        fs::write(vault_dir.join("vault.key"), STATIC_KEY_B64).unwrap();
        fs::write(vault_dir.join("vault.json.enc"), STATIC_TOKEN).unwrap();
        let handle = vault::add_login_item(
            &vault_dir,
            "https://pixai.art",
            "PixAI",
            "dummy@example.test",
            "DUMMY-NEW-PASS",
        )
        .unwrap();
        assert!(handle.starts_with("vault_"));
        assert_eq!(handle.len(), "vault_".len() + 12);
        let new_blob = fs::read_to_string(vault_dir.join("vault.json.enc")).unwrap();
        let decrypted = vault::decrypt_for_test(&key, new_blob.trim()).unwrap();
        let root: Value = serde_json::from_slice(&decrypted).unwrap();
        assert_eq!(root["items"].as_array().unwrap().len(), 2);
        assert_eq!(root["items"][0]["id"], "vault_testexisting001");
        assert_eq!(
            root["items"][0]["secret"]["password"],
            "dummy-existing-pass"
        );
        assert_eq!(root["items"][1]["id"], handle);
        assert_eq!(root["items"][1]["kind"], "login");
        assert_eq!(root["items"][1]["label"], "PixAI");
        assert_eq!(root["items"][1]["origin"], "https://pixai.art");
        assert_eq!(root["items"][1]["identifier_type"], "email");
        assert_eq!(root["items"][1]["identifier"], "dummy@example.test");
        assert_eq!(root["items"][1]["secret"]["password"], "DUMMY-NEW-PASS");
        assert!(!new_blob.contains("DUMMY-NEW-PASS"));
        assert!(!new_blob.contains("dummy@example.test"));

        // Tampering with the token must fail authentication.
        let mut tampered = new_blob.trim().to_string();
        let last = tampered.pop().unwrap();
        tampered.push(if last == 'A' { 'B' } else { 'A' });
        assert!(vault::decrypt_for_test(&key, &tampered).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn add_login_item_creates_private_files_and_preserves_existing_items() {
        let dir = temp_dir("vault-perms");
        let vault_dir = dir.join("vault");
        fs::create_dir_all(&vault_dir).unwrap();
        fs::write(vault_dir.join("vault.key"), STATIC_KEY_B64).unwrap();
        fs::write(vault_dir.join("vault.json.enc"), STATIC_TOKEN).unwrap();
        let handle = vault::add_login_item(
            &vault_dir,
            "https://example.org",
            "Example",
            "dummy-user",
            "DUMMY-SECRET-123",
        )
        .unwrap();
        assert!(handle.starts_with("vault_"));
        let key_raw = fs::read_to_string(vault_dir.join("vault.key")).unwrap();
        assert_eq!(key_raw, STATIC_KEY_B64, "existing key must not be replaced");
        let vault_blob = fs::read_to_string(vault_dir.join("vault.json.enc")).unwrap();
        assert!(!vault_blob.contains("DUMMY-SECRET-123"));
        assert!(!vault_blob.contains("dummy-user"));
        // No leftover temp files in the vault directory.
        let names: Vec<String> = fs::read_dir(&vault_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().all(|n| !n.contains(".tmp-")),
            "leftover temp: {names:?}"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn keychain_only_vault_is_rejected_without_mutation() {
        let dir = temp_dir("keychain");
        let vault_dir = dir.join("vault");
        fs::create_dir_all(&vault_dir).unwrap();
        fs::write(vault_dir.join("vault.keyref"), "{}").unwrap();
        let err = vault::preflight(&vault_dir).unwrap_err();
        assert!(err.contains("keychain"), "{err}");
        assert!(!vault_dir.join("vault.key").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn form_parser_decodes_and_rejects_missing_or_duplicate_fields() {
        let creds =
            parse_form(b"identifier=dummy%40example.test&password=DUMMY%2Bpass+word").unwrap();
        assert_eq!(creds.identifier.as_str(), "dummy@example.test");
        assert_eq!(creds.password.as_str(), "DUMMY+pass word");
        assert!(parse_form(b"identifier=a&password=").is_err());
        assert!(parse_form(b"identifier=&password=b").is_err());
        assert!(parse_form(b"identifier=a").is_err());
        assert!(parse_form(b"password=b").is_err());
        assert!(parse_form(b"identifier=a&identifier=b&password=c").is_err());
        assert!(parse_form(b"identifier=a&password=%ZZ").is_err());
        assert!(parse_form(b"identifier=%FF&password=c").is_err());
    }

    #[test]
    fn html_escape_blocks_markup() {
        assert_eq!(
            escape_html("<script>&\"'"),
            "&lt;script&gt;&amp;&quot;&#x27;"
        );
        let page = form_page("<b>label</b>", "https://example.test");
        assert!(!page.contains("<b>label</b>"));
        assert!(page.contains("&lt;b&gt;label&lt;/b&gt;"));
        assert!(!page.contains("<script"));
    }

    #[test]
    fn identifier_type_matches_hermes_heuristic() {
        assert_eq!(vault::identifier_type_for_test("a@b.test"), "email");
        assert_eq!(vault::identifier_type_for_test("dummy-user"), "username");
        assert_eq!(vault::identifier_type_for_test("+81 90-1234-5678"), "phone");
        assert_eq!(vault::identifier_type_for_test("12345"), "username");
    }
}
