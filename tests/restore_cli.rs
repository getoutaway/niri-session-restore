//! CLI integration tests against a fake niri IPC Unix socket.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use niri_ipc::{
    LogicalOutput, Output as NiriOutput, Reply, Request, Response, Transform, Window,
    WindowLayout, Workspace,
};
use serde_json::{json, Value};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct Fake {
    windows: Mutex<Vec<Window>>,
    workspaces: Vec<Workspace>,
    outputs: HashMap<String, NiriOutput>,
    reject: Vec<String>,
    /// Start hiding `hidden` windows after this many Windows requests.
    hide_after: Option<usize>,
    hidden: Vec<u64>,
    reads: Mutex<usize>,
}

fn window(id: u64, app: &str, title: &str, ws: u64, col: usize, tile: usize, w: i32, h: i32) -> Window {
    Window {
        id,
        title: Some(title.to_string()),
        app_id: Some(app.to_string()),
        pid: None,
        workspace_id: Some(ws),
        is_focused: false,
        is_floating: false,
        is_urgent: false,
        layout: WindowLayout {
            pos_in_scrolling_layout: Some((col, tile)),
            tile_size: (w as f64, h as f64),
            window_size: (w, h),
            tile_pos_in_workspace_view: Some((0.0, 0.0)),
            window_offset_in_tile: (0.0, 0.0),
        },
        focus_timestamp: None,
    }
}

fn workspace(id: u64, idx: u8, name: &str) -> Workspace {
    Workspace {
        id,
        idx,
        name: Some(name.to_string()),
        output: Some("eDP-1".to_string()),
        is_urgent: false,
        is_active: true,
        is_focused: true,
        active_window_id: None,
    }
}

fn output() -> NiriOutput {
    NiriOutput {
        name: "eDP-1".to_string(),
        make: "Fake".to_string(),
        model: "Panel".to_string(),
        serial: None,
        physical_size: None,
        modes: Vec::new(),
        current_mode: None,
        is_custom_mode: false,
        vrr_supported: false,
        vrr_enabled: false,
        logical: Some(LogicalOutput {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale: 1.0,
            transform: Transform::Normal,
        }),
    }
}

fn start_fake(dir: &Path, fake: Fake) -> PathBuf {
    let socket = dir.join("niri.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let fake = Arc::new(fake);
    let served = fake.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let request: Request = serde_json::from_str(line.trim()).unwrap();
                let reply: Reply = match request {
                    Request::Outputs => Ok(Response::Outputs(served.outputs.clone())),
                    Request::Workspaces => Ok(Response::Workspaces(served.workspaces.clone())),
                    Request::Windows => {
                        let read = {
                            let mut reads = served.reads.lock().unwrap();
                            *reads += 1;
                            *reads
                        };
                        let mut windows = served.windows.lock().unwrap().clone();
                        if served.hide_after.is_some_and(|after| read > after) {
                            windows.retain(|w| !served.hidden.contains(&w.id));
                        }
                        Ok(Response::Windows(windows))
                    }
                    Request::Action(action) => {
                        let label = format!("{action:?}");
                        if served.reject.iter().any(|hit| label.contains(hit)) {
                            Err(format!("rejected for test: {label}"))
                        } else {
                            Ok(Response::Handled)
                        }
                    }
                    other => Err(format!("unexpected request: {other:?}")),
                };
                let body = serde_json::to_string(&reply).unwrap();
                reader.get_mut().write_all(body.as_bytes()).unwrap();
                reader.get_mut().write_all(b"\n").unwrap();
            }
        }
    });
    socket
}

fn tmpdir(tag: &str) -> PathBuf {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "nsr-test-{}-{id}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn saved_window(app: Option<&str>, title: &str, ws: Value, placement: Value) -> Value {
    json!({
        "app_id": app,
        "title": title,
        "cmdline": [],
        "cwd": null,
        "workspace": ws,
        "placement": placement,
        "focused": true
    })
}

