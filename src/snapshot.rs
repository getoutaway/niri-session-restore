//! Session snapshot model: capture, (de)serialize, state file paths.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use niri_ipc::{Output, Window, Workspace};
use serde::{Deserialize, Serialize};

use crate::niri::Niri;
use crate::util;

pub const SNAPSHOT_VERSION: u32 = 1;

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
    pub title: Option<String>,
    pub cmdline: Vec<String>,
    pub cwd: Option<String>,
    pub workspace: WsRef,
    pub placement: Placement,
    pub focused: bool,
}

pub fn capture(niri: &mut Niri) -> Result<Snapshot> {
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
        states.push(capture_window(window, &ws_by_id));
    }

    Ok(Snapshot {
        version: SNAPSHOT_VERSION,
        created_at: util::now_secs(),
        outputs: outputs_info,
        windows: states,
    })
}

fn capture_window(window: &Window, ws_by_id: &HashMap<u64, &Workspace>) -> WinState {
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

    let (cmdline, cwd) = match window.pid {
        Some(pid) => (util::proc_cmdline(pid), util::proc_cwd(pid)),
        None => (Vec::new(), None),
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
    if saved.make != current.make || saved.model != current.model {
        return false;
    }
    match (&saved.serial, &current.serial) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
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

pub fn save_to(snapshot: &Snapshot, path: &PathBuf) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(snapshot)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json).with_context(|| format!("cannot write {}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}

pub fn load_from(path: &PathBuf) -> Result<Snapshot> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read snapshot {}", path.display()))?;
    let snapshot: Snapshot =
        serde_json::from_str(&text).with_context(|| format!("invalid snapshot {}", path.display()))?;
    Ok(snapshot)
}
