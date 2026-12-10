//! CLI integration tests against a fake niri IPC Unix socket.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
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
    actions: Mutex<Vec<String>>,
    /// Windows appended to the live list on the first accepted SpawnSh.
    spawn_windows: Mutex<Vec<Window>>,
    /// Windows appended after the first Windows read following a spawn.
    delayed_windows: Mutex<Vec<Window>>,
    spawned: Mutex<bool>,
    reads_since_spawn: Mutex<usize>,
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

fn floating_window(
    id: u64,
    app: &str,
    title: &str,
    ws: u64,
    x: f64,
    y: f64,
    w: i32,
    h: i32,
) -> Window {
    let mut window = window(id, app, title, ws, 1, 1, w, h);
    window.is_floating = true;
    window.layout.pos_in_scrolling_layout = None;
    window.layout.tile_pos_in_workspace_view = Some((x, y));
    window
}

fn workspace(id: u64, idx: u8, name: &str) -> Workspace {
    workspace_on(id, idx, name, "eDP-1")
}

fn workspace_on(id: u64, idx: u8, name: &str, output: &str) -> Workspace {
    Workspace {
        id,
        idx,
        name: Some(name.to_string()),
        output: Some(output.to_string()),
        is_urgent: false,
        is_active: true,
        is_focused: true,
        active_window_id: None,
    }
}

fn output() -> NiriOutput {
    output_named("eDP-1", "Fake", "Panel", None, 1920, 1080, true)
}

fn output_scaled(
    name: &str,
    make: &str,
    model: &str,
    serial: Option<&str>,
    width: u32,
    height: u32,
    scale: f64,
) -> NiriOutput {
    let mut output = output_named(name, make, model, serial, width, height, true);
    if let Some(logical) = output.logical.as_mut() {
        logical.scale = scale;
    }
    output
}

fn output_named(
    name: &str,
    make: &str,
    model: &str,
    serial: Option<&str>,
    width: u32,
    height: u32,
    enabled: bool,
) -> NiriOutput {
    NiriOutput {
        name: name.to_string(),
        make: make.to_string(),
        model: model.to_string(),
        serial: serial.map(str::to_string),
        physical_size: None,
        modes: Vec::new(),
        current_mode: None,
        is_custom_mode: false,
        vrr_supported: false,
        vrr_enabled: false,
        logical: enabled.then_some(LogicalOutput {
            x: 0,
            y: 0,
            width,
            height,
            scale: 1.0,
            transform: Transform::Normal,
        }),
    }
}

fn start_fake(dir: &Path, fake: Fake) -> PathBuf {
    start_fake_shared(dir, fake).0
}

fn start_fake_shared(dir: &Path, fake: Fake) -> (PathBuf, Arc<Fake>) {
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
                        if *served.spawned.lock().unwrap() {
                            let mut since = served.reads_since_spawn.lock().unwrap();
                            *since += 1;
                            if *since == 1 {
                                let delayed =
                                    std::mem::take(&mut *served.delayed_windows.lock().unwrap());
                                served.windows.lock().unwrap().extend(delayed);
                            }
                        }
                        Ok(Response::Windows(windows))
                    }
                    Request::Action(action) => {
                        let label = format!("{action:?}");
                        served.actions.lock().unwrap().push(label.clone());
                        if label.contains("SpawnSh") {
                            let spawned = std::mem::take(&mut *served.spawn_windows.lock().unwrap());
                            served.windows.lock().unwrap().extend(spawned);
                            *served.spawned.lock().unwrap() = true;
                            *served.reads_since_spawn.lock().unwrap() = 0;
                        }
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
    (socket, fake)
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
    write_snapshot_with_outputs(
        dir,
        json!([{
            "name": "eDP-1",
            "make": "Fake",
            "model": "Panel",
            "serial": null,
            "width": 1920,
            "height": 1080
        }]),
        windows,
    )
}

fn write_snapshot_with_outputs(dir: &Path, outputs: Value, windows: Value) -> PathBuf {
    let path = dir.join("session.json");
    let snapshot = json!({
        "version": 1,
        "created_at": 0,
        "outputs": outputs,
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

fn run_save(dir: &Path, socket: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_niri-session-restore"))
        .arg("save")
        .args(args)
        .env("NIRI_SOCKET", socket)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .output()
        .unwrap()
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

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn gio_available() -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        std::fs::metadata(dir.join("gio"))
            .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    })
}

fn wait_for_log(path: &Path, needle: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if std::fs::read_to_string(path)
            .map(|log| log.contains(needle))
            .unwrap_or(false)
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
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
    let mut all: Vec<&str> = vec!["--timeout", "0", "--allow-saved-commands"];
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
    let mut all: Vec<&str> = vec!["--allow-saved-commands"];
    all.extend(args.iter().map(String::as_str));
    let out = run_restore(&dir, &socket, &snapshot, &all);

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

fn save_with_umask(dir: &Path, socket: &Path, state: &Path, args: &[&str]) -> Output {
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg("umask 022; exec \"$@\"")
        .arg("sh")
        .arg(env!("CARGO_BIN_EXE_niri-session-restore"))
        .arg("save")
        .args(args)
        .env("NIRI_SOCKET", socket)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_STATE_HOME", state);
    command.output().unwrap()
}

#[test]
fn umask_022_default_state_is_private() {
    let dir = tmpdir("umask-default");
    let socket = start_fake(&dir, fake());
    let state = dir.join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();

    let out = save_with_umask(&dir, &socket, &state, &[]);

    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    let app = state.join("niri-session-restore");
    assert_eq!(mode(&app), 0o700);
    assert_eq!(mode(&app.join("session.json")), 0o600);
    assert_eq!(mode(&state), 0o755, "shared XDG_STATE_HOME must not be chmodded");
}

#[test]
fn custom_file_parent_mode_is_unchanged() {
    let dir = tmpdir("custom-parent");
    let socket = start_fake(&dir, fake());
    let shared = dir.join("shared");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
    let snapshot = shared.join("snapshot.json");

    let out = save_with_umask(&dir, &socket, &dir.join("state"), &["--file", snapshot.to_str().unwrap()]);

    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert_eq!(mode(&shared), 0o755, "custom parent must not be chmodded");
    assert_eq!(mode(&snapshot), 0o600);
}

#[test]
fn concurrent_saves_leave_one_whole_snapshot() {
    let dir = tmpdir("concurrent-save");
    let socket = start_fake(&dir, fake());
    let state = dir.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let mut children = Vec::new();
    for _ in 0..4 {
        children.push(
            Command::new(env!("CARGO_BIN_EXE_niri-session-restore"))
                .arg("save")
                .env("NIRI_SOCKET", &socket)
                .env("XDG_CONFIG_HOME", dir.join("config"))
                .env("XDG_STATE_HOME", &state)
                .spawn()
                .unwrap(),
        );
    }
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }

    let app = state.join("niri-session-restore");
    let path = app.join("session.json");
    let snapshot: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(snapshot["version"], 1);
    assert_eq!(mode(&path), 0o600);
    let leftovers: Vec<_> = std::fs::read_dir(&app)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
}

#[test]
fn hook_log_receives_output_with_umask_022() {
    let dir = tmpdir("log-output");
    let socket = start_fake(&dir, fake());
    let snapshot = write_snapshot(&dir, json!([saved_tiled("kitty", "term", 1, 1, 800, 600)]));
    let log = dir.join("hooks.log");

    let out = Command::new("sh")
        .arg("-c")
        .arg("umask 022; exec \"$@\"")
        .arg("sh")
        .arg(env!("CARGO_BIN_EXE_niri-session-restore"))
        .arg("restore")
        .arg("--file")
        .arg(&snapshot)
        .arg("--post-hook")
        .arg("echo hook-output")
        .arg("--hook-log")
        .arg(&log)
        .env("NIRI_SOCKET", &socket)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .output()
        .unwrap();

    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(wait_for_log(&log, "hook-output"), "hook output missing from log");
    assert_eq!(mode(&log), 0o600);
}

#[test]
fn hook_log_symlink_is_not_followed() {
    let dir = tmpdir("log-symlink");
    let socket = start_fake(&dir, fake());
    let snapshot = write_snapshot(&dir, json!([saved_tiled("kitty", "term", 1, 1, 800, 600)]));
    let victim = dir.join("victim");
    std::fs::write(&victim, b"victim").unwrap();
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644)).unwrap();
    let log = dir.join("hooks.log");
    symlink(&victim, &log).unwrap();
    let marker = dir.join("hook-ran");

    let args = hooks_args(&dir, &marker);
    let out = run_restore(&dir, &socket, &snapshot, &args.iter().map(String::as_str).collect::<Vec<_>>());

    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(wait_for_marker(&marker), "hooks must still run without a usable log");
    assert_eq!(std::fs::read(&victim).unwrap(), b"victim");
    assert_eq!(mode(&victim), 0o644);
}

