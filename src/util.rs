use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct CmdOutput {
    pub stdout: String,
    #[allow(dead_code)]
    pub stderr: String,
    #[allow(dead_code)]
    pub success: bool,
}

/// Expand a leading `~` or `~/` using HOME. Other paths are returned unchanged.
pub fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        return env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(path));
    }
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(path)
}

/// Resolve an executable on PATH (or accept an explicit path containing `/`).
pub fn which(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return if p.is_file() { Some(p) } else { None };
    }
    let path = env::var_os("PATH")?;
    for dir in env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn nonempty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.is_empty())
}

pub fn hermes_home(cli_override: Option<&str>) -> PathBuf {
    let raw = cli_override
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| nonempty_env("HERMES_HOME"))
        .unwrap_or_else(|| "~/.hermes".to_string());
    expand_tilde(&raw)
}

pub fn parse_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

pub fn csv_env(name: &str, default: &str) -> Vec<String> {
    let raw = nonempty_env(name).unwrap_or_else(|| default.to_string());
    parse_csv(&raw)
}

/// Run a command, capture stdout/stderr, and kill it if it exceeds `timeout`.
pub fn run_command_timeout(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<CmdOutput, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;

    let mut child_stdout = child.stdout.take().expect("piped stdout");
    let mut child_stderr = child.stderr.take().expect("piped stderr");

    let stdout_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = child_stdout.read_to_end(&mut buf);
        buf
    });
    let stderr_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = child_stderr.read_to_end(&mut buf);
        buf
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    // Let reader threads drain after the process exits.
                    let _ = stdout_reader.join();
                    let _ = stderr_reader.join();
                    return Err("timed out".to_string());
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(e.to_string());
            }
        }
    };

    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    Ok(CmdOutput {
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        success: status.success(),
    })
}

pub fn set_dir_mode_0700(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let sys_tmp = env::temp_dir();
        if path == Path::new("/") || path == sys_tmp.as_path() {
            return;
        }
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
}

pub fn set_file_mode_0600(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
}

/// Ensure `path` exists as a directory with mode `0700` (including any newly
/// created intermediate directories).
pub fn ensure_private_dir(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    let mut missing_ancestors: Vec<PathBuf> = Vec::new();
    let mut cur: Option<&Path> = Some(path);
    while let Some(p) = cur {
        if p.as_os_str().is_empty() || p.exists() {
            break;
        }
        missing_ancestors.push(p.to_path_buf());
        cur = p.parent();
    }
    fs::create_dir_all(path).map_err(|e| format!("failed to create {}: {e}", path.display()))?;
    for created in missing_ancestors.iter().rev() {
        set_dir_mode_0700(created);
    }
    set_dir_mode_0700(path);
    Ok(())
}

/// Create parent directories if needed (with mode 0700, ignoring an empty parent).
#[allow(dead_code)]
pub fn create_parent_dir(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let mut missing_ancestors: Vec<PathBuf> = Vec::new();
            let mut cur: Option<&Path> = Some(parent);
            while let Some(p) = cur {
                if p.as_os_str().is_empty() || p.exists() {
                    break;
                }
                missing_ancestors.push(p.to_path_buf());
                cur = p.parent();
            }
            fs::create_dir_all(parent)?;
            for created in missing_ancestors.iter().rev() {
                set_dir_mode_0700(created);
            }
            set_dir_mode_0700(parent);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn dir_owned_by_current_user(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let sys_tmp = env::temp_dir();
    if path == Path::new("/") || path == sys_tmp.as_path() {
        return false;
    }
    // SAFETY: `geteuid` has no preconditions and is thread-safe.
    let euid = unsafe { libc::geteuid() };
    fs::metadata(path).map(|m| m.uid() == euid).unwrap_or(false)
}

#[cfg(not(unix))]
fn dir_owned_by_current_user(path: &Path) -> bool {
    path != Path::new("/") && path != env::temp_dir().as_path()
}

/// Compute a deterministic sidecar lock path for `target` inside a private
/// `.locks/` directory (`0700`) without polluting leaf collection directories
/// like `error-watch/` or `tasks/<id>/`.
pub fn lock_path_for(target: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};

    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let canonical_parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    let file_name = target
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "state".to_string());
    let canonical_target = canonical_parent.join(&file_name);

    // 1. If an ancestor directory is named `muse-ops`, place `.locks` under it.
    let mut muse_ops_anc: Option<PathBuf> = None;
    for anc in canonical_parent.ancestors() {
        if anc.file_name().and_then(|n| n.to_str()) == Some("muse-ops") {
            muse_ops_anc = Some(anc.to_path_buf());
            break;
        }
    }
    let lock_root = if let Some(root) = muse_ops_anc {
        root
    } else {
        // 2. Avoid placing lock files directly inside `error-watch` or `tasks[/<id>]`.
        let p_name = canonical_parent.file_name().and_then(|n| n.to_str());
        let gp = canonical_parent.parent();
        let gp_name = gp.and_then(|p| p.file_name()).and_then(|n| n.to_str());
        if matches!(p_name, Some("error-watch" | "tasks")) {
            gp.filter(|p| dir_owned_by_current_user(p))
                .map(Path::to_path_buf)
                .unwrap_or_else(|| canonical_parent.clone())
        } else if gp_name == Some("tasks") {
            gp.and_then(Path::parent)
                .filter(|p| dir_owned_by_current_user(p))
                .map(Path::to_path_buf)
                .unwrap_or_else(|| canonical_parent.clone())
        } else {
            canonical_parent
        }
    };

    let digest = Sha256::digest(canonical_target.to_string_lossy().as_bytes());
    let hash = hex::encode(&digest[..16]);
    lock_root.join(".locks").join(format!("{hash}.lock"))
}

