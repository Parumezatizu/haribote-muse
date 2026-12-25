use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Args as ClapArgs;
use serde::Serialize;

use crate::util::{expand_tilde, nonempty_env, now_iso8601, run_command_timeout};

#[derive(ClapArgs, Debug, Default, Clone)]
pub struct Args {
    /// Repository or directory root to scan (default: current directory)
    #[arg(long)]
    pub root: Option<String>,
    /// Explicit file paths to scan (repeatable; overrides git ls-files / directory walk)
    #[arg(long = "path", action = clap::ArgAction::Append)]
    pub paths: Vec<String>,
    /// Scan all non-hidden files under --root instead of only git-tracked files
    #[arg(long)]
    pub include_untracked: bool,
    /// Machine-readable JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Finding {
    pub file: String,
    pub line: usize,
    pub kind: String,
    pub matched: String,
    pub snippet: String,
}

#[derive(Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub ok: bool,
    pub checked_at: String,
    pub root: String,
    pub scanned_files: usize,
    pub findings: Vec<Finding>,
}

const GENERIC_HOME_NAMES: [&str; 8] = [
    "user", "username", "example", "ubuntu", "runner", "you", "test", "tester",
];

fn collect_git_tracked_files(root: &Path) -> Option<Vec<PathBuf>> {
    let root_str = root.to_str()?;
    let out = run_command_timeout(
        "git",
        &["-C", root_str, "ls-files", "-z"],
        Duration::from_secs(10),
    )
    .ok()?;
    if !out.success {
        return None;
    }
    let mut files = Vec::new();
    for rel in out.stdout.split('\0') {
        if rel.is_empty() {
            continue;
        }
        let p = root.join(rel);
        if p.is_file() {
            files.push(p);
        }
    }
    files.sort();
    Some(files)
}

fn walk_dir_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries =
        fs::read_dir(dir).map_err(|e| format!("failed to read {}: {e}", dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if matches!(name.as_str(), ".git" | "target" | "__pycache__" | ".locks") {
            continue;
        }
        if path.is_dir() {
            walk_dir_files(&path, out)?;
        } else if path.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn resolve_target_files(args: &Args, root: &Path) -> Result<Vec<PathBuf>, String> {
    if !args.paths.is_empty() {
        let mut out = Vec::new();
        for raw in &args.paths {
            let p = expand_tilde(raw);
            let resolved = if p.is_absolute() { p } else { root.join(p) };
            if !resolved.exists() {
                return Err(format!("path not found: {}", resolved.display()));
            }
            if resolved.is_dir() {
                walk_dir_files(&resolved, &mut out)?;
            } else {
                out.push(resolved);
            }
        }
        out.sort();
        out.dedup();
        return Ok(out);
    }
    if !args.include_untracked {
        if let Some(tracked) = collect_git_tracked_files(root) {
            return Ok(tracked);
        }
    }
    let mut out = Vec::new();
    walk_dir_files(root, &mut out)?;
    out.sort();
    Ok(out)
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

fn check_home_paths(line: &str, env_home: Option<&str>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(home) = env_home.filter(|h| h.len() > 6 && h.starts_with('/')) {
        if line.contains(home) {
            out.push(("personal_home_path".to_string(), home.to_string()));
        }
    }
    for prefix in ["/home/", "/Users/"] {
        let mut search_from = 0usize;
        while let Some(rel) = line[search_from..].find(prefix) {
            let start = search_from + rel;
            // Ensure `/` is not part of a URL path like `https://example.com/home/foo`
            let preceded_by_url_char = start > 0
                && (line.as_bytes()[start - 1].is_ascii_alphanumeric()
                    || line.as_bytes()[start - 1] == b'.');
            let user_start = start + prefix.len();
            let bytes = line.as_bytes();
            if user_start < bytes.len() && bytes[user_start] == b'<' {
                search_from = user_start + 1;
                continue;
            }
            let mut end = user_start;
            while end < bytes.len() && is_ident_char(bytes[end]) {
                end += 1;
            }
            let user = &line[user_start..end];
            if !preceded_by_url_char
                && !user.is_empty()
                && !GENERIC_HOME_NAMES
                    .iter()
                    .any(|g| g.eq_ignore_ascii_case(user))
            {
                let matched = format!("{prefix}{user}");
                if !out.iter().any(|(_, m)| m == &matched) {
                    out.push(("personal_home_path".to_string(), matched));
                }
            }
            search_from = end.max(user_start + 1);
        }
    }
    out
}

fn check_discord_snowflakes(line: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let len = i - start;
            let prev_alnum = start > 0
                && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
            let next_alnum =
                i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_');
            // Discord snowflakes are 17-20 digits (and start with non-zero).
            if (17..=20).contains(&len) && bytes[start] != b'0' && !prev_alnum && !next_alnum {
                let token = &line[start..i];
                out.push(("discord_snowflake_id".to_string(), token.to_string()));
            }
        } else {
            i += 1;
        }
    }
    out
}

fn check_private_or_tailnet_ips(line: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
            i += 1;
        }
        let cand = line[start..i].trim_end_matches('.');
        let prev_ok = start == 0 || (!bytes[start - 1].is_ascii_alphanumeric() && bytes[start - 1] != b'.');
        if !prev_ok {
            continue;
        }
        let parts: Vec<&str> = cand.split('.').collect();
        if parts.len() != 4 {
            continue;
        }
        let octets: Option<Vec<u8>> = parts.iter().map(|p| p.parse::<u8>().ok()).collect();
        let Some(o) = octets else {
            continue;
        };
        let (a, b) = (o[0], o[1]);
        if a == 100 && (64..=127).contains(&b) {
            out.push(("tailnet_cgnat_ip".to_string(), cand.to_string()));
        } else if (a == 192 && b == 168) || (a == 172 && (16..=31).contains(&b)) {
            out.push(("private_lan_ip".to_string(), cand.to_string()));
        }
    }
    out
}

