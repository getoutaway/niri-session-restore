//! Post-restore hooks: commands started in the background once a restore succeeds.
//!
//! Two sources are supported:
//!   * `~/.config/niri-session-restore/post-restore.sh` (executable) — the general hook;
//!   * `--post-hook '<command>'` on the command line, repeatable.
//!
//! Hooks are fire-and-forget: the restore must not wait for them (bringing up a
//! WireGuard tunnel can take seconds, and the layout is already in place by then).
//! Output goes to `$XDG_STATE_HOME/niri-session-restore/hooks.log`.

use std::fs::{File, OpenOptions, Permissions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{bail, Context, Result};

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

/// Schedule every hook in the background and return without waiting for completion.
pub fn run(jobs: &[String], dry_run: bool, log_override: Option<&Path>) -> Result<()> {
    if jobs.is_empty() {
        return Ok(());
    }

    if dry_run {
        println!("would run {} post-hook(s) in background", jobs.len());
        return Ok(());
    }

    let log = log_override.map(Path::to_path_buf).unwrap_or_else(log_path);
    let log_file = match open_log(&log, log_override.is_none()) {
        Ok(file) => Some(file),
        Err(err) => {
            eprintln!(
                "warning: cannot write hook log {} ({err:#}); hook output is discarded",
                log.display()
            );
            None
        }
    };

    for (index, job) in jobs.iter().enumerate() {
        let number = index + 1;
        let (stdout, stderr) = match &log_file {
            Some(file) => match (file.try_clone(), file.try_clone()) {
                (Ok(out), Ok(err)) => (Stdio::from(out), Stdio::from(err)),
                _ => (Stdio::null(), Stdio::null()),
            },
            None => (Stdio::null(), Stdio::null()),
        };
        // A hook is a shell snippet, so run it through `sh -c`. The trailing `&` plus
        // immediate exit of the intermediate shell lets restore finish
        // (and the hotkey returns) while the tunnel is still coming up. The log fd is
        // inherited directly; the pathname is never reopened by the shell.
        let wrapped = format!(
            "printf '=== %s\\n' \"$(date -Is)\"; ( ( {job} ); code=$?; if [ \"$code\" -ne 0 ]; then printf 'post-hook exit status: %s\\n' \"$code\" >&2; fi ) </dev/null &"
        );
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(&wrapped)
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .status()
            .with_context(|| format!("cannot schedule post-hook #{number}"))?;
        if !status.success() {
            bail!("cannot schedule post-hook #{number}: shell exited with {status}");
        }
        println!("post-hook #{number} scheduled in background");
    }
    if log_file.is_some() {
        println!("hook log: {}", log.display());
    }

    Ok(())
}

/// Open the hook log once, or refuse it. A symlink is rejected before opening and the
/// opened inode is compared with the pre-open lstat, so a swap in between is caught.
/// Hard-linked files are rejected too: appending or chmod-ing them would touch a file
/// the app does not own. Parent directories are trusted (see `snapshot::ensure_parent`).
fn open_log(path: &Path, private_dir: bool) -> Result<File> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        snapshot::ensure_parent(parent, private_dir)?;
    }

    let before = match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!("refusing to follow a symlink");
            }
            if !meta.is_file() {
                bail!("not a regular file");
            }
            Some(meta)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err).with_context(|| format!("cannot inspect {}", path.display())),
    };

    let mut options = OpenOptions::new();
    options.read(true).append(true).mode(0o600);
    if before.is_none() {
        // O_EXCL: if anything appears after the lstat, fail instead of opening it.
        options.create_new(true);
    }
    let file = options
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;

    let meta = file
        .metadata()
        .with_context(|| format!("cannot inspect {}", path.display()))?;
    if !meta.is_file() {
        bail!("not a regular file");
    }
    if let Some(before) = &before {
        if before.dev() != meta.dev() || before.ino() != meta.ino() {
            bail!("changed while opening");
        }
    }
    if meta.nlink() != 1 {
        bail!("has hard links");
    }
    file.set_permissions(Permissions::from_mode(0o600))
        .with_context(|| format!("cannot secure {}", path.display()))?;
    Ok(file)
}

pub fn describe_sources() -> String {
    let script = script_path();
    if is_runnable(&script) {
        "configured script (+ --post-hook)".to_string()
    } else {
        "none (create post-restore.sh or pass --post-hook)".to_string()
    }
}
