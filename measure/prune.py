"""Keeps in a target directory only what cargo built of crates from a registry or git. Usage: prune.py TARGET < metadata
Knows cargo's layout up to 1.100 (.fingerprint, build, deps) and since 1.101 (build/<package>/<hash>)."""
import json, os, re, shutil, sys
target = sys.argv[1]
meta = json.load(sys.stdin)
local = [p for p in meta["packages"] if p["source"] is None]
packages = {p["name"] for p in local}
crates = {t["name"].replace("-", "_") for p in local for t in p["targets"]}
unit = re.compile(r"^(.*)-[0-9a-f]{16}$")
def name(f):
    m = unit.match(f.split(".")[0])
    return m and m.group(1)
def gone(p):
    shutil.rmtree(p) if os.path.isdir(p) and not os.path.islink(p) else os.unlink(p)
kept = removed = 0
for root, dirs, files in os.walk(target):
    if "build" not in dirs: continue
    old = ".fingerprint" in dirs
    for d in os.listdir(root):
        p = os.path.join(root, d)
        if d not in ((".fingerprint", "build", "deps") if old else ("build",)):
            gone(p); continue
        for f in os.listdir(p):
            n = name(f) if old else f
            if d == "deps":
                bad = n is None or n in crates or n.removeprefix("lib") in crates
            else:
                bad = n is None or n in packages
            if bad: gone(os.path.join(p, f)); removed += 1
            else: kept += 1
    dirs[:] = []
print(f"prune kept {kept} entries and removed {removed}; the repository's own packages: {sorted(packages)}")
assert removed and kept
