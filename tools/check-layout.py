#!/usr/bin/env python3
"""Compare the live niri layout with a saved session snapshot: per workspace, the ordered
list of (app_id, window size, position). Exit status: 0 = identical, 1 = differences,
2 = could not read the snapshot or niri IPC."""
import json, subprocess, sys


def workspace_key(workspace):
    if workspace.get("name"):
        return ("name", workspace["name"], workspace.get("output"))
    return ("idx", workspace["idx"], workspace.get("output"))


def position_key(entry):
    return (entry[2][0], entry[2][1])


def live():
    wins = json.loads(subprocess.check_output(["niri", "msg", "--json", "windows"]))
    wss = json.loads(subprocess.check_output(["niri", "msg", "--json", "workspaces"]))
    ws = {w["id"]: workspace_key(w) for w in wss}
    out = {}
    for w in wins:
        key = ws.get(w["workspace_id"])
        if key is None:
            continue
        pl = w["layout"]
        if w["is_floating"]:
            pos = pl.get("tile_pos_in_workspace_view") or (0.0, 0.0)
            pos = tuple(float(v) for v in pos)
        else:
            pos = tuple(pl.get("pos_in_scrolling_layout") or (0, 0))
        entry = (w["app_id"], tuple(pl["window_size"]), pos, bool(w["is_floating"]))
        out.setdefault(key, []).append(entry)
    return {k: sorted(v, key=position_key) for k, v in out.items()}


def saved(path):
    with open(path) as handle:
        data = json.load(handle)
    out = {}
    for w in data["windows"]:
        ref = w["workspace"]
        if "Name" in ref:
            key = ("name", ref["Name"]["name"], ref["Name"].get("output"))
        else:
            key = ("idx", ref["Index"]["idx"], ref["Index"].get("output"))
        pl = w["placement"]
        if "Tiled" in pl:
            p = pl["Tiled"]
            pos = (p["col"], p["tile"])
            floating = False
        else:
            p = pl["Floating"]
            pos = (float(p["x"]), float(p["y"]))
            floating = True
        entry = (w["app_id"], (p["width"], p["height"]), pos, floating)
        out.setdefault(key, []).append(entry)
    return {k: sorted(v, key=position_key) for k, v in out.items()}


def label(key):
    kind, value, output = key
    return f"{kind} {value} on {output}"


def main(argv):
    if len(argv) != 2:
        print("usage: check-layout.py SNAPSHOT", file=sys.stderr)
        return 2
    try:
        snap = saved(argv[1])
        cur = live()
    except (
        OSError,
        subprocess.CalledProcessError,
        json.JSONDecodeError,
        KeyError,
        TypeError,
        ValueError,
    ) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    bad = 0
    for key in sorted(set(snap) | set(cur), key=lambda k: (k[2] or "", k[0], str(k[1]))):
        a, b = snap.get(key, []), cur.get(key, [])
        mark = "OK " if a == b else "DIFF"
        if a != b:
            bad += 1
        print(f"{mark} {label(key)}")
        if a != b:
            print("   saved:", a)
            print("   live :", b)
    print(f"\n{bad} workspace(s) differ")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