fn find_prefixed_token<'a>(line: &'a str, prefix: &str, min_rest: usize) -> Option<&'a str> {
    let idx = line.find(prefix)?;
    if idx > 0 && line.as_bytes()[idx - 1].is_ascii_alphanumeric() {
        return None;
    }
    let rest_start = idx + prefix.len();
    let bytes = line.as_bytes();
    let mut end = rest_start;
    while end < bytes.len()
        && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'))
    {
        end += 1;
    }
    if end - rest_start >= min_rest {
        Some(&line[idx..end])
    } else {
        None
    }
}

fn check_secrets(line: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (prefix, min_len, kind) in [
        ("sk-", 24usize, "secret_api_key"),
        ("ghp_", 24, "github_pat"),
        ("github_pat_", 24, "github_pat"),
        ("AIza", 35, "google_api_key"),
        ("xoxb-", 16, "slack_token"),
        ("xoxp-", 16, "slack_token"),
    ] {
        if let Some(tok) = find_prefixed_token(line, prefix, min_len) {
            let masked = if tok.len() > 10 {
                format!("{}…", &tok[..10])
            } else {
                tok.to_string()
            };
            out.push((kind.to_string(), masked));
        }
    }
    if line.contains("discord.com/api/webhooks/") || line.contains("discordapp.com/api/webhooks/") {
        if let Some(pos) = line.find("api/webhooks/") {
            let after = &line[pos + "api/webhooks/".len()..];
            let first_seg = after.split('/').next().unwrap_or("");
            if first_seg.len() >= 15 && first_seg.chars().all(|c| c.is_ascii_digit()) {
                out.push(("discord_webhook_url".to_string(), "discord webhook URL".to_string()));
            }
        }
    }
    let has_begin = line.contains("-----BEGIN ");
    let has_private_key = line.contains(&format!("PRIVATE {}-----", "KEY"));
    if has_begin && has_private_key {
        out.push(("private_key_pem".to_string(), "PEM PRIVATE KEY".to_string()));
    }
    out
}

