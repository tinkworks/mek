#!/usr/bin/env bash
# Prints the path of the pinned `lean`, downloading its GitHub release once into target/tools/, or
# $PINNED_DIR. `leanchecker`, which `tlala prove` runs, is beside it. It is 0.7 GB to download and
# 3 GB on the disk. A new version needs its archives' SHA-256s here, which
# `gh api repos/leanprover/lean4/releases/tags/v<version>` has.
#
#   bin=$(scripts/ci/pinned-lean.sh)
#   PATH="$(dirname "$bin"):$PATH" scripts/verify.sh --require lean
set -euo pipefail
cd "$(dirname "$0")/../.."

version=4.37.1
case "$(uname -s) $(uname -m)" in
  "Linux x86_64") name=linux want=dd354d8f12414de3ca9c53290c70c38f4272bd6d6c9b659da24fd3438873bea1 ;;
  "Linux aarch64") name=linux_aarch64 want=58a922df91f3ffb084639f0cacc2cf370716c520a41d26c2a4da7e22fc31078f ;;
  "Darwin arm64") name=darwin_aarch64 want=0df6123af7fc756bd9f5688afebf700f1bf6412d997e581b27e341afb45c8a75 ;;
  *) echo "lean: no SHA-256 for $(uname -sm) in scripts/ci/pinned-lean.sh" >&2; exit 1 ;;
esac

sum() { if command -v sha256sum >/dev/null; then sha256sum "$@"; else shasum -a 256 "$@"; fi; }

tools=${PINNED_DIR:-target/tools}
mkdir -p "$tools"
tools=$(cd "$tools" && pwd)
# The SHA-256 is in the name, so another version never uses this one. The folder gets its name once it is whole.
home="$tools/lean-$want"
if [[ ! -x "$home/bin/lean" ]]; then
  tmp=$(mktemp -d "$tools/lean.XXXXXX")
  trap 'rm -rf "$tmp"' EXIT
  archive="lean-$version-$name.tar.zst"
  curl --proto '=https' --tlsv1.2 -fsSL --retry 3 --retry-all-errors --retry-max-time 240 --connect-timeout 5 --max-time 180 -o "$tmp/$archive" \
    "https://github.com/leanprover/lean4/releases/download/v$version/$archive" >&2
  got=$(sum "$tmp/$archive" | cut -d' ' -f1)
  [[ "$got" == "$want" ]] || { echo "$archive: SHA-256 $got, expected $want" >&2; exit 1; }
  mkdir "$tmp/home"
  # Without the static libraries, which only a compiled Lean program needs.
  tar -xf "$tmp/$archive" -C "$tmp/home" --strip-components=1 --exclude='*.a'
  # Another run may have been first: then its folder stays, and this one goes with the temporary one.
  [[ -x "$home/bin/lean" ]] || mv "$tmp/home" "$home"
  [[ -x "$home/bin/lean" ]] || { echo "$archive: no bin/lean in $home" >&2; exit 1; }
fi
echo "$home/bin/lean"
