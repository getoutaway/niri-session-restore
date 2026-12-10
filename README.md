# niri-session-restore

Save and restore window layouts in [niri](https://github.com/niri-wm/niri):
workspaces and monitors, **column order**, **column widths / window heights**,
**floating positions**, and launching missing applications.

Written in Rust against the official `niri-ipc` (26.4.0, matching niri 26.04).
No compositor patches are required; it only uses niri's IPC.

```console
$ niri-session-restore save
saved 12 window(s) (11 tiled, 1 floating) to ~/.local/state/niri-session-restore/session.json
$ niri-session-restore restore
restored 12 window(s)
```

## What it does

- Restores each window's workspace and monitor (by name, otherwise index + output; monitors matched by make/model/serial).
- Restores column order, stacked windows, column width, window height, floating position/size, and focus.
- Launches missing apps: a trusted local snapshot uses saved argv/cwd, otherwise the `.desktop` `Exec=` entry is used.
- For a foreign `--file` without `--allow-saved-commands`, launches nothing, but still uses the snapshot's `app_id`, title, and placement to match windows that are already open. Only launch data (saved argv/cwd and `.desktop`) is ignored.

## What it does not do

- **Fullscreen / maximized**: not exposed by niri IPC, so it cannot be captured or cleared.
- **Tabbed column display mode**: not exposed; the window stack is restored, but the column keeps its current mode.
- **Exact stack heights**: niri allows only one non-auto window per column; the rest get auto weights.
- **Application contents**: browser tabs, open files, shell history. `save --include-context` restarts terminals with saved `cwd`/argv, but not their internal state.
- **Identity of same-`app_id` windows**: when several snapshot windows share an `app_id`, a window is matched only if the saved title/placement identifies it uniquely. An ambiguous match is reported and `restore` exits non-zero; it never assigns windows arbitrarily.
- Windows absent from the snapshot are not touched, and extra windows are not closed.

## Requirements

- **niri 26.04** (IPC with `pos_in_scrolling_layout`, `move-column-to-index`, `set-window-width --id`). Other versions are untested.
- **Rust 1.85+** to build; the current version was built and tested on Rust 1.85.0.
- `python3` and the `niri` CLI in `PATH` only for the optional `tools/check-layout.py`.
- `gio` (GLib) for `.desktop` entries using `DBusActivatable`, `Path`, or `Terminal`; D-Bus activation also needs a session bus.

## Quick start

From an already cloned checkout (assuming `~/.local/bin` is in `PATH`):

```sh
cargo build --release --locked
install -Dm755 target/release/niri-session-restore ~/.local/bin/niri-session-restore
```

## Full installation

No root is needed. From the repository root:

```sh
cargo build --release --locked
BIN_DIR="${BIN_DIR:-$HOME/.local/bin}"
mkdir -p "$BIN_DIR"
install -m755 target/release/niri-session-restore "$BIN_DIR/niri-session-restore"
```

`BIN_DIR` must be in `PATH`; if `command -v niri-session-restore` prints nothing,
add the real directory to your shell profile:

```sh
export PATH="$HOME/.local/bin:$PATH"
```

niri, post-hooks, and systemd units may not inherit your interactive `PATH`; use
an absolute path in units or add the directory to the session profile.

Check the installation:

```sh
niri-session-restore --version
niri-session-restore status           # needs a running niri
niri-session-restore restore --dry-run
```

`save` is a separate deliberate step: it **overwrites** the state file, so run
it only when you want to capture the current layout.

## niri hotkeys

If `~/.config/niri/config.kdl` already has a `binds { ... }` block, add the two
entries **inside that block**. Do not create a second `binds`: `niri validate`
rejects it as a duplicate node.

```kdl
binds {
    // existing bindings...
    Mod+Shift+R { spawn-sh "niri-session-restore restore"; }
    Mod+Shift+S { spawn-sh "niri-session-restore save"; }
}
```

If there is no `binds` block yet, create it once; a complete block is in
`contrib/niri-bind.kdl`, and with an existing `binds` copy only the two entries.
Replace the shortcuts if taken, then run
`niri validate -c ~/.config/niri/config.kdl`.

## Usage

```sh
niri-session-restore save                     # snapshot (no argv/cwd by default)
niri-session-restore save --include-context   # also save full argv/cwd (may contain secrets)
niri-session-restore restore                  # restore; launches missing apps
niri-session-restore restore --dry-run        # print the plan only
niri-session-restore restore --no-spawn       # only move already open windows
niri-session-restore restore --timeout 30     # wait up to 30 s for spawned windows (default 20)
niri-session-restore status                   # niri version, windows/workspaces, snapshot age
python3 tools/check-layout.py "${XDG_STATE_HOME:-$HOME/.local/state}/niri-session-restore/session.json"
```

`restore` exits `0` on success and `1` on an error or partial restore (reasons go
to stderr). Post-hooks run only after a successful restore; explicit `--no-spawn`
skips count as success, and `--no-spawn` wins over `--allow-saved-commands`.

The snapshot is validated before any IPC call (`version=1`, workspace index >= 1,
sizes 1..100000, finite floating coordinates). State file:
`$XDG_STATE_HOME/niri-session-restore/session.json` (default
`~/.local/state/niri-session-restore/session.json`). Snapshot and `hooks.log` are
mode 0600; the application directory is 0700. Default snapshots contain `app_id`,
title, workspace, geometry, and monitor make/model/serial. Full argv and `cwd` are
stored only with `save --include-context`; arguments can contain tokens and paths
can contain personal directories. **Do not publish `session.json`.**

## Security and post-hooks

After a successful restore, optional hooks run **in the background** through `sh`
as your user, without a sandbox: `~/.config/niri-session-restore/post-restore.sh`
(executable) first, then each `--post-hook '<command>'` in order. They run on
every successful restore, so make them idempotent; pass only trusted commands and
keep the script writable only by you (`contrib/post-restore.sh.example`).

Hook output goes to `$XDG_STATE_HOME/niri-session-restore/hooks.log` (override:
`--hook-log`). Non-zero background exits are logged but do not change the
returned `restore` status; an unopenable log still runs the hook, loses output,
and warns. The log grows without rotation and may contain secrets. `--no-hooks`
disables both sources. Privileged actions belong in a systemd unit or a narrow
sudoers rule; avoid broad `NOPASSWD` rules.

## Upgrade and rollback

From the root of the new version, keep the previous binary:

```sh
BIN_DIR="${BIN_DIR:-$HOME/.local/bin}"
cargo build --release --locked &&
cp -p "$BIN_DIR/niri-session-restore" "$BIN_DIR/niri-session-restore.previous" &&
install -m755 target/release/niri-session-restore "$BIN_DIR/.niri-session-restore.new" &&
mv -f "$BIN_DIR/.niri-session-restore.new" "$BIN_DIR/niri-session-restore" &&
"$BIN_DIR/niri-session-restore" --version &&
cmp "$BIN_DIR/niri-session-restore" target/release/niri-session-restore
```

`cmp` exits successfully only when the installed binary matches the build from
this checkout. Use `git rev-parse --short HEAD` to identify the source commit;
`--version` reports the package version and may stay the same across `main`
commits.

To roll back:

```sh
BIN_DIR="${BIN_DIR:-$HOME/.local/bin}"
install -m755 "$BIN_DIR/niri-session-restore.previous" "$BIN_DIR/.niri-session-restore.rollback" &&
mv -f "$BIN_DIR/.niri-session-restore.rollback" "$BIN_DIR/niri-session-restore"
```

The snapshot and configuration live outside the binary and survive an upgrade.
Check `status` and `restore --dry-run` before a normal restore. Snapshot format is
`version=1`; there is no migration, and future formats are not guaranteed.
Upgrading does not change permissions of existing state files: on older installs,
check that the state directory is mode 0700 and owned regular `session.json` and
`hooks.log` files are mode 0600 before using them.

## Uninstall and cleanup

Remove the binary (the example uses `BIN_DIR`; check manually if you installed
elsewhere):

```sh
rm -f "${BIN_DIR:-$HOME/.local/bin}/niri-session-restore"
rm -f "${BIN_DIR:-$HOME/.local/bin}/niri-session-restore.previous"
```

Remove optional integrations you added:

```sh
systemctl --user disable --now niri-session-restore-save.timer 2>/dev/null || true
rm -f "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/niri-session-restore-save.timer"
rm -f "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/niri-session-restore-save.service"
systemctl --user daemon-reload

# only if you created this dedicated file:
rm -f "${XDG_CONFIG_HOME:-$HOME/.config}/noctalia/99-session-restore.toml"
```

Remove the two `binds` entries from niri manually; do not delete the whole config.

### Remove private state (optional, irreversible)

**This permanently deletes snapshots, logs, and hook configuration.** Back up
`session.json` first if needed. Custom `--file`/`--hook-log` paths are not covered
and must be deleted manually.

```sh
rm -rf "${XDG_STATE_HOME:-$HOME/.local/state}/niri-session-restore"
rm -rf "${XDG_CONFIG_HOME:-$HOME/.config}/niri-session-restore"
```

## Optional integrations

- **Noctalia v5**: save on logout via `noctalia/99-session-restore.toml`
  (`logging_out`, `rebooting`, `shutting_down`); see `contrib/noctalia-hooks.toml`.
- **Periodic autosave**: a systemd user timer for `niri-session-restore save`:

  ```ini
  # ~/.config/systemd/user/niri-session-restore-save.timer
  [Unit]
  Description=Periodic niri layout save

  [Timer]
  OnBootSec=2min
  OnUnitActiveSec=5min

  [Install]
  WantedBy=timers.target
  ```

  ```ini
  # ~/.config/systemd/user/niri-session-restore-save.service
  [Service]
  Type=oneshot
  ExecStart=%h/.local/bin/niri-session-restore save
  ```

  ```sh
  systemctl --user enable --now niri-session-restore-save.timer
  ```

- **Layout check**: `tools/check-layout.py` exits `0` (match), `1` (differences),
  or `2` (snapshot or niri IPC unavailable).

Make sure the integration's `PATH` can find `niri-session-restore`.

## Development and verification

The reproducible two-output test is documented in
[`tests/isolated-niri.md`](tests/isolated-niri.md). Before publishing, run
`sh tools/check-release.sh`: it checks known private-data patterns, whitespace,
Rust/Python tests, and a release build with locked dependencies. Pattern scanning
misses binary files and unusual personal data, so also review Git history for
secrets.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for build/test checks and
[SECURITY.md](SECURITY.md) for vulnerability reporting.

## License

MIT. See [LICENSE](LICENSE).
