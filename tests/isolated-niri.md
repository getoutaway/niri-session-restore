# Isolated niri 26.04 test with two outputs

Stock niri 26.04 starts a nested compositor with one `winit` output.
To test two outputs, build only a **temporary test copy** of the same release.
Do not install it in place of the system niri and do not run it with `--session`.

1. Get the `v26.04` sources (`8ed0da4`) in `/tmp` and make the following single
   change in `src/main.rs`:

   ```diff
           display,
-          false,
+          true,
           true,
           cli.session,
       )
       .unwrap();
   +   state.backend.headless().add_renderer()?;
   +   state.backend.headless().add_output(&mut state.niri, 1, (1280, 720));
   +   state.backend.headless().add_output(&mut state.niri, 2, (1024, 768));
   ```

   Run `cargo build --locked` in the niri copy.

2. Create a private temporary directory with an empty `config.kdl` and a
   `runtime` directory with mode `0700`. Start the test binary with an empty
   environment, setting `PATH`, `HOME`, `USER`, `XDG_RUNTIME_DIR=<runtime>`,
   `XDG_CONFIG_HOME=<temp>`, `XDG_STATE_HOME=<temp>`, and
   `-c <temp>/config.kdl`. The environment must not contain
   `WAYLAND_DISPLAY`, `WAYLAND_SOCKET`, `DISPLAY`, or
   `DBUS_SESSION_BUS_ADDRESS`. The log will show a dedicated `NIRI_SOCKET` and
   the Wayland socket `wayland-1`. Use
   `NIRI_SOCKET=<path from the log> niri msg --json outputs` to verify that
   exactly `headless-1` and `headless-2` are available.

3. With `XDG_RUNTIME_DIR=<runtime>` and `WAYLAND_DISPLAY=wayland-1`, open two
   test Alacritty windows: `--class nsr-anchor -T NSR-Anchor -e sleep 180`
   and `--class nsr-target -T NSR-Late-Target -e sleep 180`. Use
   `niri msg --json windows` to find their IDs; move the target with
   `niri msg action move-window-to-monitor --id <target-id> headless-2`.
   The anchor must remain on `headless-1`.

4. Save `niri-session-restore save --file <temp>/session.json
   --include-context`. In the target entry, replace `cmdline` with
   `["/usr/bin/sh", "-c", "sleep 3; exec alacritty --class nsr-target -T NSR-Late-Target -e sleep 180"]`
   and `cwd` with `null`; keep the file private (`0600`). Close the target with
   `niri msg action close-window --id <target-id>` and focus the anchor with
   `niri msg action focus-window --id <anchor-id>`.

5. Run `niri-session-restore restore --file <temp>/session.json
   --allow-saved-commands --no-hooks --timeout 15 --verbose` with the same
   `XDG_RUNTIME_DIR`, `WAYLAND_DISPLAY`, and `NIRI_SOCKET`. Expect the `late
   window` after about 3 seconds and `layout verified: 2 window(s)`; the target
   must end up on `headless-2`. `python3 tools/check-layout.py <temp>/session.json`
   must print `OK` for both outputs and `0 workspace(s) differ`. A repeated
   `restore --file <temp>/session.json --no-spawn --no-hooks` must confirm
   2/2 windows without launching anything new.

After the test, stop **only the test** niri via its `NIRI_SOCKET` with
`niri msg action quit --skip-confirmation` and remove the temporary files.
The `niri msg` client may get EOF when the compositor exits successfully.

This test was run on 2026-12-09: the late window appeared on `headless-2`,
2/2 windows, 0 differences by the independent script. The test change affects
backend startup; stock niri with two physical outputs was verified separately.
