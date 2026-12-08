//! Small helpers: /proc introspection and shell quoting.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// argv of a process, read from /proc/<pid>/cmdline.
pub fn proc_cmdline(pid: i32) -> Vec<String> {
    let Ok(bytes) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return Vec::new();
    };
    bytes
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

/// Working directory of a process, read from /proc/<pid>/cwd.
pub fn proc_cwd(pid: i32) -> Option<String> {
    std::fs::read_link(format!("/proc/{pid}/cwd"))
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

/// True when `path` points to an executable regular file.
pub fn is_executable(path: &str) -> bool {
    let p = Path::new(path);
    if !p.is_absolute() {
        return false;
    }
    match std::fs::metadata(p) {
        Ok(md) => md.is_file() && md.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

/// Quote a single argument for /bin/sh.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:@+=,".contains(c))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Build a `cd <cwd> && exec <argv...>` shell command.
pub fn shell_command(cwd: Option<&str>, argv: &[String]) -> String {
    let mut out = String::new();
    if let Some(dir) = cwd {
        if !dir.is_empty() {
            out.push_str("cd ");
            out.push_str(&shell_quote(dir));
            out.push_str(" && ");
        }
    }
    out.push_str("exec");
    for arg in argv {
        out.push(' ');
        out.push_str(&shell_quote(arg));
    }
    out
}

/// Unix seconds.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn home_dir() -> std::path::PathBuf {
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/"))
}
