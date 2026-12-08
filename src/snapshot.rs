//! Session snapshot model: capture, (de)serialize, state file paths.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{anyhow, Context, Result};
use niri_ipc::{Output, Window, Workspace};
use serde::{Deserialize, Serialize};

use crate::niri::Niri;
use crate::util;

pub const SNAPSHOT_VERSION: u32 = 1;
const MAX_DIMENSION: i32 = 100_000;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Snapshot {
    pub version: u32,
    pub created_at: u64,
    pub outputs: Vec<OutputInfo>,
    pub windows: Vec<WinState>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct OutputInfo {
    pub name: String,
    pub make: String,
    pub model: String,
    /// Exact serial, when the compositor reports it: make/model alone can collide
    /// between identical monitors.
    pub serial: Option<String>,
    pub width: u32,
    pub height: u32,
}

/// Where a window lived: a named workspace, or an index on a specific output.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum WsRef {
    Name {
        name: String,
        output: Option<String>,
    },
    Index {
        idx: u8,
        output: Option<String>,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum Placement {
    Tiled {
        col: usize,
        tile: usize,
        width: i32,
        height: i32,
    },
    Floating {
        x: f64,
        y: f64,
        width: i32,
        height: i32,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct WinState {
    pub app_id: Option<String>,
    /// Needed to tell apart several windows of the same app_id during restore.
    pub title: Option<String>,
    /// Opt-in only (`save --include-context`): full argv. Empty by default.
    pub cmdline: Vec<String>,
    /// Opt-in only (`save --include-context`): working directory. None by default.
    pub cwd: Option<String>,
    pub workspace: WsRef,
    pub placement: Placement,
    pub focused: bool,
}

impl Snapshot {
    /// Validate data before any IPC: a foreign or corrupted snapshot must not drive actions.
    fn validate(&self) -> Result<()> {
        if self.version != SNAPSHOT_VERSION {
            return Err(anyhow!("unsupported snapshot version {}", self.version));
        }
        for (index, window) in self.windows.iter().enumerate() {
            let number = index + 1;
            match &window.workspace {
                WsRef::Index { idx, .. } if *idx == 0 => {
                    return Err(anyhow!("window {number}: workspace index must be >= 1"));
                }
                WsRef::Name { name, .. } if name.is_empty() => {
                    return Err(anyhow!("window {number}: workspace name is empty"));
                }
                _ => {}
            }
            match window.placement {
                Placement::Tiled {
                    col,
                    tile,
                    width,
                    height,
                } => {
                    if col == 0 || tile == 0 {
                        return Err(anyhow!(
                            "window {number}: column and tile must be >= 1"
                        ));
                    }
                    check_dimensions(number, width, height)?;
                }
                Placement::Floating {
                    x,
                    y,
                    width,
                    height,
                } => {
                    if !x.is_finite() || !y.is_finite() {
                        return Err(anyhow!(
                            "window {number}: floating coordinates must be finite"
                        ));
                    }
                    check_dimensions(number, width, height)?;
                }
            }
        }
        Ok(())
    }
}

fn check_dimensions(window: usize, width: i32, height: i32) -> Result<()> {
    if width <= 0 || height <= 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(anyhow!(
            "window {window}: size {width}x{height} is out of range"
        ));
    }
    Ok(())
}

pub fn capture(niri: &mut Niri, include_context: bool) -> Result<Snapshot> {
    let outputs = niri.outputs()?;
    let workspaces = niri.workspaces()?;
    let windows = niri.windows()?;

    let outputs_info = outputs
        .values()
        .map(|o| OutputInfo {
            name: o.name.clone(),
            make: o.make.clone(),
            model: o.model.clone(),
            serial: o.serial.clone(),
            width: o.logical.as_ref().map(|l| l.width).unwrap_or(0),
            height: o.logical.as_ref().map(|l| l.height).unwrap_or(0),
        })
        .collect();

    let ws_by_id: HashMap<u64, &Workspace> =
        workspaces.iter().map(|ws| (ws.id, ws)).collect();

    let mut states = Vec::with_capacity(windows.len());
    for window in &windows {
        states.push(capture_window(window, &ws_by_id, include_context));
    }

    Ok(Snapshot {
        version: SNAPSHOT_VERSION,
        created_at: util::now_secs(),
        outputs: outputs_info,
        windows: states,
    })
}

fn capture_window(window: &Window, ws_by_id: &HashMap<u64, &Workspace>, include_context: bool) -> WinState {
    let workspace = window
        .workspace_id
        .and_then(|id| ws_by_id.get(&id).copied())
        .map(ws_ref)
        .unwrap_or(WsRef::Index {
            idx: 1,
            output: None,
        });

    let placement = if window.is_floating {
        let (x, y) = window.layout.tile_pos_in_workspace_view.unwrap_or((0.0, 0.0));
        Placement::Floating {
            x,
            y,
            width: window.layout.window_size.0,
            height: window.layout.window_size.1,
        }
    } else {
        let (col, tile) = window.layout.pos_in_scrolling_layout.unwrap_or((1, 1));
        Placement::Tiled {
            col,
            tile,
            width: window.layout.window_size.0,
            height: window.layout.window_size.1,
        }
    };

    let (cmdline, cwd) = if include_context {
        match window.pid {
            Some(pid) => (util::proc_cmdline(pid), util::proc_cwd(pid)),
            None => (Vec::new(), None),
        }
    } else {
        (Vec::new(), None)
    };

    WinState {
        app_id: window.app_id.clone(),
        title: window.title.clone(),
        cmdline,
        cwd,
        workspace,
        placement,
        focused: window.is_focused,
    }
}

fn ws_ref(ws: &Workspace) -> WsRef {
    match &ws.name {
        Some(name) if !name.is_empty() => WsRef::Name {
            name: name.clone(),
            output: ws.output.clone(),
        },
        _ => WsRef::Index {
            idx: ws.idx,
            output: ws.output.clone(),
        },
    }
}

pub fn output_matches(saved: &OutputInfo, current: &Output) -> bool {
    // A known serial is the strongest identity; make/model strings may change with drivers.
    if saved.serial.is_some() && current.serial.is_some() {
        return saved.serial == current.serial;
    }
    saved.make == current.make && saved.model == current.model
}

pub fn state_dir() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| util::home_dir().join(".local/state"));
    base.join("niri-session-restore")
}

pub fn default_state_path() -> PathBuf {
    state_dir().join("session.json")
}

/// Create `parent`, and tighten it to 0700 only when it is the app's own directory.
/// Shared ancestors (`$XDG_STATE_HOME`, a custom `--file` parent) are never chmodded.
///
/// Parent directories are trusted: a symlink or another user's write access inside them
/// can redirect the chmod/rename, so keep state and config roots private to the user.
pub(crate) fn ensure_parent(parent: &Path, private: bool) -> Result<()> {
    std::fs::create_dir_all(parent)
        .with_context(|| format!("cannot create {}", parent.display()))?;
    if private {
        std::fs::set_permissions(parent, Permissions::from_mode(0o700))
            .with_context(|| format!("cannot secure {}", parent.display()))?;
    }
    Ok(())
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn tmp_path(path: &Path, seq: u64) -> PathBuf {
    let mut name = OsString::from(".");
    name.push(path.file_name().unwrap_or_else(|| OsStr::new("session.json")));
    name.push(format!(".tmp-{}-{seq}", std::process::id()));
    path.with_file_name(name)
}

pub fn save_to(snapshot: &Snapshot, path: &Path, private_dir: bool) -> Result<()> {
    ensure_parent(
        path.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new(".")),
        private_dir,
    )?;
    let json = serde_json::to_string_pretty(snapshot)?;
    write_new(path, json.as_bytes())
}

/// Write a private temporary file next to `path`, then rename it over the target.
/// The unique name and `create_new` keep concurrent writers and planted symlinks out;
/// the target is replaced only after the whole file is written.
fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut created = None;
    for _ in 0..64 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = tmp_path(path, seq);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
        {
            Ok(file) => {
                created = Some((tmp, file));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("cannot create temporary file {}", tmp.display()))
            }
        }
    }
    let Some((tmp, mut file)) = created else {
        return Err(anyhow!(
            "cannot create a unique temporary file next to {}",
            path.display()
        ));
    };

    if let Err(err) = file.write_all(bytes).and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("cannot write snapshot {}", path.display()));
    }
    Ok(())
}