pub struct FileLock {
    _file: fs::File,
}

/// Acquire an advisory exclusive `flock` on a persistent sidecar `.lock` file
/// for `target`. Released automatically when the returned `FileLock` drops.
pub fn acquire_file_lock(target: &Path) -> Result<FileLock, String> {
    if let Some(target_parent) = target.parent() {
        if !target_parent.as_os_str().is_empty() {
            ensure_private_dir(target_parent)?;
        }
    }
    let lock_path = lock_path_for(target);
    if let Some(parent) = lock_path.parent() {
        if !parent.as_os_str().is_empty() {
            ensure_private_dir(parent)?;
        }
    }
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(&lock_path)
        .map_err(|e| format!("failed to open lock {}: {e}", lock_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::io::AsRawFd;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        let fd = file.as_raw_fd();
        loop {
            // SAFETY: `fd` is a valid open file descriptor for the duration of this call.
            let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
            if rc == 0 {
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("failed to flock {}: {err}", lock_path.display()));
        }
    }
    Ok(FileLock { _file: file })
}

pub fn with_file_lock<T, F>(target: &Path, f: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String>,
{
    let _guard = acquire_file_lock(target)?;
    f()
}

/// Atomically write `content` to `path` via a unique temp file (`0600`) + `sync_all` + `rename`,
/// ensuring parent directory exists with mode `0700`.
pub fn atomic_write_0600(path: &Path, content: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            ensure_private_dir(parent)?;
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let tmp = path.with_file_name(format!(
        ".{file_name}.tmp-{}-{seq}-{nanos}",
        std::process::id()
    ));
    let write_result = (|| -> Result<(), String> {
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp)
            .map_err(|e| format!("failed to create {}: {e}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
        file.write_all(content)
            .map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
        file.flush()
            .map_err(|e| format!("failed to flush {}: {e}", tmp.display()))?;
        file.sync_all()
            .map_err(|e| format!("failed to sync {}: {e}", tmp.display()))?;
        drop(file);
        fs::rename(&tmp, path)
            .map_err(|e| format!("failed to replace {}: {e}", path.display()))?;
        set_file_mode_0600(path);
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_result
}

/// Acquire `flock` for `path` and atomically write `content` (`0700` dir, `0600` file).
pub fn atomic_write_locked(path: &Path, content: &[u8]) -> Result<(), String> {
    with_file_lock(path, || atomic_write_0600(path, content))
}

/// Acquire `flock` for `path` and append `bytes` with `0700` dir / `0600` file permissions.
pub fn append_locked_0600(path: &Path, bytes: &[u8]) -> Result<(), String> {
    with_file_lock(path, || {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                ensure_private_dir(parent)?;
            }
        }
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(path)
            .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
        file.write_all(bytes)
            .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
        file.flush()
            .map_err(|e| format!("failed to flush {}: {e}", path.display()))?;
        file.sync_all()
            .map_err(|e| format!("failed to sync {}: {e}", path.display()))?;
        Ok(())
    })
}

/// True when a JSON value would be truthy in Python (`pendingRequestCount` etc.).
pub fn json_truthy(value: Option<&serde_json::Value>) -> bool {
    match value {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::Number(n)) => n.as_f64().map(|v| v != 0.0).unwrap_or(true),
        Some(serde_json::Value::String(s)) => !s.is_empty(),
        Some(serde_json::Value::Array(a)) => !a.is_empty(),
        Some(serde_json::Value::Object(o)) => !o.is_empty(),
    }
}

/// Extract a non-negative count from a JSON field (`pendingBackgroundTasks`,
/// `pendingRequestCount`, etc.) supporting numbers, arrays, booleans, and numeric strings.
pub fn json_count(value: Option<&serde_json::Value>) -> u64 {
    match value {
        None | Some(serde_json::Value::Null) => 0,
        Some(serde_json::Value::Bool(b)) => u64::from(*b),
        Some(serde_json::Value::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_i64().filter(|&v| v > 0).map(|v| v as u64))
            .unwrap_or(0),
        Some(serde_json::Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
        Some(serde_json::Value::Array(a)) => a.len() as u64,
        Some(serde_json::Value::Object(o)) => u64::from(!o.is_empty()),
    }
}

/// Return current UTC time as RFC3339 with microsecond precision (`+00:00`).
pub fn now_iso8601() -> String {
    let dur = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs() as i64;
    let micros = dur.subsec_micros();
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{micros:06}+00:00"
    )
}

/// Convert days since 1970-01-01 into a proleptic Gregorian (year, month, day).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    if m <= 2 {
        y += 1;
    }
    (y, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_formats_as_rfc3339() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        let now = now_iso8601();
        assert!(now.ends_with("+00:00"));
        assert_eq!(now.len(), "2024-01-01T00:00:00.000000+00:00".len());
    }

    #[test]
    fn truthy_matches_python_semantics() {
        assert!(!json_truthy(None));
        assert!(!json_truthy(Some(&serde_json::json!(null))));
        assert!(!json_truthy(Some(&serde_json::json!(0))));
        assert!(!json_truthy(Some(&serde_json::json!(""))));
        assert!(json_truthy(Some(&serde_json::json!(1))));
        assert!(json_truthy(Some(&serde_json::json!(true))));
        assert!(json_truthy(Some(&serde_json::json!("x"))));
    }
}