#[test]
fn hook_log_hardlink_is_not_modified() {
    let dir = tmpdir("log-hardlink");
    let socket = start_fake(&dir, fake());
    let snapshot = write_snapshot(&dir, json!([saved_tiled("kitty", "term", 1, 1, 800, 600)]));
    let victim = dir.join("victim");
    std::fs::write(&victim, b"victim").unwrap();
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644)).unwrap();
    let log = dir.join("hooks.log");
    std::fs::hard_link(&victim, &log).unwrap();
    let marker = dir.join("hook-ran");

    let args = hooks_args(&dir, &marker);
    let out = run_restore(&dir, &socket, &snapshot, &args.iter().map(String::as_str).collect::<Vec<_>>());

    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(wait_for_marker(&marker), "hooks must still run without a usable log");
    assert_eq!(std::fs::read(&victim).unwrap(), b"victim");
    assert_eq!(mode(&victim), 0o644);
}

#[test]
fn failed_hook_wrapper_does_not_report_started() {
    let dir = tmpdir("hook-shell-error");
    let socket = start_fake(&dir, fake());
    let snapshot = write_snapshot(&dir, json!([saved_tiled("kitty", "term", 1, 1, 800, 600)]));
    let out = run_restore(&dir, &socket, &snapshot, &["--post-hook", "("]);

    assert!(!out.status.success(), "invalid shell syntax must fail");
    assert!(!text(&out.stdout).contains("started in background"));
    assert!(text(&out.stderr).contains("cannot schedule post-hook"));
}

#[test]
fn unwritable_hook_log_reports_discarded_output_without_log_path() {
    let dir = tmpdir("hook-no-log");
    let socket = start_fake(&dir, fake());
    let snapshot = write_snapshot(&dir, json!([saved_tiled("kitty", "term", 1, 1, 800, 600)]));
    let marker = dir.join("hook-ran");
    let log = dir.join("hooks.log");
    symlink(dir.join("missing-target"), &log).unwrap();
    let hook = format!("touch {}", marker.display());
    let out = run_restore(
        &dir,
        &socket,
        &snapshot,
        &["--post-hook", &hook, "--hook-log", log.to_str().unwrap()],
    );

    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(wait_for_marker(&marker), "hook must still run");
    assert!(!text(&out.stdout).contains("hook log:"));
    assert!(text(&out.stderr).contains("hook output is discarded"));
}

#[test]
fn configured_script_and_cli_hooks_run_but_dry_run_and_no_hooks_skip_them() {
    let dir = tmpdir("hook-sources");
    let socket = start_fake(&dir, fake());
    let snapshot = write_snapshot(&dir, json!([saved_tiled("kitty", "term", 1, 1, 800, 600)]));
    let config = dir.join("config/niri-session-restore");
    std::fs::create_dir_all(&config).unwrap();
    let script_marker = dir.join("script-ran");
    let script = config.join("post-restore.sh");
    std::fs::write(&script, format!("#!/bin/sh\ntouch {}\n", script_marker.display())).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let first = dir.join("cli-one");
    let second = dir.join("cli-two");
    let first_hook = format!("touch {}", first.display());
    let second_hook = format!("touch {}", second.display());
    let args = ["--post-hook", &first_hook, "--post-hook", &second_hook];

    let dry = run_restore(&dir, &socket, &snapshot, &["--dry-run", "--post-hook", &first_hook]);
    assert!(dry.status.success());
    assert!(text(&dry.stdout).contains("would run 2 post-hook(s)"));
    assert!(!script_marker.exists() && !first.exists());

    let disabled = run_restore(&dir, &socket, &snapshot, &["--no-hooks", "--post-hook", &first_hook]);
    assert!(disabled.status.success());
    assert!(!script_marker.exists() && !first.exists());

    let out = run_restore(&dir, &socket, &snapshot, &args);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(text(&out.stdout).contains("post-hook #1 scheduled"));
    assert!(text(&out.stdout).contains("post-hook #2 scheduled"));
    assert!(text(&out.stdout).contains("post-hook #3 scheduled"));
    for marker in [&script_marker, &first, &second] {
        assert!(wait_for_marker(marker), "missing marker: {}", marker.display());
    }
}

#[test]
fn failed_background_hook_is_reported_only_in_log() {
    let dir = tmpdir("hook-async-failure");
    let socket = start_fake(&dir, fake());
    let snapshot = write_snapshot(&dir, json!([saved_tiled("kitty", "term", 1, 1, 800, 600)]));
    let log = dir.join("state/niri-session-restore/hooks.log");
    let out = run_restore(
        &dir,
        &socket,
        &snapshot,
        &["--post-hook", "echo hook-failed >&2; exit 7"],
    );

    assert!(out.status.success(), "background exit cannot change restore status");
    assert!(text(&out.stdout).contains("scheduled in background"));
    assert!(wait_for_log(&log, "hook-failed"));
    assert!(wait_for_log(&log, "post-hook exit status: 7"));
}

