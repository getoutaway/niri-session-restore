#!/usr/bin/env python3
"""Tests for tools/check-layout.py using a fake `niri` CLI (no live session)."""
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

TOOL = Path(__file__).resolve().parents[1] / "tools" / "check-layout.py"

FAKE_NIRI = """#!/usr/bin/env python3
import json, os, sys
if os.environ.get("FAKE_NIRI_FAIL"):
    sys.stderr.write("fake niri IPC failure\\n")
    sys.exit(1)
args = sys.argv[1:]
if args == ["msg", "--json", "windows"]:
    print(json.dumps(json.load(open(os.environ["FAKE_WINDOWS"]))))
elif args == ["msg", "--json", "workspaces"]:
    print(json.dumps(json.load(open(os.environ["FAKE_WORKSPACES"]))))
else:
    sys.exit(2)
"""


def workspace(name, idx=1, output="eDP-1"):
    return {
        "id": 1,
        "idx": idx,
        "name": name,
        "output": output,
        "is_urgent": False,
        "is_active": True,
        "is_focused": True,
        "active_window_id": 7,
    }


def window(floating=False, size=(800, 600), pos=(1, 1), float_pos=(0.0, 0.0)):
    return {
        "id": 7,
        "title": "term",
        "app_id": "kitty",
        "pid": None,
        "workspace_id": 1,
        "is_focused": False,
        "is_floating": floating,
        "is_urgent": False,
        "layout": {
            "pos_in_scrolling_layout": None if floating else list(pos),
            "tile_size": [float(size[0]), float(size[1])],
            "window_size": list(size),
            "tile_pos_in_workspace_view": list(float_pos),
            "window_offset_in_tile": [0.0, 0.0],
        },
        "focus_timestamp": None,
    }


def named_workspace(name, output="eDP-1"):
    return {"Name": {"name": name, "output": output}}


def indexed_workspace(idx, output="eDP-1"):
    return {"Index": {"idx": idx, "output": output}}


def tiled(col=1, tile=1, width=800, height=600):
    return {"Tiled": {"col": col, "tile": tile, "width": width, "height": height}}


def floating(x, y, width=600, height=400):
    return {"Floating": {"x": x, "y": y, "width": width, "height": height}}


class CheckLayoutTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.bin = self.dir / "bin"
        self.bin.mkdir()
        fake = self.bin / "niri"
        fake.write_text(FAKE_NIRI)
        fake.chmod(0o755)
        self.snapshot = self.dir / "session.json"

    def tearDown(self):
        self.tmp.cleanup()

    def write_snapshot(self, workspace_ref, placement):
        self.snapshot.write_text(json.dumps({
            "version": 1,
            "created_at": 0,
            "outputs": [],
            "windows": [{
                "app_id": "kitty",
                "title": "term",
                "cmdline": [],
                "cwd": None,
                "workspace": workspace_ref,
                "placement": placement,
                "focused": True,
            }],
        }))

    def run_tool(self, windows, workspaces, fail=False):
        windows_path = self.dir / "windows.json"
        workspaces_path = self.dir / "workspaces.json"
        windows_path.write_text(json.dumps(windows))
        workspaces_path.write_text(json.dumps(workspaces))
        env = os.environ.copy()
        env["PATH"] = f"{self.bin}:{env['PATH']}"
        env["FAKE_WINDOWS"] = str(windows_path)
        env["FAKE_WORKSPACES"] = str(workspaces_path)
        if fail:
            env["FAKE_NIRI_FAIL"] = "1"
        return subprocess.run(
            [sys.executable, str(TOOL), str(self.snapshot)],
            capture_output=True,
            text=True,
            env=env,
        )

    def test_named_workspace_match_exits_zero(self):
        self.write_snapshot(named_workspace("web"), tiled())
        out = self.run_tool([window()], [workspace("web")])
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn("OK", out.stdout)

    def test_named_workspace_mismatch_is_difference(self):
        self.write_snapshot(named_workspace("web"), tiled())
        out = self.run_tool([window()], [workspace("other")])
        self.assertEqual(out.returncode, 1)
        self.assertIn("DIFF", out.stdout)

    def test_changed_size_exits_one(self):
        self.write_snapshot(named_workspace("web"), tiled())
        out = self.run_tool([window(size=(700, 600))], [workspace("web")])
        self.assertEqual(out.returncode, 1)
        self.assertIn("DIFF", out.stdout)

    def test_floating_position_match_exits_zero(self):
        self.write_snapshot(named_workspace("web"), floating(100, 200))
        out = self.run_tool(
            [window(floating=True, size=(600, 400), float_pos=(100.0, 200.0))],
            [workspace("web")],
        )
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn("OK", out.stdout)

    def test_floating_shift_exits_one(self):
        self.write_snapshot(named_workspace("web"), floating(100, 200))
        out = self.run_tool(
            [window(floating=True, size=(600, 400), float_pos=(105.0, 200.0))],
            [workspace("web")],
        )
        self.assertEqual(out.returncode, 1)
        self.assertIn("DIFF", out.stdout)

    def test_indexed_workspace_match_exits_zero(self):
        self.write_snapshot(indexed_workspace(2), tiled())
        out = self.run_tool([window()], [workspace(None, idx=2)])
        self.assertEqual(out.returncode, 0, out.stderr)

    def test_ipc_error_is_not_success(self):
        self.write_snapshot(named_workspace("web"), tiled())
        out = self.run_tool([window()], [workspace("web")], fail=True)
        self.assertEqual(out.returncode, 2)
        self.assertIn("error:", out.stderr)
        self.assertNotIn("0 workspace(s) differ", out.stdout)


if __name__ == "__main__":
    unittest.main()
