#!/usr/bin/env bash
# The key of everything the web app is built from, for deploy.yml's MEK_APP_KEY: when the live machine
# has the same key, its /app is reused and ci/Dockerfile's `first` and `web` stages are skipped.
#
#   scripts/ci/web-key.sh        16 hex digits, from the commit checked out
#
# The inputs are app/ (less its README, BUILD.bazel and unit tests), every crate it compiles by path (found in the Cargo.toml files, `workspace = true`
# dependencies resolved through the root one), the entries of the root Cargo.toml they inherit, and the two stages'
# own text in ci/Dockerfile, which holds the Rune and wasm-bindgen versions and the build's flags. The
# server's stage and the crates only the server uses are not inputs: a change there reuses the app.
set -euo pipefail
cd "$(dirname "$0")/../.."

# What sits in app/ but is no input of the wasm or the page: the README, Bazel's file, the unit tests
# (`#[cfg(test)] mod tests;`).
not_built=$'\tapp/(README\\.md|BUILD\\.bazel|src/tests\\.rs)$'

dirs=$(python3 -I - <<'PY'
import json, pathlib, tomllib

def load(path):
    return tomllib.loads(pathlib.Path(path).read_text())

root = load("Cargo.toml").get("workspace", {}).get("dependencies", {})

def normal(p):
    parts = []
    for part in pathlib.PurePosixPath(p).parts:
        if part == "..":
            parts.pop()
        elif part != ".":
            parts.append(part)
    return "/".join(parts)

seen, todo, inherited = set(), ["app"], set()
while todo:
    here = todo.pop()
    if here in seen:
        continue
    seen.add(here)
    manifest = load(f"{here}/Cargo.toml")
    tables = [manifest.get("dependencies", {}), manifest.get("build-dependencies", {})]
    tables += [t.get("dependencies", {}) for t in manifest.get("target", {}).values()]
    for table in tables:
        for name, dep in table.items():
            if not isinstance(dep, dict):
                continue
            path = dep.get("path")
            if dep.get("workspace"):
                inherited.add(name)
                path = root.get(name, {}).get("path") if isinstance(root.get(name), dict) else None
                if path:
                    todo.append(normal(path))
            elif path:
                todo.append(normal(f"{here}/{path}"))
print("\n".join(sorted(seen)))
# What the crates inherit from the root Cargo.toml: the entries they name, not its member list or the
# server's dependencies.
w = tomllib.loads(pathlib.Path("Cargo.toml").read_text())["workspace"]
print("inherit " + json.dumps({"package": w.get("package"), "lints": w.get("lints"), "dependencies": {n: root.get(n) for n in sorted(inherited)}}, sort_keys=True))
PY
)

{
  while IFS= read -r line; do
    case "$line" in
      "inherit "*) echo "$line" ;;
      *) echo "$line $(git ls-tree -r HEAD -- "$line" | grep -v -E "$not_built" | sha256sum)" ;;
    esac
  done <<<"$dirs"
  awk '/^FROM .* AS first$/ { on = 1 } /^FROM scratch AS app$/ { on = 0 } on' ci/Dockerfile
} | sha256sum | cut -c1-16