fn saved_tiled(app: &str, title: &str, col: usize, tile: usize, w: i32, h: i32) -> Value {
    saved_window(
        Some(app),
        title,
        json!({"Name": {"name": "main", "output": "eDP-1"}}),
        json!({"Tiled": {"col": col, "tile": tile, "width": w, "height": h}}),
    )
}

fn write_snapshot(dir: &Path, windows: Value) -> PathBuf {
    let path = dir.join("session.json");
    let snapshot = json!({
        "version": 1,
        "created_at": 0,
        "outputs": [{
            "name": "eDP-1",
            "make": "Fake",
            "model": "Panel",
            "serial": null,
            "width": 1920,
            "height": 1080
        }],
        "windows": windows
    });
    std::fs::write(&path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
    path
}

fn run_restore(dir: &Path, socket: &Path, snapshot: &Path, extra: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_niri-session-restore"));
    command
        .arg("restore")
        .arg("--file")
        .arg(snapshot)
        .env("NIRI_SOCKET", socket)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_STATE_HOME", dir.join("state"));
    for arg in extra {
        command.arg(arg);
    }
    command.output().unwrap()
}

fn hooks_args(dir: &Path, marker: &Path) -> Vec<String> {
    vec![
        "--post-hook".to_string(),
        format!("touch {}", marker.display()),
        "--hook-log".to_string(),
        dir.join("hooks.log").to_string_lossy().into_owned(),
    ]
}

fn wait_for_marker(marker: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if marker.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

fn assert_no_marker(marker: &Path) {
    let deadline = Instant::now() + Duration::from_millis(700);
    while Instant::now() < deadline {
        assert!(!marker.exists(), "hook marker appeared after a failed restore");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn fake() -> Fake {
    Fake {
        windows: Mutex::new(vec![window(7, "kitty", "term", 1, 1, 1, 800, 600)]),
        workspaces: vec![workspace(1, 1, "main")],
        outputs: HashMap::from([("eDP-1".to_string(), output())]),
        ..Fake::default()
    }
}

#[test]
fn success_runs_hooks_and_reports_verified() {
    let dir = tmpdir("success");
    let socket = start_fake(&dir, fake());
    let snapshot = write_snapshot(&dir, json!([saved_tiled("kitty", "term", 1, 1, 800, 600)]));
    let marker = dir.join("hook-ran");
    let args = hooks_args(&dir, &marker);
    let out = run_restore(&dir, &socket, &snapshot, &args.iter().map(String::as_str).collect::<Vec<_>>());

    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(text(&out.stdout).contains("layout verified:"), "stdout: {}", text(&out.stdout));
    assert!(wait_for_marker(&marker), "success must run the post-hook");
}

#[test]
fn persistent_drift_fails_and_skips_hooks() {
    let dir = tmpdir("drift");
    let mut live = fake();
    live.windows = Mutex::new(vec![window(7, "kitty", "term", 1, 2, 1, 800, 600)]);
    let socket = start_fake(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_tiled("kitty", "term", 1, 1, 800, 600)]));
    let marker = dir.join("hook-ran");
    let args = hooks_args(&dir, &marker);
    let out = run_restore(&dir, &socket, &snapshot, &args.iter().map(String::as_str).collect::<Vec<_>>());

    assert!(!out.status.success(), "persistent drift must fail; stdout: {}", text(&out.stdout));
    assert!(text(&out.stderr).contains("expected column 1"), "stderr: {}", text(&out.stderr));
    assert!(!text(&out.stdout).contains("layout verified:"), "stdout: {}", text(&out.stdout));
    assert_no_marker(&marker);
}

#[test]
fn vanished_window_fails_and_skips_hooks() {
    let dir = tmpdir("vanished");
    let mut live = fake();
    live.hide_after = Some(3);
    live.hidden = vec![7];
    let socket = start_fake(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_tiled("kitty", "term", 1, 1, 800, 600)]));
    let marker = dir.join("hook-ran");
    let args = hooks_args(&dir, &marker);
    let out = run_restore(&dir, &socket, &snapshot, &args.iter().map(String::as_str).collect::<Vec<_>>());

    assert!(!out.status.success(), "vanished window must fail; stdout: {}", text(&out.stdout));
    assert!(text(&out.stderr).contains("disappeared"), "stderr: {}", text(&out.stderr));
    assert_no_marker(&marker);
}