#[test]
fn save_tmp_symlink_and_hardlink_are_not_followed() {
    let dir = tmpdir("tmp-links");
    let socket = start_fake(&dir, fake());
    let snapshot = dir.join("session.json");
    let pidfile = dir.join("pid");

    let mut child = Command::new("sh")
        .arg("-c")
        .arg(r#"echo $$ > "$1"; read _; exec "$2" save --file "$3""#)
        .arg("sh")
        .arg(&pidfile)
        .arg(env!("CARGO_BIN_EXE_niri-session-restore"))
        .arg(&snapshot)
        .env("NIRI_SOCKET", &socket)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();

    let pid = {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Ok(text) = std::fs::read_to_string(&pidfile) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    break pid;
                }
            }
            assert!(Instant::now() < deadline, "save did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    let symlink_victim = dir.join("symlink-victim");
    let hardlink_victim = dir.join("hardlink-victim");
    std::fs::write(&symlink_victim, b"one").unwrap();
    std::fs::write(&hardlink_victim, b"two").unwrap();
    for victim in [&symlink_victim, &hardlink_victim] {
        std::fs::set_permissions(victim, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    symlink(
        &symlink_victim,
        dir.join(format!(".session.json.tmp-{pid}-0")),
    )
    .unwrap();
    std::fs::hard_link(
        &hardlink_victim,
        dir.join(format!(".session.json.tmp-{pid}-1")),
    )
    .unwrap();

    child.stdin.take().unwrap().write_all(b"go\n").unwrap();
    assert!(child.wait().unwrap().success(), "save failed");
    assert_eq!(std::fs::read(&symlink_victim).unwrap(), b"one");
    assert_eq!(std::fs::read(&hardlink_victim).unwrap(), b"two");
    assert_eq!(mode(&symlink_victim), 0o644);
    assert_eq!(mode(&hardlink_victim), 0o644);
    let saved: Value = serde_json::from_slice(&std::fs::read(&snapshot).unwrap()).unwrap();
    assert_eq!(saved["version"], 1);
}

#[test]
fn save_default_omits_argv_and_cwd_until_include_context() {
    let marker = "NSR_SYNTHETIC_ARG_MARKER";
    let dir = tmpdir("save-privacy");
    let cwd = dir.join(marker);
    std::fs::create_dir_all(&cwd).unwrap();
    let mut helper = Command::new("python3")
        .arg("-c")
        .arg("import time; time.sleep(30)")
        .arg(marker)
        .current_dir(&cwd)
        .spawn()
        .unwrap();
    let live = fake();
    live.windows.lock().unwrap()[0].pid = Some(helper.id() as i32);
    let socket = start_fake(&dir, live);
    let snapshot = dir.join("session.json");
    let path = snapshot.to_str().unwrap();

    let out = run_save(&dir, &socket, &["--file", path]);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    let raw = std::fs::read_to_string(&snapshot).unwrap();
    assert!(!raw.contains(marker), "default snapshot leaked argv/cwd");
    let saved: Value = serde_json::from_slice(raw.as_bytes()).unwrap();
    assert_eq!(saved["windows"][0]["cmdline"], json!([]));
    assert_eq!(saved["windows"][0]["cwd"], Value::Null);

    let out = run_save(&dir, &socket, &["--file", path, "--include-context"]);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    let raw = std::fs::read_to_string(&snapshot).unwrap();
    assert!(raw.contains(marker), "explicit context save must include argv/cwd");
    let saved: Value = serde_json::from_slice(raw.as_bytes()).unwrap();
    assert!(saved["windows"][0]["cmdline"].to_string().contains(marker));
    assert!(saved["windows"][0]["cwd"].as_str().unwrap().contains(marker));

    let _ = helper.kill();
    let _ = helper.wait();
}

#[test]
fn diagnostics_hide_argv_cwd_and_hook_text() {
    let marker = "NSR_SYNTHETIC_SECRET_MARKER";
    let dir = tmpdir("privacy-output");
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let socket = start_fake(&dir, live);
    let snapshot = write_snapshot(&dir, json!([{
        "app_id": "private-app",
        "title": "private window",
        "cmdline": ["/bin/true", marker],
        "cwd": format!("/tmp/{marker}"),
        "workspace": {"Name": {"name": "main", "output": "eDP-1"}},
        "placement": {"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}},
        "focused": true
    }]));

    let out = run_restore(&dir, &socket, &snapshot, &["--dry-run"]);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(!text(&out.stdout).contains(marker), "dry-run leaked argv/cwd");
    assert!(!text(&out.stderr).contains(marker), "dry-run stderr leaked argv/cwd");

    let out = run_restore(
        &dir,
        &socket,
        &snapshot,
        &["--verbose", "--timeout", "0", "--allow-saved-commands"],
    );
    assert!(!out.status.success(), "spawn attempt without a window must fail");
    assert!(!text(&out.stdout).contains(marker), "verbose leaked argv/cwd");
    assert!(!text(&out.stderr).contains(marker), "error output leaked argv/cwd");

    let dir = tmpdir("privacy-hook");
    let socket = start_fake(&dir, fake());
    let snapshot = write_snapshot(&dir, json!([saved_tiled("kitty", "term", 1, 1, 800, 600)]));
    let hook = format!("echo {marker}");
    let out = run_restore(&dir, &socket, &snapshot, &["--post-hook", hook.as_str()]);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(!text(&out.stdout).contains(marker), "hook text leaked to stdout");
    assert!(!text(&out.stderr).contains(marker), "hook text leaked to stderr");
}

#[test]
fn legacy_snapshot_with_cmdline_still_spawns() {
    let dir = tmpdir("legacy-cmdline");
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let (socket, fake_state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([{
        "app_id": "legacy-app",
        "title": "legacy",
        "cmdline": ["/bin/true", "legacy-marker"],
        "cwd": null,
        "workspace": {"Name": {"name": "main", "output": "eDP-1"}},
        "placement": {"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}},
        "focused": true
    }]));

    let out = run_restore(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "0", "--no-hooks", "--allow-saved-commands"],
    );
    assert!(!out.status.success(), "no window appeared, so restore must fail");
    let actions = fake_state.actions.lock().unwrap();
    assert!(
        actions.iter().any(|action| action.contains("legacy-marker")),
        "legacy cmdline was not used for spawn: {actions:?}"
    );
}

fn command_snapshot(dir: &Path, marker: &str) -> PathBuf {
    write_snapshot(dir, json!([{
        "app_id": "marker-app",
        "title": "marker",
        "cmdline": ["/bin/true", marker],
        "cwd": null,
        "workspace": {"Name": {"name": "main", "output": "eDP-1"}},
        "placement": {"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}},
        "focused": true
    }]))
}

#[test]
fn foreign_file_does_not_spawn_without_flag() {
    let marker = "NSR_REPLAY_COMMAND_MARKER";
    let dir = tmpdir("foreign-default");
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = command_snapshot(&dir, marker);

    let out = run_restore(&dir, &socket, &snapshot, &["--timeout", "0", "--no-hooks"]);
    assert!(out.status.success(), "foreign file without launch must still place open windows: {}", text(&out.stderr));
    let actions = state.actions.lock().unwrap();
    assert!(
        !actions.iter().any(|action| action.contains(marker)),
        "foreign --file replayed saved argv by default"
    );
    assert!(
        !actions.iter().any(|action| action.contains("SpawnSh")),
        "foreign --file launched something by default: {actions:?}"
    );
    drop(actions);

    let dir = tmpdir("foreign-allowed");
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = command_snapshot(&dir, marker);
    let out = run_restore(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "0", "--no-hooks", "--allow-saved-commands"],
    );
    assert!(!out.status.success());
    assert!(
        state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains(marker)),
        "--allow-saved-commands did not replay saved argv"
    );

    let dir = tmpdir("foreign-no-spawn");
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = command_snapshot(&dir, marker);
    let out = run_restore(
        &dir,
        &socket,
        &snapshot,
        &[
            "--timeout",
            "0",
            "--no-hooks",
            "--allow-saved-commands",
            "--no-spawn",
        ],
    );
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(
        !state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains("SpawnSh")),
        "--no-spawn must take priority over --allow-saved-commands"
    );
}

#[test]
fn default_state_still_replays_local_saved_commands() {
    let marker = "NSR_LOCAL_COMMAND_MARKER";
    let dir = tmpdir("local-default");
    let state_dir = dir.join("state");
    let app = state_dir.join("niri-session-restore");
    std::fs::create_dir_all(&app).unwrap();
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = command_snapshot(&dir, marker);
    std::fs::copy(&snapshot, app.join("session.json")).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_niri-session-restore"))
        .args(["restore", "--timeout", "0", "--no-hooks"])
        .env("NIRI_SOCKET", &socket)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_STATE_HOME", &state_dir)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains(marker)),
        "local default state did not replay saved argv"
    );
}

#[test]
fn invalid_snapshot_is_rejected_before_ipc() {
    let dir = tmpdir("invalid-snapshot");
    let snapshot = dir.join("bad.json");
    std::fs::write(
        &snapshot,
        br#"{"version": 2, "created_at": 0, "outputs": [], "windows": []}"#,
    )
    .unwrap();

    let out = run_restore(
        &dir,
        Path::new("/tmp/nsr-no-such-niri.sock"),
        &snapshot,
        &[],
    );
    assert!(!out.status.success());
    let stderr = text(&out.stderr);
    assert!(stderr.contains("unsupported snapshot version"), "{stderr}");
    assert!(!stderr.contains("cannot connect"), "{stderr}");
}

#[test]
fn foreign_stack_next_to_restored_window_is_not_dissolved() {
    let dir = tmpdir("foreign-stack");
    let mut live = fake();
    live.windows = Mutex::new(vec![
        window(7, "kitty", "term", 1, 1, 1, 800, 600),
        window(10, "other", "other-one", 1, 2, 1, 400, 600),
        window(11, "other", "other-two", 1, 2, 2, 400, 600),
    ]);
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_tiled("kitty", "term", 1, 1, 800, 600)]));

    let out = run_restore(&dir, &socket, &snapshot, &["--timeout", "0", "--no-hooks"]);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(
        !state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains("ExpelWindowFromColumn")),
        "foreign stack was dissolved"
    );
}

#[test]
fn duplicate_titles_without_app_id_are_ambiguous() {
    let dir = tmpdir("ambiguous-title");
    let mut live = fake();
    live.windows = Mutex::new(vec![
        window(7, "first", "same-title", 1, 1, 1, 800, 600),
        window(8, "second", "same-title", 1, 1, 1, 800, 600),
    ]);
    let (socket, state) = start_fake_shared(&dir, live);
    let saved = saved_window(
        None,
        "same-title",
        json!({"Name": {"name": "main", "output": "eDP-1"}}),
        json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
    );
    let snapshot = write_snapshot(&dir, json!([saved]));

    let out = run_restore(&dir, &socket, &snapshot, &["--timeout", "0", "--no-hooks"]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("ambiguous"), "stderr: {}", text(&out.stderr));
    assert!(
        !state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains("MoveColumnToIndex")),
        "ambiguous window was moved"
    );
}

#[test]
fn late_title_fallback_ignores_old_windows() {
    let dir = tmpdir("late-old-window");
    let mut live = fake();
    live.windows = Mutex::new(vec![window(20, "old-app", "term", 1, 2, 1, 800, 600)]);
    live.spawn_windows = Mutex::new(vec![window(30, "new-app", "term", 1, 1, 1, 800, 600)]);
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([{
        "app_id": "saved-app",
        "title": "term",
        "cmdline": [],
        "cwd": null,
        "workspace": {"Name": {"name": "main", "output": "eDP-1"}},
        "placement": {"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}},
        "focused": true
    }]));

    let out = run_restore(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "2", "--no-hooks", "--allow-saved-commands"],
    );
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    let actions = state.actions.lock().unwrap();
    assert!(
        actions.iter().any(|action| action.contains("id: Some(30)")),
        "new window was not placed: {actions:?}"
    );
    assert!(
        !actions.iter().any(|action| action.contains("id: Some(20)")),
        "old window was captured by the title fallback: {actions:?}"
    );
}

#[test]
fn vanished_target_is_skipped_without_focus_actions() {
    let dir = tmpdir("vanished-target");
    let mut live = fake();
    live.hide_after = Some(2);
    live.hidden = vec![7];
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_tiled("kitty", "term", 1, 1, 800, 600)]));

    let out = run_restore(&dir, &socket, &snapshot, &["--timeout", "0", "--no-hooks"]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("disappeared"), "stderr: {}", text(&out.stderr));
    assert!(
        !text(&out.stdout).contains("layout verified:"),
        "vanished target reported success: {}",
        text(&out.stdout)
    );
    assert!(
        !text(&out.stdout).contains("restored "),
        "vanished target reported success: {}",
        text(&out.stdout)
    );
    let actions = state.actions.lock().unwrap();
    assert!(
        !actions.iter().any(|action| action.contains("ExpelWindowFromColumn")),
        "vanished target still attempted stack actions: {actions:?}"
    );
}

#[test]
fn rejected_focus_window_stops_dependent_actions() {
    let dir = tmpdir("focus-rejected");
    let mut live = fake();
    live.reject = vec!["FocusWindow".to_string()];
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_tiled("kitty", "term", 1, 1, 800, 600)]));

    let out = run_restore(&dir, &socket, &snapshot, &["--timeout", "0", "--no-hooks"]);
    assert!(!out.status.success());
    let actions = state.actions.lock().unwrap();
    assert!(
        !actions.iter().any(|action| action.contains("FocusTiling")),
        "FocusTiling ran after FocusWindow failed: {actions:?}"
    );
    assert!(
        !actions.iter().any(|action| action.contains("MoveColumnToIndex")),
        "MoveColumnToIndex ran after FocusWindow failed: {actions:?}"
    );
    assert!(
        !actions.iter().any(|action| action.contains("ConsumeWindowIntoColumn")),
        "ConsumeWindowIntoColumn ran after FocusWindow failed: {actions:?}"
    );
}

