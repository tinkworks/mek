#!/usr/bin/env bash
# Builds the `mek` that both images take, for deploy.yml: on GitHub's runner, whose CPUs have no allowance that runs
# out as the Fly builder's do (docs/hosting.md, "How long a deploy takes").
#
#   scripts/ci/build-mek.sh OUT    writes the binary to OUT
#
# It runs in the image of ci/Dockerfile's `build` stage, with fly.toml's build arguments, so the binary is the one that
# stage builds. In a container because the same job holds the deploy token later: a dependency's build script gets the
# source read-only and an empty directory, nothing else of the runner. The binary comes out as the container's output, so no
# path that the build chose is followed here.
set -euo pipefail
cd "$(dirname "$0")/../.."
out=${1:?usage: build-mek.sh OUT}

image=$(sed -n 's/^FROM \(rust:[^ ]*\) AS build$/\1/p' ci/Dockerfile)
version=${image#rust:}
version=${version%%-*}
args=$(python3 -I -c 'import tomllib; a = tomllib.load(open("fly.toml", "rb"))["build"]["args"]; print(a["PROFILE"], a["FEATURES"])')
read -r profile features <<<"$args"
[[ -n "$version" && -n "$profile" && -n "$features" ]] || { echo "build-mek.sh: no image or build arguments" >&2; exit 1; }

mkdir -p "$(dirname "$out")"
work=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/build-mek.XXXXXX")
trap 'rm -rf "$work" "$out.part"' EXIT
# RUSTUP_TOOLCHAIN: the image's own, or rustup would fetch rust-toolchain.toml's lint components.
docker run --rm --user "$(id -u):$(id -g)" --cap-drop ALL --security-opt no-new-privileges \
  --volume "$PWD:/src:ro" --volume "$work:/work" --workdir /src \
  --env HOME=/work --env CARGO_HOME=/work/cargo --env CARGO_TARGET_DIR=/work/target --env RUSTUP_TOOLCHAIN="$version" \
  --env PROFILE="$profile" --env FEATURES="$features" \
  "$image" sh -ec 'cargo build --locked --profile "$PROFILE" -p mek --features "$FEATURES" >&2; cat "/work/target/$PROFILE/mek"' >"$out.part"
chmod 0755 "$out.part"
mv "$out.part" "$out"
