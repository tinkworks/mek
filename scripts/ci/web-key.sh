#!/usr/bin/env bash
# The key of everything the web app is built from, for deploy.yml's MEK_APP_KEY: when the live machine
# has the same key, its /app is reused and ci/Dockerfile's `first` and `web` stages are skipped.
#
#   scripts/ci/web-key.sh        16 hex digits, from the commit checked out; on any failure nothing on
#                                stdout and exit 1 (deploy.yml then builds and never reuses)
#
# Both stages `COPY . .`, so the inputs are every tracked file of the commit except those named in
# scripts/ci/web-key.ignore (each with its reason), plus what the app's crates can take from the root
# Cargo.toml (all of it but the profiles, which Cargo reads from app/Cargo.toml, and the dependencies that
# none of those crates inherits), plus the Dockerfile's text up to the end of the `app`
# stage less the `build` stage, which holds the Rune and wasm-bindgen versions and the build's flags. A new
# file is an input until someone says it isn't. Checks keep that honest: no pattern may cover a family of
# files in a crate the app compiles (found in the Cargo.toml files), no `COPY` in those stages may name a
# source a pattern covers, and those stages may not use `ADD`, a bind mount or a copy from another image,
# whose inputs the key can't see.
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

# First the part of the root Cargo.toml that the app's crates can read, as one line of JSON; then the crates the app
# compiles, by the path dependencies in the Cargo.toml files.
found=$(python3 -I - <<'PY'
import json, pathlib, tomllib

def load(path):
    return tomllib.loads(pathlib.Path(path).read_text())

manifest_of_root = load("Cargo.toml")
root = manifest_of_root.get("workspace", {}).get("dependencies", {})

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
manifest_of_root.pop("profile", None)
if root:
    manifest_of_root["workspace"]["dependencies"] = {name: dep for name, dep in root.items() if name in inherited}
print(json.dumps(manifest_of_root, sort_keys=True))
print("\n".join(sorted(seen)))
PY
)
manifest=${found%%$'\n'*}
crates=${found#*$'\n'}
while IFS= read -r dir; do
  for file in "$dir/Cargo.toml" "$dir/src/lib.rs"; do
    ! covered "$file" || fail "$ignore leaves out $file, but the app compiles $dir"
  done
done <<<"$crates"

# The Dockerfile's text from its first line to the end of the `app` stage, without the `build` stage (the
# server's) and without comment lines other than the parser directive: the global ARGs, `# syntax=`, the
# `first`, `web` and `app` stages.
stages=$(awk '
  /^FROM / { skip = ($0 ~ / AS build$/); if ($0 ~ / AS served$/) exit }
  skip { next }
  /^#/ && !/^# *syntax=/ { next }
  { print }' ci/Dockerfile)
grep -q -E '^FROM .* AS first$' <<<"$stages" || fail "ci/Dockerfile has no first stage"
grep -q -E '^FROM .* AS web$' <<<"$stages" || fail "ci/Dockerfile has no web stage"
grep -q -E '^FROM scratch AS app$' <<<"$stages" || fail "ci/Dockerfile has no app stage"

# Instructions that read the build context or another image in ways the key can't see.
! grep -q -E '^ADD ' <<<"$stages" || fail "ci/Dockerfile: ADD in the first, web or app stage; use COPY, which the key checks"
awk '/--mount=/ && !/--mount=[^ ]*type=(cache|tmpfs)/ { bad = 1 } END { exit bad }' <<<"$stages" \
  || fail "ci/Dockerfile: a --mount that isn't type=cache or type=tmpfs (a bind reads the context unseen)"
awk '/^COPY .*--from=/ && !/--from=(first|web)( |$)/ { bad = 1 } END { exit bad }' <<<"$stages" \
  || fail "ci/Dockerfile: a COPY --from of something but the first and web stages"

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
names=$(awk -F'\t' '{ print $2 }' <<<"$tree")
# A pattern that leaves out something in a crate the app compiles may name one file only: a directory or a
# family of files (`^app/web/`) is how a source slips out of the key.
while IFS= read -r pat; do
  [[ -n "$pat" ]] || continue
  all=$(PAT=$pat awk '$0 ~ ENVIRON["PAT"]' <<<"$names")
  [[ "$(wc -l <<<"$all")" -le 1 ]] && continue
  while IFS= read -r dir; do
    awk -v d="$dir/" 'index($0, d) == 1 { found = 1 } END { exit found }' <<<"$all" \
      || fail "$ignore: $pat covers several files, some in $dir, which the app compiles; name single files there"
  done <<<"$crates"
done <<<"$patterns"

inputs=$(awk -F'\t' 'NR == FNR { if ($0 != "") pat[++n] = $0; next } { for (i = 1; i <= n; i++) if ($2 ~ pat[i]) next; print }' <(printf '%s\n' "$patterns") - <<<"$tree")
[[ -n "$inputs" ]] || fail "no input files"

key=$(printf '%s\n%s\n%s\n' "$inputs" "$manifest" "$stages" | sha256sum | cut -c1-16)
echo "$key"