fn redact_snippet(line: &str, matched: &str) -> String {
    let trimmed = line.trim();
    let replaced = if !matched.is_empty() && trimmed.contains(matched) {
        trimmed.replace(matched, "<REDACTED>")
    } else {
        trimmed.to_string()
    };
    if replaced.chars().count() <= 160 {
        replaced
    } else {
        let mut s: String = replaced.chars().take(160).collect();
        s.push('…');
        s
    }
}

pub fn scan_files(root: &Path, files: &[PathBuf], env_home: Option<&str>) -> Report {
    let mut findings = Vec::new();
    let mut scanned_files = 0usize;

    for file in files {
        let Ok(bytes) = fs::read(file) else {
            continue;
        };
        // Skip binary files containing NUL bytes.
        if bytes.contains(&0) {
            continue;
        }
        scanned_files += 1;
        let text = String::from_utf8_lossy(&bytes);
        let display_path = file
            .strip_prefix(root)
            .unwrap_or(file)
            .to_string_lossy()
            .into_owned();
        let is_cargo_lock = file.file_name().and_then(|n| n.to_str()) == Some("Cargo.lock");

        for (idx, line) in text.lines().enumerate() {
            let line_no = idx + 1;
            let mut hits = check_home_paths(line, env_home);
            if !is_cargo_lock {
                hits.extend(check_discord_snowflakes(line));
            }
            hits.extend(check_private_or_tailnet_ips(line));
            hits.extend(check_secrets(line));

            for (kind, matched) in hits {
                findings.push(Finding {
                    file: display_path.clone(),
                    line: line_no,
                    kind,
                    snippet: redact_snippet(line, &matched),
                    matched,
                });
            }
        }
    }

    Report {
        ok: findings.is_empty(),
        checked_at: now_iso8601(),
        root: root.to_string_lossy().into_owned(),
        scanned_files,
        findings,
    }
}

pub fn run(args: &Args) -> i32 {
    let root = args
        .root
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(expand_tilde)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let files = match resolve_target_files(args, &root) {
        Ok(f) => f,
        Err(err) => {
            eprintln!("error: {err}");
            return 2;
        }
    };
    let env_home = nonempty_env("HOME");
    let report = scan_files(&root, &files, env_home.as_deref());

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
    } else if report.ok {
        println!(
            "OK: sanitize-check passed ({} files scanned, 0 findings)",
            report.scanned_files
        );
    } else {
        eprintln!(
            "FAIL: sanitize-check detected {} finding(s) across {} scanned files:",
            report.findings.len(),
            report.scanned_files
        );
        for f in &report.findings {
            eprintln!("  - {}:{} [{}] {}", f.file, f.line, f.kind, f.snippet);
        }
    }
    if report.ok {
        0
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_personal_paths_snowflakes_tailnet_ips_and_allows_placeholders() {
        let fake_home = format!("/{}/{}", "home", "alice");
        let fake_snowflake = format!("{}{}", "123456789", "0123456789");
        let fake_tailnet = format!("{}.{}.{}.{}", 100, 90, 10, 20);
        assert!(!check_home_paths(&format!("cd {fake_home}/project"), None).is_empty());
        assert!(check_home_paths("cd ~/project/haribote-muse", None).is_empty());
        assert!(check_home_paths("cd /home/<user>/project", None).is_empty());
        assert!(check_home_paths("cd /home/user/project", None).is_empty());
        assert!(check_home_paths("https://example.com/home/page", None).is_empty());

        assert!(!check_discord_snowflakes(&format!("chat_id = \"{fake_snowflake}\"")).is_empty());
        assert!(check_discord_snowflakes("chat_id = \"<DISCORD_CHAT_ID>\"").is_empty());
        assert!(check_discord_snowflakes("sha = \"1234567890123456789abcdef\"").is_empty());

        assert!(!check_private_or_tailnet_ips(&format!("ssh {fake_tailnet}")).is_empty());
        assert!(check_private_or_tailnet_ips("http://127.0.0.1:3773/").is_empty());
    }
}