#[test]
fn unknown_workspace_target_fails_and_skips_hooks() {
    let dir = tmpdir("unknown-ws");
    let socket = start_fake(&dir, fake());
    let saved = saved_window(
        Some("kitty"),
        "term",
        json!({"Name": {"name": "ghost", "output": "eDP-1"}}),
        json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
    );
    let snapshot = write_snapshot(&dir, json!([saved]));
    let marker = dir.join("hook-ran");
    let args = hooks_args(&dir, &marker);
    let out = run_restore(&dir, &socket, &snapshot, &args.iter().map(String::as_str).collect::<Vec<_>>());

    assert!(!out.status.success(), "unknown target must fail; stdout: {}", text(&out.stdout));
    assert!(text(&out.stderr).contains("not found"), "stderr: {}", text(&out.stderr));
    assert_no_marker(&marker);
}

#[test]
fn rejected_action_fails_and_skips_hooks() {
    let dir = tmpdir("action-fail");
    let mut live = fake();
    live.reject = vec!["FocusTiling".to_string()];
    let socket = start_fake(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_tiled("kitty", "term", 1, 1, 800, 600)]));
    let marker = dir.join("hook-ran");
    let args = hooks_args(&dir, &marker);
    let out = run_restore(&dir, &socket, &snapshot, &args.iter().map(String::as_str).collect::<Vec<_>>());

    assert!(!out.status.success(), "rejected action must fail; stdout: {}", text(&out.stdout));
    assert!(text(&out.stderr).contains("rejected for test"), "stderr: {}", text(&out.stderr));
    assert_no_marker(&marker);
}

#[test]
fn pending_timeout_fails_and_skips_hooks() {
    let dir = tmpdir("timeout");
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let socket = start_fake(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_tiled("late", "late window", 1, 1, 800, 600)]));
    let marker = dir.join("hook-ran");
    let args = hooks_args(&dir, &marker);
    let mut all: Vec<&str> = vec!["--timeout", "0"];
    all.extend(args.iter().map(String::as_str));
    let out = run_restore(&dir, &socket, &snapshot, &all);

    assert!(!out.status.success(), "pending timeout must fail; stdout: {}", text(&out.stdout));
    assert!(text(&out.stderr).contains("no window appeared"), "stderr: {}", text(&out.stderr));
    assert_no_marker(&marker);
}

#[test]
fn missing_launch_command_fails_and_skips_hooks() {
    let dir = tmpdir("no-launch");
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let socket = start_fake(&dir, live);
    let saved = saved_window(
        None,
        "unknown",
        json!({"Name": {"name": "main", "output": "eDP-1"}}),
        json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
    );
    let snapshot = write_snapshot(&dir, json!([saved]));
    let marker = dir.join("hook-ran");
    let args = hooks_args(&dir, &marker);
    let out = run_restore(&dir, &socket, &snapshot, &args.iter().map(String::as_str).collect::<Vec<_>>());

    assert!(!out.status.success(), "missing launch command must fail; stdout: {}", text(&out.stdout));
    assert!(text(&out.stderr).contains("no launch command"), "stderr: {}", text(&out.stderr));
    assert_no_marker(&marker);
}

#[test]
fn no_spawn_skips_are_success() {
    let dir = tmpdir("no-spawn");
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let socket = start_fake(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_tiled("late", "late window", 1, 1, 800, 600)]));
    let marker = dir.join("hook-ran");
    let args = hooks_args(&dir, &marker);
    let mut all: Vec<&str> = vec!["--no-spawn"];
    all.extend(args.iter().map(String::as_str));
    let out = run_restore(&dir, &socket, &snapshot, &all);

    assert!(out.status.success(), "expected --no-spawn skips are fine; stderr: {}", text(&out.stderr));
    assert!(text(&out.stdout).contains("layout verified:"), "stdout: {}", text(&out.stdout));
    assert!(wait_for_marker(&marker), "--no-spawn success must run the post-hook");
}
