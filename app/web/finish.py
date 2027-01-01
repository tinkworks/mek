#!/usr/bin/env python3
"""Finishes the app's web build for a fast first load (app/README.md, "First load").

    finish.py OUT --first-light LIGHT.html --first-dark DARK.html

OUT is the folder `web-build.sh mek-app --split` wrote. LIGHT and DARK are the app's
first frame as static HTML, from `mek-app --html` (a debug build) with `web/first-frame.html` as
the template. This script:

- writes OUT/index.html from `web/index.html`: both first frames, and the addresses the page
  loads (main's JS and wasm, the chunk loader, the manifest, `shared` and the opened surface's
  chunk), from the build's own files;
- writes a Brotli (quality 11) and a gzip (level 9) copy beside every wasm, script, manifest and
  font, which `mek serve` sends to a browser that takes that encoding (crates/mek-server/src/app.rs).

It fails, writing nothing it would leave half done, when the build isn't what it expects.
"""

import argparse
import gzip
import hashlib
import json
import os
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import brotli

HERE = Path(__file__).resolve().parent
# The address `/app/` opens: the repositories (src/real.rs), which need no surface's chunk.
HOME = "/app"
# Where src/first_frame.rs keeps the view a browser left, for the next visit's first frame.
KEY = "mek.first-frame"
COMPRESSED = (".wasm", ".js", ".json", ".ttf")


def fail(message):
    sys.exit(f"finish.py: {message}")


def address(out, name):
    """The file's address, with its hash as web-build.sh stamps it: the first 16 hex digits of its SHA-256."""
    path = out / name
    if not path.is_file():
        fail(f"the build has no {name}: was it made with --split, and without --dual-gpu?")
    return f"./{name}?v={hashlib.sha256(path.read_bytes()).hexdigest()[:16]}"


def page(out, light, dark):
    if (out / "loader.js").exists():
        fail("the build has a loader.js: make it without --dual-gpu, in an empty folder")
    build = {
        "key": KEY,
        "home": HOME,
        "js": address(out, "app.js"),
        "wasm": address(out, "app_bg.wasm"),
        "chunkLoader": address(out, "chunk-loader.js"),
        "manifest": address(out, "split-manifest.json"),
    }
    manifest = json.loads((out / "split-manifest.json").read_text())
    build["shared"] = f"./{manifest['shared']['file']}"
    build["chunks"] = {c["name"]: f"./{c['file']}" for c in manifest["chunks"]}
    text = (HERE / "index.html").read_text()
    for frame, name in ((light, "light"), (dark, "dark")):
        if "data-rune-static" not in frame or "</template>" in frame or "<script" in frame:
            fail(f"the {name} first frame isn't a static export")
    filled = (
        text.replace("<!-- mek:js -->", build["js"])
        .replace("<!-- mek:chunk-loader -->", build["chunkLoader"])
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
    # Brotli 11 of `main`'s wasm is most of this script's time: biggest first, one thread per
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