#[test]
fn duplicate_titles_with_known_app_id_are_ambiguous() {
    let dir = tmpdir("ambiguous-app-title");
    let mut live = fake();
    live.windows = Mutex::new(vec![
        window(7, "kitty", "same-title", 1, 1, 1, 800, 600),
        window(8, "kitty", "same-title", 1, 1, 1, 800, 600),
    ]);
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_tiled("kitty", "same-title", 1, 1, 800, 600)]));

    let out = run_restore(&dir, &socket, &snapshot, &["--timeout", "0", "--no-hooks"]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("ambiguous"), "stderr: {}", text(&out.stderr));
    assert!(
        !state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains("MoveColumnToIndex")),
        "ambiguous same-app window was moved"
    );
}

#[test]
fn rejected_expel_stops_ordering_before_column_moves() {
    let dir = tmpdir("expel-rejected");
    let mut live = fake();
    live.windows = Mutex::new(vec![
        window(7, "kitty", "term", 1, 1, 1, 800, 600),
        window(10, "other", "other", 1, 1, 2, 800, 600),
    ]);
    live.reject = vec!["ExpelWindowFromColumn".to_string()];
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_tiled("kitty", "term", 1, 1, 800, 600)]));

    let out = run_restore(&dir, &socket, &snapshot, &["--timeout", "0", "--no-hooks"]);
    assert!(!out.status.success());
    let actions = state.actions.lock().unwrap();
    assert!(
        !actions.iter().any(|action| action.contains("MoveColumnToIndex")),
        "MoveColumnToIndex ran after expel failed: {actions:?}"
    );
    assert!(
        !actions.iter().any(|action| action.contains("ConsumeWindowIntoColumn")),
        "ConsumeWindowIntoColumn ran after expel failed: {actions:?}"
    );
}

#[test]
fn unnoticeable_expel_stops_column_ordering() {
    let dir = tmpdir("expel-no-effect");
    let mut live = fake();
    live.windows = Mutex::new(vec![
        window(7, "kitty", "term", 1, 1, 1, 800, 600),
        window(10, "other", "other", 1, 1, 2, 800, 600),
    ]);
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_tiled("kitty", "term", 1, 1, 800, 600)]));

    let out = run_restore(&dir, &socket, &snapshot, &["--timeout", "0", "--no-hooks"]);
    assert!(!out.status.success(), "mixed stack must fail the restore");
    assert!(
        !text(&out.stdout).contains("layout verified:"),
        "success was reported: {}",
        text(&out.stdout)
    );
    assert!(
        !text(&out.stdout).contains("restored "),
        "success was reported: {}",
        text(&out.stdout)
    );
    let actions = state.actions.lock().unwrap();
    assert!(
        !actions.iter().any(|action| action.contains("MoveColumnToIndex")),
        "MoveColumnToIndex ran although the mixed stack remained: {actions:?}"
    );
    assert!(
        !actions.iter().any(|action| action.contains("ConsumeWindowIntoColumn")),
        "ConsumeWindowIntoColumn ran although the mixed stack remained: {actions:?}"
    );
    assert!(
        text(&out.stderr).contains("share a column"),
        "missing error text: {}",
        text(&out.stderr)
    );
}

#[test]
fn renamed_unique_output_is_used() {
    let dir = tmpdir("renamed-output");
    let mut live = fake();
    live.outputs = HashMap::from([
        (
            "DP-1".to_string(),
            output_named("DP-1", "Fake", "Other", None, 1920, 1080, true),
        ),
        (
            "DP-2".to_string(),
            output_named("DP-2", "Fake", "Panel", None, 1920, 1080, true),
        ),
    ]);
    live.workspaces = vec![
        workspace_on(1, 1, "main", "DP-2"),
        workspace_on(2, 2, "other", "DP-1"),
    ];
    live.windows = Mutex::new(vec![window(7, "kitty", "term", 2, 1, 1, 800, 600)]);
    let (socket, state) = start_fake_shared(&dir, live);
    let outputs = json!([{
        "name": "eDP-1", "make": "Fake", "model": "Panel", "serial": null,
        "width": 1920, "height": 1080
    }]);
    let snapshot = write_snapshot_with_outputs(
        &dir,
        outputs,
        json!([saved_window(
            Some("kitty"),
            "term",
            json!({"Name": {"name": "main", "output": "eDP-1"}}),
            json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
        )]),
    );

    let out = run_restore(&dir, &socket, &snapshot, &["--timeout", "0", "--no-hooks"]);
    assert!(!out.status.success(), "static fake cannot complete the move");
    let actions = state.actions.lock().unwrap();
    assert!(
        actions
            .iter()
            .any(|action| action.contains("output: \"DP-2\"")),
        "the renamed output was not targeted: {actions:?}"
    );
    assert!(
        !actions
            .iter()
            .any(|action| action.contains("output: \"eDP-1\"")),
        "the stale output name was used: {actions:?}"
    );
}

#[test]
fn ambiguous_identical_outputs_do_not_move_windows() {
    let dir = tmpdir("ambiguous-outputs");
    let mut live = fake();
    live.outputs = HashMap::from([
        (
            "A".to_string(),
            output_named("A", "Fake", "Same", None, 1920, 1080, true),
        ),
        (
            "B".to_string(),
            output_named("B", "Fake", "Same", None, 1920, 1080, true),
        ),
    ]);
    live.workspaces = vec![
        workspace_on(1, 1, "main", "A"),
        workspace_on(2, 2, "other", "B"),
    ];
    live.windows = Mutex::new(vec![window(7, "kitty", "term", 1, 1, 1, 800, 600)]);
    let (socket, state) = start_fake_shared(&dir, live);
    let outputs = json!([{
        "name": "eDP-1", "make": "Fake", "model": "Same", "serial": null,
        "width": 1920, "height": 1080
    }]);
    let snapshot = write_snapshot_with_outputs(
        &dir,
        outputs,
        json!([saved_window(
            Some("kitty"),
            "term",
            json!({"Name": {"name": "main", "output": "eDP-1"}}),
            json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
        )]),
    );

    let out = run_restore(&dir, &socket, &snapshot, &["--timeout", "0", "--no-hooks"]);
    assert!(!out.status.success());
    let actions = state.actions.lock().unwrap();
    assert!(
        !actions
            .iter()
            .any(|action| action.contains("MoveWindowToMonitor")
                || action.contains("MoveWindowToWorkspace")),
        "ambiguous output caused a move: {actions:?}"
    );
}

#[test]
fn disconnected_output_does_not_move_windows() {
    let dir = tmpdir("disconnected-output");
    let mut live = fake();
    live.outputs = HashMap::new();
    live.workspaces = Vec::new();
    live.windows = Mutex::new(vec![window(7, "kitty", "term", 1, 1, 1, 800, 600)]);
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(
        &dir,
        json!([saved_window(
            Some("kitty"),
            "term",
            json!({"Name": {"name": "main", "output": "eDP-1"}}),
            json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
        )]),
    );

    let out = run_restore(&dir, &socket, &snapshot, &["--timeout", "0", "--no-hooks"]);
    assert!(!out.status.success());
    let actions = state.actions.lock().unwrap();
    assert!(
        !actions
            .iter()
            .any(|action| action.contains("MoveWindowToMonitor")
                || action.contains("MoveWindowToWorkspace")),
        "disconnected output caused a move: {actions:?}"
    );
}

#[test]
fn reduced_logical_viewport_adapts_floating_geometry() {
    let dir = tmpdir("reduced-viewport");
    let mut live = fake();
    live.outputs = HashMap::from([(
        "eDP-1".to_string(),
        output_named("eDP-1", "Fake", "Panel", None, 1280, 720, true),
    )]);
    live.workspaces = vec![workspace(1, 1, "main")];
    live.windows = Mutex::new(vec![floating_window(7, "kitty", "term", 1, 880.0, 453.0, 400, 267)]);
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(
        &dir,
        json!([saved_window(
            Some("kitty"),
            "term",
            json!({"Name": {"name": "main", "output": "eDP-1"}}),
            json!({"Floating": {"x": 1500.0, "y": 700.0, "width": 600, "height": 400}}),
        )]),
    );

    let out = run_restore(&dir, &socket, &snapshot, &["--timeout", "0", "--no-hooks"]);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(text(&out.stdout).contains("layout verified:"));
    let actions = state.actions.lock().unwrap();
    assert!(
        actions.iter().any(|action| action.contains("SetFixed(400)")),
        "adapted width was not applied: {actions:?}"
    );
    assert!(
        actions.iter().any(|action| action.contains("SetFixed(267)")),
        "adapted height was not applied: {actions:?}"
    );
    assert!(
        actions.iter().any(|action| action.contains("SetFixed(880")),
        "adapted x was not applied: {actions:?}"
    );
    assert!(
        actions.iter().any(|action| action.contains("SetFixed(453")),
        "adapted y was not applied: {actions:?}"
    );
}