pub fn load_from(path: &PathBuf) -> Result<Snapshot> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read snapshot {}", path.display()))?;
    let snapshot: Snapshot =
        serde_json::from_str(&text).with_context(|| format!("invalid snapshot {}", path.display()))?;
    snapshot
        .validate()
        .with_context(|| format!("invalid snapshot {}", path.display()))?;
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nsr-snapshot-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn snapshot(created_at: u64) -> Snapshot {
        Snapshot {
            version: SNAPSHOT_VERSION,
            created_at,
            outputs: Vec::new(),
            windows: Vec::new(),
        }
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn save_creates_private_file_and_app_dir() {
        let root = temp("private");
        let app = root.join("niri-session-restore");
        let path = app.join("session.json");

        save_to(&snapshot(1), &path, true).unwrap();

        assert_eq!(mode(&app), 0o700);
        assert_eq!(mode(&path), 0o600);
        assert_eq!(load_from(&path).unwrap().created_at, 1);
    }

    #[test]
    fn custom_parent_mode_is_unchanged() {
        let shared = temp("shared");
        std::fs::set_permissions(&shared, Permissions::from_mode(0o755)).unwrap();
        let path = shared.join("snapshot.json");

        save_to(&snapshot(1), &path, false).unwrap();

        assert_eq!(mode(&shared), 0o755);
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn existing_snapshot_is_replaced_with_private_file() {
        let dir = temp("replace");
        let path = dir.join("session.json");
        std::fs::write(&path, b"old").unwrap();
        std::fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();

        save_to(&snapshot(2), &path, true).unwrap();

        assert_eq!(mode(&path), 0o600);
        assert_eq!(load_from(&path).unwrap().created_at, 2);
    }

    #[test]
    fn concurrent_saves_leave_one_whole_snapshot() {
        let dir = temp("concurrent");
        let path = Arc::new(dir.join("session.json"));
        let mut threads = Vec::new();
        for created_at in 0..8 {
            let path = path.clone();
            threads.push(std::thread::spawn(move || {
                save_to(&snapshot(created_at), &path, true)
            }));
        }
        for thread in threads {
            thread.join().unwrap().unwrap();
        }

        let saved = load_from(&path).unwrap();
        assert!(saved.created_at < 8);
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
    }

    #[test]
    fn failed_write_keeps_previous_snapshot() {
        let dir = temp("failure");
        let path = dir.join("session.json");
        save_to(&snapshot(1), &path, false).unwrap();
        let before = std::fs::read(&path).unwrap();

        std::fs::set_permissions(&dir, Permissions::from_mode(0o500)).unwrap();
        let result = save_to(&snapshot(2), &path, false);
        std::fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();

        if result.is_ok() {
            // Running as root bypasses directory permissions; nothing to assert.
            return;
        }
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(load_from(&path).unwrap().created_at, 1);
    }

    fn placed(ws: WsRef, placement: Placement) -> WinState {
        WinState {
            app_id: Some("kitty".to_string()),
            title: Some("term".to_string()),
            cmdline: Vec::new(),
            cwd: None,
            workspace: ws,
            placement,
            focused: true,
        }
    }

    fn tiled(width: i32, height: i32) -> Placement {
        Placement::Tiled {
            col: 1,
            tile: 1,
            width,
            height,
        }
    }

    #[test]
    fn validate_rejects_bad_version_indexes_sizes_and_coordinates() {
        let mut bad = snapshot(1);
        bad.version = 2;
        assert!(bad.validate().is_err());

        let mut bad = snapshot(1);
        bad.windows.push(placed(
            WsRef::Index {
                idx: 0,
                output: None,
            },
            tiled(800, 600),
        ));
        assert!(bad.validate().is_err());

        for (width, height) in [(0, 600), (-1, 600), (800, 0), (100_001, 600)] {
            let mut bad = snapshot(1);
            bad.windows.push(placed(
                WsRef::Name {
                    name: "main".to_string(),
                    output: None,
                },
                tiled(width, height),
            ));
            assert!(bad.validate().is_err(), "{width}x{height} must be rejected");
        }

        let mut bad = snapshot(1);
        bad.windows.push(placed(
            WsRef::Name {
                name: "main".to_string(),
                output: None,
            },
            Placement::Floating {
                x: f64::INFINITY,
                y: 0.0,
                width: 600,
                height: 400,
            },
        ));
        assert!(bad.validate().is_err());
    }

    #[test]
    fn validate_accepts_legacy_v1_with_context() {
        let mut good = snapshot(1);
        good.windows.push(WinState {
            cmdline: vec!["/bin/true".to_string()],
            cwd: Some("/tmp".to_string()),
            ..placed(
                WsRef::Name {
                    name: "main".to_string(),
                    output: Some("eDP-1".to_string()),
                },
                Placement::Floating {
                    x: 100.0,
                    y: 200.0,
                    width: 600,
                    height: 400,
                },
            )
        });
        assert!(good.validate().is_ok());
    }
}
