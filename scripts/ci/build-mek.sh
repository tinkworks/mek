#!/usr/bin/env bash
# Builds the `mek` that both images take, for deploy.yml: on GitHub's runner, whose CPUs have no allowance that runs
# out as the Fly builder's do (docs/hosting.md, "How long a deploy takes").
#
#   scripts/ci/build-mek.sh OUT [DEPS]   writes the binary to OUT. With DEPS, a directory, it starts from the compiled
#                                        dependencies in DEPS/deps.tar.zst. Without that file, or when the build over
#                                        it fails, it builds from nothing and leaves DEPS/new.tar.zst for a later deploy
#   scripts/ci/build-mek.sh key          prints the name of the dependencies that this commit's build compiles
#
# It runs in the image of ci/Dockerfile's `build` stage, with fly.toml's build arguments, so the binary is the one that
# stage builds. In a container because the same job holds the deploy token later: a dependency's build script gets the
# source read-only and an empty directory, nothing else of the runner. The binary comes out as the container's output, so no
# path that the build chose is followed here; the dependencies go in and come out the same way.
#
# Whoever can write DEPS/deps.tar.zst chooses what is deployed: scripts/ci/mek-deps.sh says where it may come from.
set -euo pipefail
cd "$(dirname "$0")/../.."
out=${1:?usage: build-mek.sh OUT [DEPS] | key}
deps=${2:-}

image=$(sed -n 's/^FROM \(rust:[^ ]*\) AS build$/\1/p' ci/Dockerfile)
version=${image#rust:}
version=${version%%-*}
args=$(python3 -I -c 'import tomllib; a = tomllib.load(open("fly.toml", "rb"))["build"]["args"]; print(a["PROFILE"], a["FEATURES"])')
read -r profile features <<<"$args"
[[ -n "$version" && -n "$profile" && -n "$features" ]] || { echo "build-mek.sh: no image or build arguments" >&2; exit 1; }

# Every crate from outside with its checksum, and what they are compiled with. Not mek's own crates, which change with every
# merge. So only the build scripts of these same crates have ever run on what is found under this name: dependencies
# that are replaced or taken out leave nothing behind for a later build.
if [[ "$out" == key ]]; then
  IMAGE=$image PROFILE=$profile FEATURES=$features python3 -I - <<'PY'
import hashlib, json, os, platform, tomllib

def read(path):
    with open(path, "rb") as file:
        return tomllib.load(file)

root = read("Cargo.toml")
outside = [p for p in read("Cargo.lock")["package"] if "source" in p]
assert outside, "Cargo.lock names no crate from outside"
inputs = {
    "recipe": 1,
    "machine": platform.machine(),
    "build": [os.environ[name] for name in ("IMAGE", "PROFILE", "FEATURES")],
    "crates": [[p["name"], p["version"], p["source"], p.get("checksum")] for p in outside],
    "asked": {n: d for n, d in root["workspace"]["dependencies"].items() if not (isinstance(d, dict) and "path" in d)},
    "profiles": root.get("profile"),
    "patches": root.get("patch"),
    "cargo": read(".cargo/config.toml"),
}
print("mek-deps-" + hashlib.sha256(json.dumps(inputs, sort_keys=True).encode()).hexdigest()[:32])
PY
  exit
fi

mkdir -p "$(dirname "$out")"
[[ -z "$deps" ]] || rm -f "$deps/new.tar.zst"
work=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/build-mek.XXXXXX")
trap 'rm -rf "$work" "$out.part" ${deps:+"$deps/new.part"}' EXIT
# box COMMAND: runs it in the container. RUSTUP_TOOLCHAIN: the image's own, or rustup would fetch rust-toolchain.toml's
# lint components.
box() {
  docker run --rm --interactive --user "$(id -u):$(id -g)" --cap-drop ALL --security-opt no-new-privileges \
    --volume "$PWD:/src:ro" --volume "$work:/work" --workdir /src \
    --env HOME=/work --env CARGO_HOME=/work/cargo --env CARGO_TARGET_DIR=/work/target --env RUSTUP_TOOLCHAIN="$version" \
    --env PROFILE="$profile" --env FEATURES="$features" \
    "$image" sh -ec "$1"
}
build() {
  box 'cargo build --locked --profile "$PROFILE" -p mek --features "$FEATURES" >&2; cat "/work/target/$PROFILE/mek"' \
    </dev/null >"$out.part"
}

built=
if [[ -n "$deps" && -e "$deps/deps.tar.zst" ]]; then
  if zstd -dcq "$deps/deps.tar.zst" | box 'tar -C /work -x' && build; then
    built=true
  else
    echo "build-mek.sh: no build over the kept dependencies, so from nothing" >&2
    rm -rf "$work"
    mkdir "$work"
  fi
fi
[[ -n "$built" ]] || build
chmod 0755 "$out.part"
mv "$out.part" "$out"

# Without mek's own crates: cargo tells by the files' times whether those changed, so over kept ones that look newer than the
# checkout it would compile nothing and give an old mek. The binary is done, so nothing here may fail the build.
if [[ -n "$deps" && -z "$built" ]]; then
  if box 'cargo clean --locked --workspace --profile "$PROFILE" >&2; rm -rf "/work/target/$PROFILE/incremental"
      tar -C /work -c cargo target' </dev/null | zstd -q -T0 -3 >"$deps/new.part"; then
    mv "$deps/new.part" "$deps/new.tar.zst"
  else
    echo "build-mek.sh: the dependencies couldn't be kept" >&2
  fi
fi