#[test]
fn disabled_output_does_not_move_windows() {
    let dir = tmpdir("disabled-output");
    let mut live = fake();
    live.outputs = HashMap::from([(
        "eDP-1".to_string(),
        output_named("eDP-1", "Fake", "Panel", None, 1920, 1080, false),
    )]);
    live.workspaces = vec![workspace(1, 1, "main")];
    live.windows = Mutex::new(vec![window(7, "kitty", "term", 1, 1, 1, 800, 600)]);
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(
        &dir,
        json!([saved_window(
            Some("kitty"),
            "term",
            json!({"Name": {"name": "main", "output": "eDP-1"}}),
            json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
        )]),
    );

    let out = run_restore(&dir, &socket, &snapshot, &["--timeout", "0", "--no-hooks"]);
    assert!(!out.status.success());
    let actions = state.actions.lock().unwrap();
    assert!(
        !actions
            .iter()
            .any(|action| action.contains("MoveWindowToMonitor")
                || action.contains("MoveWindowToWorkspace")),
        "disabled output caused a move: {actions:?}"
    );
}

#[test]
fn unavailable_output_skips_spawn_for_missing_window() {
    let dir = tmpdir("unavailable-spawn");
    let mut live = fake();
    live.outputs = HashMap::new();
    live.workspaces = Vec::new();
    live.windows = Mutex::new(Vec::new());
    let (socket, state) = start_fake_shared(&dir, live);
    let marker = "NSR_UNAVAILABLE_SPAWN_MARKER";
    let snapshot = write_snapshot(
        &dir,
        json!([saved_window(
            Some("late-app"),
            "late",
            json!({"Name": {"name": "main", "output": "eDP-1"}}),
            json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
        )]),
    );
    // Add an explicit argv so the old spawn path would have used it.
    let mut value: serde_json::Value = serde_json::from_slice(&std::fs::read(&snapshot).unwrap()).unwrap();
    value["windows"][0]["cmdline"] = json!(["/bin/true", marker]);
    std::fs::write(&snapshot, serde_json::to_vec(&value).unwrap()).unwrap();

    let out = run_restore(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "0", "--no-hooks", "--allow-saved-commands"],
    );
    assert!(!out.status.success());
    let stderr = text(&out.stderr);
    assert!(stderr.contains("unavailable or ambiguous"), "{stderr}");
    assert!(
        !state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains("SpawnSh")),
        "spawn happened despite an unavailable output"
    );
}

fn run_restore_env(
    dir: &Path,
    socket: &Path,
    snapshot: &Path,
    extra: &[&str],
    envs: &[(&str, &str)],
) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_niri-session-restore"));
    command
        .arg("restore")
        .arg("--file")
        .arg(snapshot)
        .env("NIRI_SOCKET", socket)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_STATE_HOME", dir.join("state"));
    for (key, value) in envs {
        command.env(key, value);
    }
    for arg in extra {
        command.arg(arg);
    }
    command.output().unwrap()
}

fn write_desktop(dir: &Path, id: &str, body: &str) {
    let applications = dir.join("applications");
    std::fs::create_dir_all(&applications).unwrap();
    std::fs::write(applications.join(format!("{id}.desktop")), body).unwrap();
}

#[test]
fn desktop_duplicate_id_uses_xdg_data_home_first() {
    let dir = tmpdir("desktop-priority");
    let user_data = dir.join("user");
    let system_data = dir.join("system");
    write_desktop(&user_data, "priority-app", "[Desktop Entry]\nName=User\nExec=/bin/echo USER_MARKER\n");
    write_desktop(&system_data, "priority-app", "[Desktop Entry]\nName=System\nExec=/bin/echo SYSTEM_MARKER\n");
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_window(
        Some("priority-app"),
        "priority",
        json!({"Name": {"name": "main", "output": "eDP-1"}}),
        json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
    )]));

    let user = user_data.to_str().unwrap();
    let system = system_data.to_str().unwrap();
    let out = run_restore_env(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "0", "--no-hooks", "--allow-saved-commands"],
        &[("XDG_DATA_HOME", user), ("XDG_DATA_DIRS", system)],
    );
    assert!(!out.status.success());
    let actions = state.actions.lock().unwrap();
    assert!(
        actions.iter().any(|action| action.contains("USER_MARKER")),
        "user desktop entry was not used: {actions:?}"
    );
    assert!(
        !actions.iter().any(|action| action.contains("SYSTEM_MARKER")),
        "system duplicate won: {actions:?}"
    );
}

#[test]
fn cold_start_chromium_browser_alias_uses_desktop_exec_without_touching_foreign() {
    let dir = tmpdir("chromium-browser-alias");
    let user_data = dir.join("user");
    let system_data = dir.join("system");
    write_desktop(
        &user_data,
        "chromium",
        "[Desktop Entry]\nName=Chromium\nExec=/bin/echo CHROMIUM_MARKER\n",
    );
    let mut live = fake();
    live.workspaces = vec![workspace(1, 1, "main"), workspace(2, 2, "other")];
    live.windows = Mutex::new(vec![
        window(11, "dev.conduit", "Conduit", 1, 1, 1, 800, 600),
        window(99, "foreign-app", "foreign", 2, 1, 1, 700, 500),
    ]);
    live.spawn_windows = Mutex::new(vec![window(42, "chromium", "chromium", 1, 2, 1, 800, 600)]);
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(
        &dir,
        json!([
            saved_window(
                Some("dev.conduit"),
                "Conduit",
                json!({"Name": {"name": "main", "output": "eDP-1"}}),
                json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
            ),
            saved_window(
                Some("chromium-browser"),
                "chromium",
                json!({"Name": {"name": "main", "output": "eDP-1"}}),
                json!({"Tiled": {"col": 2, "tile": 1, "width": 800, "height": 600}}),
            ),
        ]),
    );

    let out = run_restore_env(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "2", "--no-hooks", "--allow-saved-commands"],
        &[
            ("XDG_DATA_HOME", user_data.to_str().unwrap()),
            ("XDG_DATA_DIRS", system_data.to_str().unwrap()),
        ],
    );
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(
        text(&out.stdout).contains("layout verified: 2 window(s)"),
        "stdout: {}",
        text(&out.stdout)
    );
    let actions = state.actions.lock().unwrap();
    let spawn = actions
        .iter()
        .find(|action| action.contains("SpawnSh"))
        .expect("chromium was not spawned");
    assert!(
        spawn.contains("CHROMIUM_MARKER"),
        "spawn did not use the chromium.desktop alias: {spawn}"
    );
    assert!(
        !spawn.contains("chromium-browser"),
        "spawn used the unavailable bare app id: {spawn}"
    );
    assert!(
        !actions.iter().any(|action| action.contains("id: Some(99)")),
        "foreign window was touched: {actions:?}"
    );
}

#[test]
fn exact_desktop_id_error_is_not_bypassed_by_alias() {
    let dir = tmpdir("chromium-browser-bad-exact");
    let user_data = dir.join("user");
    let system_data = dir.join("system");
    write_desktop(
        &user_data,
        "chromium-browser",
        "[Desktop Entry]\nName=Broken Chromium\nExec=/bin/echo BROKEN %z\n",
    );
    write_desktop(
        &user_data,
        "chromium",
        "[Desktop Entry]\nName=Chromium Alias\nExec=/bin/echo ALIAS_MARKER\n",
    );
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_tiled(
        "chromium-browser",
        "chromium",
        1,
        1,
        800,
        600
    )]));

    let out = run_restore_env(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "0", "--no-hooks", "--allow-saved-commands"],
        &[
            ("XDG_DATA_HOME", user_data.to_str().unwrap()),
            ("XDG_DATA_DIRS", system_data.to_str().unwrap()),
        ],
    );
    assert!(!out.status.success());
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("unsupported Exec field code %z"),
        "stderr: {stderr}"
    );
    assert!(
        !stderr.contains("ALIAS_MARKER"),
        "invalid exact entry was bypassed by alias: {stderr}"
    );
    assert!(
        !state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains("SpawnSh")),
        "invalid exact desktop entry still spawned"
    );
}

#[test]
fn flatpak_desktop_in_xdg_data_dirs_is_used() {
    let dir = tmpdir("desktop-flatpak");
    let flatpak_share = dir.join("flatpak/share");
    write_desktop(&flatpak_share, "flat-app", "[Desktop Entry]\nName=Flat\nExec=/bin/echo FLATPAK_MARKER\n");
    let user_data = dir.join("user");
    std::fs::create_dir_all(&user_data).unwrap();
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_window(
        Some("flat-app"),
        "flat",
        json!({"Name": {"name": "main", "output": "eDP-1"}}),
        json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
    )]));

    let out = run_restore_env(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "0", "--no-hooks", "--allow-saved-commands"],
        &[
            ("XDG_DATA_HOME", user_data.to_str().unwrap()),
            ("XDG_DATA_DIRS", flatpak_share.to_str().unwrap()),
        ],
    );
    assert!(!out.status.success());
    assert!(
        state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains("FLATPAK_MARKER")),
        "flatpak entry was not used"
    );
}

