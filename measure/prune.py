"""Keeps in a target directory only what cargo built of crates from a registry or git. Usage: prune.py TARGET < metadata"""
import json, os, re, shutil, sys
target = sys.argv[1]
meta = json.load(sys.stdin)
local = [p for p in meta["packages"] if p["source"] is None]
packages = {p["name"] for p in local}
crates = {t["name"].replace("-", "_") for p in local for t in p["targets"]}
unit = re.compile(r"^(.*)-[0-9a-f]{16}$")
def name(f):
    stem = f.split(".")[0]
    m = unit.match(stem)
    return m and m.group(1)
def gone(p):
    shutil.rmtree(p) if os.path.isdir(p) and not os.path.islink(p) else os.unlink(p)
for root, dirs, files in os.walk(target):
    if ".fingerprint" not in dirs: continue
    for d in os.listdir(root):
        p = os.path.join(root, d)
        if d not in (".fingerprint", "build", "deps"):
            gone(p); continue
        for f in os.listdir(p):
            n = name(f)
            if d == "deps":
                n2 = n[3:] if n and n.startswith("lib") else n
                bad = n is None or n in crates or n2 in crates
            else:
                bad = n is None or n in packages
            if bad: gone(os.path.join(p, f))
    dirs[:] = []
