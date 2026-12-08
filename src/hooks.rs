//! Post-restore hooks: commands started in the background once a restore succeeds.
//!
//! Two sources are supported:
//!   * `~/.config/niri-session-restore/post-restore.sh` (executable) — the general hook;
//!   * `--post-hook '<command>'` on the command line, repeatable.
//!
//! Hooks are fire-and-forget: the restore must not wait for them (bringing up a
//! WireGuard tunnel can take seconds, and the layout is already in place by then).
//! Output goes to `$XDG_STATE_HOME/niri-session-restore/hooks.log`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::snapshot;
use crate::util;

pub fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| util::home_dir().join(".config"))
        .join("niri-session-restore")
}

pub fn script_path() -> PathBuf {
    config_dir().join("post-restore.sh")
}

pub fn log_path() -> PathBuf {
    snapshot::state_dir().join("hooks.log")
}

/// Everything that would run after a restore, in order: the configured script first,
/// then the `--post-hook` commands.
pub fn plan(cli: &[String]) -> Vec<String> {
    let mut jobs = Vec::new();
    let script = script_path();
    if is_runnable(&script) {
        jobs.push(util::shell_quote(&script.to_string_lossy()));
    }
    jobs.extend(cli.iter().cloned());
    jobs
}

fn is_runnable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(md) => md.is_file() && md.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

/// Start every hook detached and return immediately.
pub fn run(jobs: &[String], dry_run: bool, log_override: Option<&Path>) -> Result<()> {
    if jobs.is_empty() {
        return Ok(());
    }

    if dry_run {
        for job in jobs {
            println!("would run post-hook in background: {job}");
        }
        return Ok(());
    }

    let log = log_override.map(Path::to_path_buf).unwrap_or_else(log_path);
    let mut log_arg = "/dev/null".to_string();
    match ensure_log_file(&log) {
        Ok(()) => log_arg = util::shell_quote(&log.to_string_lossy()),
        Err(err) => eprintln!(
            "warning: cannot write hook log {} ({err}); hook output is discarded",
            log.display()
        ),
    }

    for job in jobs {
        // A hook is a shell snippet, so run it through `sh -c`. The trailing `&` plus
        // immediate exit of the intermediate shell detaches it: the restore finishes
        // (and the hotkey returns) while the tunnel is still coming up.
        let wrapped = format!(
            "printf '=== %s\\n' \"$(date -Is)\" >> {log_arg} 2>&1; ( {job} ) >> {log_arg} 2>&1 </dev/null &"
        );
        std::process::Command::new("sh")
            .arg("-c")
            .arg(&wrapped)
            .status()
            .with_context(|| format!("cannot start post-hook: {job}"))?;
        println!("post-hook started in background: {job}");
    }
    println!("hook log: {}", log.display());

    Ok(())
}

fn ensure_log_file(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    Ok(())
}

pub fn describe_sources() -> String {
    let script = script_path();
    if is_runnable(&script) {
        format!("{} (+ --post-hook)", script.display())
    } else {
        format!(
            "none (create {} or pass --post-hook)",
            script.display()
        )
    }
}