#[test]
fn missing_saved_cwd_is_not_cd_for_saved_argv() {
    let dir = tmpdir("saved-cwd-missing");
    let missing = dir.join("does-not-exist");
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([{
        "app_id": "saved-cwd-app",
        "title": "saved",
        "cmdline": ["/bin/true", "SAVED_ARG"],
        "cwd": missing.to_str().unwrap(),
        "workspace": {"Name": {"name": "main", "output": "eDP-1"}},
        "placement": {"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}},
        "focused": true
    }]));

    let out = run_restore_env(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "0", "--no-hooks", "--allow-saved-commands"],
        &[],
    );
    assert!(!out.status.success());
    let actions = state.actions.lock().unwrap();
    let spawn = actions
        .iter()
        .find(|action| action.contains("SpawnSh"))
        .expect("saved argv was not spawned");
    assert!(!spawn.contains("cd "), "missing cwd was used: {spawn}");
}

#[test]
fn desktop_fallback_does_not_reuse_saved_cwd() {
    let dir = tmpdir("desktop-cwd");
    let user_data = dir.join("user");
    write_desktop(&user_data, "desktop-cwd-app", "[Desktop Entry]\nName=Desktop Cwd\nExec=/bin/echo DESKTOP_CWD\n");
    let missing = dir.join("does-not-exist");
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([{
        "app_id": "desktop-cwd-app",
        "title": "desktop-cwd",
        "cmdline": [],
        "cwd": missing.to_str().unwrap(),
        "workspace": {"Name": {"name": "main", "output": "eDP-1"}},
        "placement": {"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}},
        "focused": true
    }]));

    let out = run_restore_env(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "0", "--no-hooks", "--allow-saved-commands"],
        &[("XDG_DATA_HOME", user_data.to_str().unwrap())],
    );
    assert!(!out.status.success());
    let actions = state.actions.lock().unwrap();
    let spawn = actions
        .iter()
        .find(|action| action.contains("SpawnSh"))
        .expect("desktop fallback was not spawned");
    assert!(!spawn.contains("cd "), "desktop fallback reused saved cwd: {spawn}");
}

#[test]
fn unsupported_desktop_exec_is_rejected_without_spawn() {
    let dir = tmpdir("desktop-bad-exec");
    let user_data = dir.join("user");
    write_desktop(&user_data, "bad-app", "[Desktop Entry]\nName=Bad\nExec=/bin/echo %z\n");
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_window(
        Some("bad-app"),
        "bad",
        json!({"Name": {"name": "main", "output": "eDP-1"}}),
        json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
    )]));

    let out = run_restore_env(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "0", "--no-hooks", "--allow-saved-commands"],
        &[("XDG_DATA_HOME", user_data.to_str().unwrap())],
    );
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("unsupported Exec field code %z"),
        "missing diagnostic: {}",
        text(&out.stderr)
    );
    assert!(
        !state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains("SpawnSh")),
        "invalid desktop Exec still spawned"
    );
}

#[test]
fn symlinked_desktop_file_is_followed_for_flatpak() {
    let dir = tmpdir("desktop-symlink");
    let flatpak_share = dir.join("flatpak/share");
    let target = dir.join("target.desktop");
    std::fs::write(&target, "[Desktop Entry]\nName=Symlink Flatpak\nExec=/bin/echo SYMLINK_MARKER\n").unwrap();
    let applications = flatpak_share.join("applications");
    std::fs::create_dir_all(&applications).unwrap();
    std::os::unix::fs::symlink(&target, applications.join("flat-symlink.desktop")).unwrap();
    let user_data = dir.join("user");
    std::fs::create_dir_all(&user_data).unwrap();
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_window(
        Some("flat-symlink"),
        "flat-symlink",
        json!({"Name": {"name": "main", "output": "eDP-1"}}),
        json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
    )]));

    let out = run_restore_env(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "0", "--no-hooks", "--allow-saved-commands"],
        &[
            ("XDG_DATA_HOME", user_data.to_str().unwrap()),
            ("XDG_DATA_DIRS", flatpak_share.to_str().unwrap()),
        ],
    );
    assert!(!out.status.success());
    assert!(
        state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains("SYMLINK_MARKER")),
        "symlinked desktop file was not used"
    );
}

#[test]
fn nodisplay_entry_is_launchable_by_explicit_id() {
    let dir = tmpdir("desktop-nodisplay");
    let user_data = dir.join("user");
    write_desktop(
        &user_data,
        "nodisplay-app",
        "[Desktop Entry]\nName=NoDisplay\nNoDisplay=true\nExec=/bin/echo NODISPLAY_MARKER\n",
    );
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_window(
        Some("nodisplay-app"),
        "nodisplay",
        json!({"Name": {"name": "main", "output": "eDP-1"}}),
        json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
    )]));

    let out = run_restore_env(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "0", "--no-hooks", "--allow-saved-commands"],
        &[("XDG_DATA_HOME", user_data.to_str().unwrap())],
    );
    assert!(!out.status.success());
    assert!(
        state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains("NODISPLAY_MARKER")),
        "NoDisplay entry was not launched by explicit ID"
    );
}

#[test]
fn hidden_user_entry_masks_system_entry_and_does_not_spawn() {
    let dir = tmpdir("desktop-hidden");
    let user_data = dir.join("user");
    let system_data = dir.join("system");
    write_desktop(
        &user_data,
        "hidden-app",
        "[Desktop Entry]\nName=Hidden\nHidden=true\nExec=/bin/echo USER_HIDDEN_MARKER\n",
    );
    write_desktop(
        &system_data,
        "hidden-app",
        "[Desktop Entry]\nName=System\nExec=/bin/echo SYSTEM_HIDDEN_MARKER\n",
    );
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_window(
        Some("hidden-app"),
        "hidden",
        json!({"Name": {"name": "main", "output": "eDP-1"}}),
        json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
    )]));

    let out = run_restore_env(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "0", "--no-hooks", "--allow-saved-commands"],
        &[
            ("XDG_DATA_HOME", user_data.to_str().unwrap()),
            ("XDG_DATA_DIRS", system_data.to_str().unwrap()),
        ],
    );
    assert!(!out.status.success());
    assert!(
        !state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains("SpawnSh")),
        "hidden desktop entry still spawned"
    );
}

#[test]
fn startup_wm_class_dedupes_duplicate_desktop_ids_by_xdg_priority() {
    let dir = tmpdir("desktop-wmclass");
    let user_data = dir.join("user");
    let system_data = dir.join("system");
    write_desktop(
        &user_data,
        "wm-ui",
        "[Desktop Entry]\nName=User WM\nStartupWMClass=wm-app\nExec=/bin/echo USER_WM_MARKER\n",
    );
    write_desktop(
        &system_data,
        "wm-ui",
        "[Desktop Entry]\nName=System WM\nStartupWMClass=wm-app\nExec=/bin/echo SYSTEM_WM_MARKER\n",
    );
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_window(
        Some("wm-app"),
        "wm",
        json!({"Name": {"name": "main", "output": "eDP-1"}}),
        json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
    )]));

    let out = run_restore_env(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "0", "--no-hooks", "--allow-saved-commands"],
        &[
            ("XDG_DATA_HOME", user_data.to_str().unwrap()),
            ("XDG_DATA_DIRS", system_data.to_str().unwrap()),
        ],
    );
    assert!(!out.status.success());
    let actions = state.actions.lock().unwrap();
    assert!(
        actions.iter().any(|action| action.contains("USER_WM_MARKER")),
        "user WMClass entry was not used: {actions:?}"
    );
    assert!(
        !actions.iter().any(|action| action.contains("SYSTEM_WM_MARKER")),
        "lower-priority duplicate ID won: {actions:?}"
    );
}

#[test]
fn duplicate_app_foreign_title_is_not_moved() {
    let dir = tmpdir("duplicate-app-foreign");
    let mut live = fake();
    live.windows = Mutex::new(vec![window(68, "kitty", "herdr", 1, 1, 1, 800, 600)]);
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(
        &dir,
        json!([
            saved_tiled("kitty", "term", 1, 1, 800, 600),
            saved_tiled("kitty", "term", 2, 1, 800, 600),
        ]),
    );

    let out = run_restore(&dir, &socket, &snapshot, &["--timeout", "0", "--no-hooks"]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("ambiguous"), "stderr: {}", text(&out.stderr));
    let actions = state.actions.lock().unwrap();
    assert!(
        !actions.iter().any(|action| action.contains("id: Some(68)")),
        "foreign Herdr window was touched: {actions:?}"
    );
}

#[test]
fn dry_run_reports_ambiguous_duplicate_app() {
    let dir = tmpdir("dry-run-ambiguous");
    let mut live = fake();
    live.windows = Mutex::new(vec![window(68, "kitty", "herdr", 1, 1, 1, 800, 600)]);
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(
        &dir,
        json!([
            saved_tiled("kitty", "term", 1, 1, 800, 600),
            saved_tiled("kitty", "term", 2, 1, 800, 600),
        ]),
    );

    let out = run_restore(&dir, &socket, &snapshot, &["--dry-run", "--no-hooks"]);
    assert!(!out.status.success(), "dry-run must fail on incomplete plan");
    assert!(
        text(&out.stderr).contains("ambiguous"),
        "stderr: {}",
        text(&out.stderr)
    );
    assert!(
        !state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains("id: Some(68)")),
        "dry-run touched the foreign window"
    );
}

