#!/usr/bin/env python3
"""Compare the live niri layout with a saved session snapshot: per workspace, the ordered
list of (app_id, window size, position). Exit status: 0 = identical, 1 = differences."""
import json, subprocess, sys

def live():
    wins = json.loads(subprocess.check_output(["niri", "msg", "--json", "windows"]))
    wss  = json.loads(subprocess.check_output(["niri", "msg", "--json", "workspaces"]))
    ws = {w["id"]: (w["idx"], w["output"]) for w in wss}
    out = {}
    for w in wins:
        key = ws.get(w["workspace_id"])
        if not key: continue
        pl = w["layout"]
        pos = pl.get("pos_in_scrolling_layout") or [0,0]
        entry = (w["app_id"], tuple(pl["window_size"]), tuple(pos), w["is_floating"])
        out.setdefault(key, []).append(entry)
    return {k: sorted(v, key=lambda e: (e[2][0], e[2][1])) for k, v in out.items()}

def saved(path):
    d = json.load(open(path))
    out = {}
    for w in d["windows"]:
        ref = w["workspace"]
        key = (ref["Index"]["idx"], ref["Index"]["output"]) if "Index" in ref else (ref["Name"]["name"], ref["Name"]["output"])
        pl = w["placement"]
        if "Tiled" in pl:
            p = pl["Tiled"]; entry = (w["app_id"], (p["width"], p["height"]), (p["col"], p["tile"]), False)
        else:
            p = pl["Floating"]; entry = (w["app_id"], (p["width"], p["height"]), (0,0), True)
        out.setdefault(key, []).append(entry)
    return {k: sorted(v, key=lambda e: (e[2][0], e[2][1])) for k, v in out.items()}

snap = saved(sys.argv[1])
cur = live()
bad = 0
for key in sorted(set(snap) | set(cur), key=lambda k: (k[1] or "", k[0])):
    a, b = snap.get(key, []), cur.get(key, [])
    mark = "OK " if a == b else "DIFF"
    if a != b: bad += 1
    print(f"{mark} {key[1]} idx{key[0]}")
    if a != b:
        print("   saved:", a)
        print("   live :", b)
print(f"\n{bad} workspace(s) differ")
