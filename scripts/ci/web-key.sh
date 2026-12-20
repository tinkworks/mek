#!/usr/bin/env bash
# The key of everything the web app is built from, for deploy.yml's MEK_APP_KEY: when the live machine
# has the same key, its /app is reused and ci/Dockerfile's `first` and `web` stages are skipped.
#
#   scripts/ci/web-key.sh        16 hex digits, from the commit checked out; on any failure nothing on
#                                stdout and exit 1 (deploy.yml then builds and never reuses)
#
# Both stages `COPY . .`, so the inputs are every tracked file of the commit except those named in
# scripts/ci/web-key.ignore (each with its reason), plus the two stages' own text in ci/Dockerfile, which
# holds the Rune and wasm-bindgen versions and the build's flags. A new file is an input until someone says
# it isn't. Two checks keep that list honest: no pattern may cover a crate the app compiles (found in the
# Cargo.toml files), and no `COPY` in those stages may name a source a pattern covers.
set -euo pipefail
cd "$(dirname "$0")/../.."

ignore=${WEB_KEY_IGNORE:-scripts/ci/web-key.ignore}
fail() { echo "web-key.sh: $*" >&2; exit 1; }

# The patterns, one per line; a line without a reason is an error.
patterns=$(awk -F' :: ' '/^#/ || !NF { next } NF < 2 || $2 == "" { print "web-key.sh: no reason: " $0 > "/dev/stderr"; bad = 1 } { print $1 } END { exit bad }' "$ignore")

# covered PATH: succeeds when a pattern leaves PATH out of the key.
covered() {
  awk -v p="$1" '$0 != "" { pat[++n] = $0 } END { for (i = 1; i <= n; i++) if (p ~ pat[i]) exit 0; exit 1 }' <<<"$patterns"
}

# The crates the app compiles, by the path dependencies in the Cargo.toml files.
crates=$(python3 -I - <<'PY'
import pathlib, tomllib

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

seen, todo = set(), ["app"]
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
                path = root.get(name, {}).get("path") if isinstance(root.get(name), dict) else None
                if path:
                    todo.append(normal(path))
            elif path:
                todo.append(normal(f"{here}/{path}"))
print("\n".join(sorted(seen)))
PY
)
while IFS= read -r dir; do
  for file in "$dir/Cargo.toml" "$dir/src/lib.rs"; do
    ! covered "$file" || fail "$ignore leaves out $file, but the app compiles $dir"
  done
done <<<"$crates"

# The two stages' text.
stages=$(awk '/^FROM .* AS first$/ { on = 1 } /^FROM scratch AS app$/ { on = 0 } on' ci/Dockerfile)
[[ -n "$stages" ]] || fail "ci/Dockerfile has no first stage"

# Every COPY from the build context in those stages must be a source the key covers.
while read -r _ args; do
  case " $args " in *" --from="*) continue ;; esac
  # Words split on blanks; a backslash before a blank (`a\ b`) keeps it in the word.
  read -r -a words <<<"$args"
  srcs=()
  word=""
  for w in "${words[@]}"; do
    if [[ "$w" == *\\ ]]; then
      word+="${w%\\} "
      continue
    fi
    srcs+=("$word$w")
    word=""
  done
  for ((i = 0; i < ${#srcs[@]} - 1; i++)); do
    src=${srcs[i]}
    case "$src" in
      --*) continue ;;
      . | ./) continue ;;
    esac
    src=${src#./}
    if covered "$src" || covered "${src%/}/"; then
      fail "ci/Dockerfile copies $src into the web build, but $ignore leaves it out of the key"
    fi
  done
done < <(grep -E '^COPY ' <<<"$stages" || true)

tree=$(git ls-tree -r HEAD)
inputs=$(awk -F'\t' 'NR == FNR { if ($0 != "") pat[++n] = $0; next } { for (i = 1; i <= n; i++) if ($2 ~ pat[i]) next; print }' <(printf '%s\n' "$patterns") - <<<"$tree")
[[ -n "$inputs" ]] || fail "no input files"

key=$(printf '%s\n%s\n' "$inputs" "$stages" | sha256sum | cut -c1-16)
echo "$key"