#[test]
fn cold_start_two_identical_windows_are_assigned() {
    let dir = tmpdir("cold-start-identical");
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    live.spawn_windows = Mutex::new(vec![
        window(89, "kitty", "~", 1, 1, 1, 800, 600),
        window(90, "kitty", "~", 1, 2, 1, 800, 600),
    ]);
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(
        &dir,
        json!([
            saved_tiled("kitty", "~", 1, 1, 800, 600),
            saved_tiled("kitty", "~", 2, 1, 800, 600),
        ]),
    );

    let out = run_restore(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "2", "--no-hooks", "--allow-saved-commands"],
    );
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    let actions = state.actions.lock().unwrap();
    assert!(
        actions.iter().any(|action| action.contains("id: Some(89)")),
        "first spawned window was not assigned: {actions:?}"
    );
    assert!(
        actions.iter().any(|action| action.contains("id: Some(90)")),
        "second spawned window was not assigned: {actions:?}"
    );
}

#[test]
fn cold_start_incomplete_duplicate_set_is_ambiguous() {
    let dir = tmpdir("cold-start-incomplete");
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    live.spawn_windows = Mutex::new(vec![window(89, "kitty", "~", 1, 1, 1, 800, 600)]);
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(
        &dir,
        json!([
            saved_tiled("kitty", "~", 1, 1, 800, 600),
            saved_tiled("kitty", "~", 2, 1, 800, 600),
        ]),
    );

    let out = run_restore(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "0", "--no-hooks", "--allow-saved-commands"],
    );
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("ambiguous late window set"),
        "stderr: {}",
        text(&out.stderr)
    );
    let actions = state.actions.lock().unwrap();
    assert!(
        !actions.iter().any(|action| action.contains("FocusWindow")),
        "partial set was still moved: {actions:?}"
    );
}

#[test]
fn cold_start_extra_duplicate_candidates_are_ambiguous() {
    let dir = tmpdir("cold-start-extra");
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    live.spawn_windows = Mutex::new(vec![
        window(89, "kitty", "~", 1, 1, 1, 800, 600),
        window(90, "kitty", "~", 1, 2, 1, 800, 600),
        window(91, "kitty", "~", 1, 3, 1, 800, 600),
    ]);
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(
        &dir,
        json!([
            saved_tiled("kitty", "~", 1, 1, 800, 600),
            saved_tiled("kitty", "~", 2, 1, 800, 600),
        ]),
    );

    let out = run_restore(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "2", "--no-hooks", "--allow-saved-commands"],
    );
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("ambiguous late window set"),
        "stderr: {}",
        text(&out.stderr)
    );
    let actions = state.actions.lock().unwrap();
    assert!(
        !actions.iter().any(|action| action.contains("FocusWindow")),
        "extra set was still moved: {actions:?}"
    );
}

#[test]
fn cold_start_second_identical_window_arrives_after_first_poll() {
    let dir = tmpdir("cold-start-staggered");
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    live.spawn_windows = Mutex::new(vec![window(89, "kitty", "~", 1, 1, 1, 800, 600)]);
    live.delayed_windows = Mutex::new(vec![window(90, "kitty", "~", 1, 2, 1, 800, 600)]);
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(
        &dir,
        json!([
            saved_tiled("kitty", "~", 1, 1, 800, 600),
            saved_tiled("kitty", "~", 2, 1, 800, 600),
        ]),
    );

    let out = run_restore(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "2", "--no-hooks", "--allow-saved-commands"],
    );
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    let actions = state.actions.lock().unwrap();
    assert!(
        actions.iter().any(|action| action.contains("id: Some(89)")),
        "first window was not assigned: {actions:?}"
    );
    assert!(
        actions.iter().any(|action| action.contains("id: Some(90)")),
        "second window was not assigned after the next poll: {actions:?}"
    );
}

#[test]
fn preplaced_duplicate_windows_are_idempotent() {
    let dir = tmpdir("duplicate-idempotent");
    let mut live = fake();
    live.workspaces = vec![
        workspace_on(1, 1, "main", "eDP-1"),
        workspace_on(2, 2, "other", "eDP-1"),
        workspace_on(3, 3, "third", "eDP-1"),
    ];
    live.windows = Mutex::new(vec![
        window(7, "org.example.Editor", "Untitled", 1, 1, 1, 800, 600),
        window(8, "org.example.Editor", "Untitled", 2, 1, 1, 800, 600),
        window(9, "org.example.Editor", "Untitled", 3, 1, 1, 800, 600),
    ]);
    let socket = start_fake(&dir, live);
    let snapshot = write_snapshot(
        &dir,
        json!([
            saved_window(
                Some("org.example.Editor"),
                "Untitled",
                json!({"Name": {"name": "main", "output": "eDP-1"}}),
                json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
            ),
            saved_window(
                Some("org.example.Editor"),
                "Untitled",
                json!({"Name": {"name": "other", "output": "eDP-1"}}),
                json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
            ),
            saved_window(
                Some("org.example.Editor"),
                "Untitled",
                json!({"Name": {"name": "third", "output": "eDP-1"}}),
                json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
            ),
        ]),
    );

    let out = run_restore(&dir, &socket, &snapshot, &["--dry-run", "--no-hooks"]);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(
        !text(&out.stderr).contains("ambiguous"),
        "idempotent dry-run reported ambiguity: {}",
        text(&out.stderr)
    );
}

#[test]
fn duplicate_windows_still_ambiguous_when_targets_collide() {
    let dir = tmpdir("duplicate-collide");
    let mut live = fake();
    live.workspaces = vec![workspace_on(1, 1, "main", "eDP-1")];
    live.windows = Mutex::new(vec![
        window(7, "kitty", "~", 1, 1, 1, 800, 600),
        window(8, "kitty", "~", 1, 1, 1, 800, 600),
    ]);
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(
        &dir,
        json!([
            saved_window(
                Some("kitty"),
                "~",
                json!({"Name": {"name": "main", "output": "eDP-1"}}),
                json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
            ),
            saved_window(
                Some("kitty"),
                "~",
                json!({"Name": {"name": "main", "output": "eDP-1"}}),
                json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
            ),
        ]),
    );

    let out = run_restore(&dir, &socket, &snapshot, &["--dry-run", "--no-hooks"]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("ambiguous"), "stderr: {}", text(&out.stderr));
    assert!(
        !state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains("id: Some(7)")
                || action.contains("id: Some(8)")),
        "colliding duplicates were moved"
    );
}

#[test]
fn duplicate_app_unique_titles_on_foreign_workspaces_are_matched() {
    let dir = tmpdir("duplicate-title-fallback");
    let mut live = fake();
    live.workspaces = vec![
        workspace_on(1, 1, "main", "eDP-1"),
        workspace_on(2, 2, "other", "eDP-1"),
        workspace_on(3, 3, "foreign", "eDP-1"),
    ];
    live.windows = Mutex::new(vec![
        window(7, "kitty", "alpha", 3, 1, 1, 800, 600),
        window(8, "kitty", "beta", 3, 2, 1, 800, 600),
    ]);
    let socket = start_fake(&dir, live);
    let snapshot = write_snapshot(
        &dir,
        json!([
            saved_window(
                Some("kitty"),
                "alpha",
                json!({"Name": {"name": "main", "output": "eDP-1"}}),
                json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
            ),
            saved_window(
                Some("kitty"),
                "beta",
                json!({"Name": {"name": "other", "output": "eDP-1"}}),
                json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
            ),
        ]),
    );

    let out = run_restore(&dir, &socket, &snapshot, &["--dry-run", "--no-hooks"]);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(
        !text(&out.stderr).contains("ambiguous"),
        "unique-title duplicates were rejected: {}",
        text(&out.stderr)
    );
}

#[test]
fn dbus_activatable_desktop_without_exec_is_spawned() {
    let dir = tmpdir("desktop-dbus");
    let user_data = dir.join("user");
    write_desktop(
        &user_data,
        "org.example.App",
        "[Desktop Entry]\nType=Application\nName=Example App\nDBusActivatable=true\n",
    );
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_window(
        Some("org.example.App"),
        "org.example.App",
        json!({"Name": {"name": "main", "output": "eDP-1"}}),
        json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
    )]));

    let out = run_restore_env(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "0", "--no-hooks", "--allow-saved-commands"],
        &[("XDG_DATA_HOME", user_data.to_str().unwrap())],
    );
    assert!(!out.status.success(), "no window appeared, so restore must fail");
    let actions = state.actions.lock().unwrap();
    if gio_available() {
        assert!(
            actions
                .iter()
                .any(|action| action.contains("gio") && action.contains("org.example.App.desktop")),
            "DBusActivatable entry was not launched through gio: {actions:?}"
        );
    } else {
        assert!(
            !actions.iter().any(|action| action.contains("SpawnSh")),
            "missing gio still spawned a command"
        );
        assert!(
            text(&out.stderr).contains("requires the gio launcher"),
            "stderr: {}",
            text(&out.stderr)
        );
    }
}

