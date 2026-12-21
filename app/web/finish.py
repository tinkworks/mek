#!/usr/bin/env python3
"""Finishes the app's web build for a fast first load (app/README.md, "First load").

    finish.py OUT --first-light LIGHT.html --first-dark DARK.html

OUT is the folder `web-build.sh mek-app --split --dual-gpu` wrote. LIGHT and DARK are the app's
first frame as static HTML, from `mek-app --html` (a debug build) with `web/first-frame.html` as
the template. This script:

- writes OUT/index.html from `web/index.html`: both first frames, and the addresses the page
  preloads (main's wasm of the variant the loader will pick, its chunk loader, manifest, `shared`
  and the opened surface's chunk), read from the build's own `loader.js` and manifests;
- writes a Brotli (quality 11) and a gzip (level 9) copy beside every wasm, script, manifest and
  font, which `mek serve` sends to a browser that takes that encoding (crates/mek-server/src/app.rs).

It fails, writing nothing it would leave half done, when the build isn't what it expects.
"""

import argparse
import gzip
import hashlib
import json
import os
import re
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import brotli

HERE = Path(__file__).resolve().parent
# The address `/app/` opens, and the surface it shows (`parse_route` in src/lib.rs).
HOME = "/app"
HOME_CHUNK = "inbox"
# Where src/first_frame.rs keeps the view a browser left, for the next visit's first frame.
KEY = "mek.first-frame"
COMPRESSED = (".wasm", ".js", ".json", ".ttf")


def fail(message):
    sys.exit(f"finish.py: {message}")


def versions(out):
    """`loader.js`'s BUILD_VERSIONS: the `?v=` hash of each file it loads."""
    text = (out / "loader.js").read_text()
    found = re.search(r"^const BUILD_VERSIONS = (\{.*\});$", text, re.M)
    if not found:
        fail("loader.js has no BUILD_VERSIONS: was the build made with --split --dual-gpu?")
    return json.loads(found.group(1))


def variant(out, v, stem, manifest_name):
    manifest = json.loads((out / manifest_name).read_text())
    chunks = {c["name"]: f"./{c['file']}" for c in manifest["chunks"]}
    if HOME_CHUNK not in chunks:
        fail(f"{manifest_name} has no {HOME_CHUNK} chunk")
    return {
        "js": f"./{stem}.js?v={v['js']}",
        "wasm": f"./{stem}_bg.wasm?v={v['wasm']}",
        "manifest": f"./{manifest_name}?v={v['manifest']}",
        "shared": f"./{manifest['shared']['file']}",
        "chunks": chunks,
    }


def page(out, light, dark):
    v = versions(out)
    build = {
        "key": KEY,
        "home": HOME,
        "homeChunk": HOME_CHUNK,
        "chunkLoader": f"./chunk-loader.js?v={v['chunkLoader']}",
        "webgpu": variant(out, v["webgpu"], "app", "split-manifest.json"),
        "webgl": variant(out, v["webgl"], "app-webgl", "split-manifest-webgl.json"),
    }
    # As web-build.sh stamps it: the first 16 hex digits of the file's SHA-256.
    loader_v = hashlib.sha256((out / "loader.js").read_bytes()).hexdigest()[:16]
    text = (HERE / "index.html").read_text()
    for frame, name in ((light, "light"), (dark, "dark")):
        if "data-rune-static" not in frame or "</template>" in frame or "<script" in frame:
            fail(f"the {name} first frame isn't a static export")
    filled = (
        text.replace("<!-- mek:loader -->", loader_v)
        .replace("<!-- mek:build -->", json.dumps(build, separators=(",", ":")))
        .replace("<!-- mek:first-light -->", light.strip())
        .replace("<!-- mek:first-dark -->", dark.strip())
    )
    if "<!-- mek:" in filled:
        fail("web/index.html has a mark this script doesn't fill")
    return filled


def compress_one(path):
    raw = path.read_bytes()
    br = brotli.compress(raw, quality=11)
    gz = gzip.compress(raw, compresslevel=9, mtime=0)
    path.with_name(path.name + ".br").write_bytes(br)
    path.with_name(path.name + ".gz").write_bytes(gz)
    return path, len(raw), len(gz), len(br)


def compress(out):
    files = [p for p in out.rglob("*") if p.is_file() and p.suffix in COMPRESSED]
    # Brotli 11 of the two `main` wasms is most of this script's time: biggest first, one thread per
    # core (the compressors release the GIL), so the largest files overlap instead of waiting in a queue.
    files.sort(key=lambda p: (-p.stat().st_size, p.name))
    total = {"raw": 0, "br": 0, "gzip": 0}
    with ThreadPoolExecutor(max_workers=os.cpu_count() or 1) as pool:
        done = list(pool.map(compress_one, files))
    for path, raw, gz, br in sorted(done, key=lambda d: d[0]):
        if path.suffix == ".wasm" and path.name.startswith("app_bg"):
            print(f"{path.name}: {raw:,} B raw, {gz:,} gzip -9, {br:,} Brotli 11")
        total["raw"] += raw
        total["br"] += br
        total["gzip"] += gz
    return total


def main():
    args = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    args.add_argument("out", type=Path)
    args.add_argument("--first-light", type=Path, required=True)
    args.add_argument("--first-dark", type=Path, required=True)
    a = args.parse_args()
    html = page(a.out, a.first_light.read_text(), a.first_dark.read_text())
    total = compress(a.out)
    (a.out / "index.html").write_text(html)
    print(f"index.html: {len(html.encode()):,} B; compressed copies of {total['raw']:,} B: {total['gzip']:,} gzip, {total['br']:,} Brotli")


if __name__ == "__main__":
    main()