#[test]
fn dbus_activatable_without_gio_reports_explicit_error() {
    let dir = tmpdir("desktop-dbus-no-gio");
    let user_data = dir.join("user");
    write_desktop(
        &user_data,
        "org.example.NoGio",
        "[Desktop Entry]\nType=Application\nName=No Gio\nDBusActivatable=true\n",
    );
    let empty_path = dir.join("no-gio-bin");
    std::fs::create_dir_all(&empty_path).unwrap();
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_window(
        Some("org.example.NoGio"),
        "no-gio",
        json!({"Name": {"name": "main", "output": "eDP-1"}}),
        json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
    )]));

    let out = run_restore_env(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "0", "--no-hooks", "--allow-saved-commands"],
        &[
            ("XDG_DATA_HOME", user_data.to_str().unwrap()),
            ("PATH", empty_path.to_str().unwrap()),
        ],
    );
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("requires the gio launcher"),
        "stderr: {}",
        text(&out.stderr)
    );
    assert!(
        !state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains("SpawnSh")),
        "no-gio DBus entry was spawned"
    );
}

#[test]
fn dbus_activatable_is_blocked_for_untrusted_file() {
    let dir = tmpdir("desktop-dbus-untrusted");
    let user_data = dir.join("user");
    write_desktop(
        &user_data,
        "org.example.Untrusted",
        "[Desktop Entry]\nType=Application\nName=Example Untrusted\nDBusActivatable=true\n",
    );
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_window(
        Some("org.example.Untrusted"),
        "org.example.Untrusted",
        json!({"Name": {"name": "main", "output": "eDP-1"}}),
        json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
    )]));

    let out = run_restore_env(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "0", "--no-hooks"],
        &[("XDG_DATA_HOME", user_data.to_str().unwrap())],
    );
    assert!(out.status.success(), "foreign file without opt-in stays no-spawn");
    assert!(
        !state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains("SpawnSh")),
        "untrusted --file launched a desktop entry"
    );
}

#[test]
fn missing_try_exec_desktop_is_not_spawned() {
    let dir = tmpdir("desktop-tryexec");
    let user_data = dir.join("user");
    write_desktop(
        &user_data,
        "try-app",
        "[Desktop Entry]\nName=Try App\nTryExec=/definitely/not/here\nExec=/bin/echo TRY_MARKER\n",
    );
    let mut live = fake();
    live.windows = Mutex::new(Vec::new());
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(&dir, json!([saved_window(
        Some("try-app"),
        "try",
        json!({"Name": {"name": "main", "output": "eDP-1"}}),
        json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
    )]));

    let out = run_restore_env(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "0", "--no-hooks", "--allow-saved-commands"],
        &[("XDG_DATA_HOME", user_data.to_str().unwrap())],
    );
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("TryExec"),
        "stderr: {}",
        text(&out.stderr)
    );
    assert!(
        !state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains("SpawnSh")),
        "entry with missing TryExec was spawned"
    );
}

#[test]
fn named_workspace_reindex_is_matched_by_name() {
    let dir = tmpdir("named-reindex");
    let mut live = fake();
    live.workspaces = vec![
        workspace_on(1, 7, "main", "eDP-1"),
        workspace_on(2, 1, "other", "eDP-1"),
    ];
    live.windows = Mutex::new(vec![window(7, "kitty", "term", 2, 1, 1, 800, 600)]);
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(
        &dir,
        json!([saved_window(
            Some("kitty"),
            "term",
            json!({"Name": {"name": "main", "output": "eDP-1"}}),
            json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
        )]),
    );

    let out = run_restore(&dir, &socket, &snapshot, &["--timeout", "0", "--no-hooks"]);
    assert!(!out.status.success(), "static fake cannot complete the move");
    assert!(
        state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains("reference: Name(\"main\")")),
        "named workspace was not used after reindex"
    );
}

#[test]
fn two_identical_outputs_unique_serials_are_mapped() {
    let dir = tmpdir("outputs-unique-serial");
    let mut live = fake();
    live.outputs = HashMap::from([
        (
            "C".to_string(),
            output_named("C", "Fake", "Same", Some("S2"), 1920, 1080, true),
        ),
        (
            "D".to_string(),
            output_named("D", "Fake", "Same", Some("S1"), 1920, 1080, true),
        ),
    ]);
    live.workspaces = vec![
        workspace_on(1, 1, "main", "D"),
        workspace_on(2, 2, "other", "C"),
    ];
    live.windows = Mutex::new(vec![
        window(7, "kitty", "alpha", 2, 1, 1, 800, 600),
        window(8, "kitty", "beta", 1, 1, 1, 800, 600),
    ]);
    let (socket, state) = start_fake_shared(&dir, live);
    let outputs = json!([
        {
            "name": "A", "make": "Fake", "model": "Same", "serial": "S1",
            "width": 1920, "height": 1080
        },
        {
            "name": "B", "make": "Fake", "model": "Same", "serial": "S2",
            "width": 1920, "height": 1080
        }
    ]);
    let snapshot = write_snapshot_with_outputs(
        &dir,
        outputs,
        json!([
            saved_window(
                Some("kitty"),
                "alpha",
                json!({"Name": {"name": "main", "output": "A"}}),
                json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
            ),
            saved_window(
                Some("kitty"),
                "beta",
                json!({"Name": {"name": "other", "output": "B"}}),
                json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
            ),
        ]),
    );

    let out = run_restore(&dir, &socket, &snapshot, &["--timeout", "0", "--no-hooks"]);
    assert!(!out.status.success(), "static fake cannot complete the moves");
    let actions = state.actions.lock().unwrap();
    assert!(
        actions.iter().any(|action| action.contains("output: \"D\"")),
        "serial S1 did not map to connector D: {actions:?}"
    );
    assert!(
        actions.iter().any(|action| action.contains("output: \"C\"")),
        "serial S2 did not map to connector C: {actions:?}"
    );
}

#[test]
fn scale_changed_logical_viewport_adapts_floating_geometry() {
    let dir = tmpdir("scale-viewport");
    let mut live = fake();
    live.outputs = HashMap::from([(
        "eDP-1".to_string(),
        output_scaled("eDP-1", "Fake", "Panel", None, 1280, 720, 1.5),
    )]);
    live.workspaces = vec![workspace(1, 1, "main")];
    live.windows = Mutex::new(vec![floating_window(7, "kitty", "term", 1, 880.0, 453.0, 400, 267)]);
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(
        &dir,
        json!([saved_window(
            Some("kitty"),
            "term",
            json!({"Name": {"name": "main", "output": "eDP-1"}}),
            json!({"Floating": {"x": 1500.0, "y": 700.0, "width": 600, "height": 400}}),
        )]),
    );

    let out = run_restore(&dir, &socket, &snapshot, &["--timeout", "0", "--no-hooks"]);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(text(&out.stdout).contains("layout verified:"));
    let actions = state.actions.lock().unwrap();
    assert!(
        actions.iter().any(|action| action.contains("SetFixed(400)")),
        "scale/viewport adaptation missing: {actions:?}"
    );
}

#[test]
fn tray_or_single_instance_spawn_without_window_is_reported() {
    let dir = tmpdir("tray-single-instance");
    let mut live = fake();
    live.windows = Mutex::new(vec![window(70, "tray-app", "tray", 1, 1, 1, 400, 300)]);
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(
        &dir,
        json!([saved_window(
            Some("spawn-app"),
            "spawn",
            json!({"Name": {"name": "main", "output": "eDP-1"}}),
            json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
        )]),
    );

    let out = run_restore(
        &dir,
        &socket,
        &snapshot,
        &["--timeout", "0", "--no-hooks", "--allow-saved-commands"],
    );
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("no window appeared"),
        "stderr: {}",
        text(&out.stderr)
    );
    assert!(
        !state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains("id: Some(70)")),
        "pre-existing tray window was touched"
    );
}

#[test]
fn handled_move_without_state_change_is_not_success() {
    let dir = tmpdir("handled-no-state");
    let mut live = fake();
    live.workspaces = vec![
        workspace_on(1, 1, "main", "eDP-1"),
        workspace_on(2, 2, "other", "eDP-1"),
    ];
    live.windows = Mutex::new(vec![window(7, "kitty", "term", 2, 1, 1, 800, 600)]);
    let (socket, state) = start_fake_shared(&dir, live);
    let snapshot = write_snapshot(
        &dir,
        json!([saved_window(
            Some("kitty"),
            "term",
            json!({"Name": {"name": "main", "output": "eDP-1"}}),
            json!({"Tiled": {"col": 1, "tile": 1, "width": 800, "height": 600}}),
        )]),
    );

    let out = run_restore(&dir, &socket, &snapshot, &["--timeout", "0", "--no-hooks"]);
    assert!(!out.status.success(), "Handled without state change must fail");
    assert!(
        text(&out.stderr).contains("expected"),
        "missing drift report: {}",
        text(&out.stderr)
    );
    assert!(
        !text(&out.stdout).contains("layout verified:"),
        "false success: {}",
        text(&out.stdout)
    );
    assert!(
        state
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|action| action.contains("MoveWindowToWorkspace")),
        "workspace move was not attempted"
    );
}
