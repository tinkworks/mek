#!/usr/bin/env bash
# Set up a fresh Linux machine (a cloud agent's VM, a container, a devcontainer) to build and
# test this repo with CI's exact tool versions, then warm the cargo caches. Safe to re-run: a
# step whose tool is already at the pinned version does nothing. A step that fails warns and the
# rest still run, so one unreachable host doesn't leave the machine with nothing; the summary at
# the end names what failed.
#
#   scripts/cloud-env-setup.sh [--plan] [--strict] [--no-warm]
#
#   --plan     print the tools and versions it would install, change nothing
#   --strict   exit 1 if any step failed (default: warn and exit 0, so a setup hook still boots)
#   --no-warm  skip `cargo fetch`, `cargo check --all-targets` and `cargo nextest run --no-run`
#
# On a small VM (scripts/ci/ci-setup.sh host --prefix MEK_: MEK_LOW_DISK=1, or under 20 GB free or 8 GB of RAM) it
# switches on low-disk mode: it exports MEK_LOW_DISK=1 from ~/.profile and ~/.bashrc, writes the
# mode's settings to $CARGO_HOME/config.toml so every later cargo command builds without
# incremental output or debuginfo, and prunes target/ before warming the caches.
#
# Versions: the toolchain from rust-toolchain.toml, every other tool from ci/tools.txt (the file
# CI reads), and the SHA-256 of each downloaded tarball from ci/tools.sha256. Binaries go in
# $CARGO_HOME/bin (rustup puts it on PATH).
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

plan=false strict=false warm=true
for a in "$@"; do
  case "$a" in
    --plan) plan=true ;;
    --strict) strict=true ;;
    --no-warm) warm=false ;;
    *) sed -n '8,13s/^# \{0,1\}//p' "$0" >&2; exit 2 ;;
  esac
done

export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export PATH="$CARGO_HOME/bin:$HOME/.local/bin:$PATH"
bin="$CARGO_HOME/bin"
version() { scripts/ci/tools.sh version "$1"; }
toolchain=$(sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml)
# Every tool in ci/tools.txt that `cargo binstall` installs (a crate name, not "-"), but binstall
# itself, which comes first from its own tarball.
mapfile -t crates < <(awk '!/^#/ && NF >= 2 && $3 != "-" && $1 != "cargo-binstall" { print $1 }' ci/tools.txt)

if $plan; then
  echo "rust $toolchain"
  for t in cargo-binstall "${crates[@]}" shellcheck actionlint; do echo "$t $(version "$t")"; done
  scripts/ci/ci-setup.sh host --prefix MEK_ status | head -1
  exit 0
fi

# The downloads below are Linux builds; `arm64` alone would also match a Mac.
[[ "$(uname -s)" == Linux ]] || { echo "cloud-env-setup: Linux only; on macOS use \`make tools\`" >&2; exit 1; }
case "$(uname -m)" in
  x86_64) arch=x86_64 ;;
  aarch64 | arm64) arch=aarch64 ;;
  *) echo "cloud-env-setup: no pinned downloads for $(uname -m)" >&2; exit 1 ;;
esac

failed=()
warn() {
  echo "cloud-env-setup: WARNING: $1 failed; continuing" >&2
  failed+=("$1")
}

# Download $1 to $2, failing unless its SHA-256 is the one ci/tools.sha256 lists under the name $3.
fetch() {
  local url=$1 out=$2 name=$3 want got
  want=$(awk -v n="$name" '$2 == n { print $1 }' ci/tools.sha256)
  [[ -n "$want" ]] || { echo "no SHA-256 for $name in ci/tools.sha256" >&2; return 1; }
  curl --proto '=https' --tlsv1.2 -fsSL --retry 3 -o "$out" "$url" || return 1
  got=$(sha256sum "$out" | cut -d' ' -f1)
  [[ "$got" == "$want" ]] || { echo "$name: SHA-256 $got, expected $want" >&2; return 1; }
}

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

as_root() { if [[ $(id -u) == 0 ]]; then "$@"; else sudo "$@"; fi; }

system_packages() {
  # A C compiler for ring, git and curl for everything else, xz and unzip for the tarballs, Go for `mek tool go-test`'s tests.
  local want=(build-essential pkg-config git curl ca-certificates xz-utils unzip golang-go)
  local missing=() p
  for p in "${want[@]}"; do
    grep -q 'install ok installed' <<<"$(dpkg-query -W -f='${Status}' "$p" 2>/dev/null)" || missing+=("$p")
  done
  [[ ${#missing[@]} -eq 0 ]] && { echo "all present"; return 0; }
  command -v apt-get >/dev/null || { echo "not Debian/Ubuntu: install ${missing[*]} yourself" >&2; return 1; }
  as_root env DEBIAN_FRONTEND=noninteractive apt-get update -q &&
    as_root env DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends "${missing[@]}"
}

rust() {
  if ! command -v rustup >/dev/null; then
    # rustup adds $CARGO_HOME/bin to PATH in the shell profiles, so a later session finds the tools.
    curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs |
      sh -s -- -y --default-toolchain none --profile minimal || return 1
  fi
  # rust-toolchain.toml names the channel and the components; llvm-tools is for `make coverage`.
  rustup toolchain install "$toolchain" --profile minimal \
    --component clippy --component rustfmt --component llvm-tools-preview &&
    rustc --version
}

binstall() {
  local v
  v=$(version cargo-binstall)
  mkdir -p "$bin"
  if [[ "$(cargo-binstall -V 2>/dev/null)" != "$v" ]]; then
    local name="cargo-binstall-$v-$arch-unknown-linux-musl.tgz"
    fetch "https://github.com/cargo-bins/cargo-binstall/releases/download/v$v/cargo-binstall-$arch-unknown-linux-musl.tgz" \
      "$tmp/$name" "$name" &&
      tar -xzf "$tmp/$name" -C "$bin" cargo-binstall || return 1
  fi
  cargo-binstall -V
}

cargo_tools() {
  # shellcheck disable=SC2046 # one argument per tool@version
  cargo binstall -y --locked --disable-telemetry --log-level warn $(scripts/ci/tools.sh binstall "${crates[@]}")
}

shellcheck_bin() {
  local v
  v=$(version shellcheck)
  [[ "$(shellcheck -V 2>/dev/null | sed -n 's/^version: //p')" == "$v" ]] && { echo "shellcheck $v"; return 0; }
  local name="shellcheck-v$v.linux.$arch.tar.xz"
  fetch "https://github.com/koalaman/shellcheck/releases/download/v$v/$name" "$tmp/$name" "$name" &&
    tar -xJf "$tmp/$name" -C "$tmp" &&
    install -m 755 "$tmp/shellcheck-v$v/shellcheck" "$bin/shellcheck" &&
    shellcheck -V | sed -n 's/^version: /shellcheck /p'
}

low_disk() {
  scripts/ci/ci-setup.sh host --prefix MEK_ status || return 1
  scripts/ci/ci-setup.sh host --prefix MEK_ enabled || return 0
  # For the warm-up below, then for every later shell and cargo command.
  local lowdisk f config="$CARGO_HOME/config.toml"
  lowdisk=$(scripts/ci/ci-setup.sh host --prefix MEK_ env) || return 1
  eval "$lowdisk"
  for f in "$HOME/.profile" "$HOME/.bashrc"; do
    grep -qx 'export MEK_LOW_DISK=1' "$f" 2>/dev/null || echo 'export MEK_LOW_DISK=1' >>"$f" || return 1
  done
  local marker="# Written by scripts/cloud-env-setup.sh: low-disk mode (scripts/ci/ci-setup.sh host --prefix MEK_)."
  if [[ ! -e $config || $(head -1 "$config") == "$marker" ]]; then
    { echo "$marker"; scripts/ci/ci-setup.sh host --prefix MEK_ cargo-config; } >"$config" || return 1
    echo "low-disk settings in $config"
  else
    # Not ours: don't merge into someone's config. MEK_LOW_DISK=1 still applies to scripts/check.sh.
    echo "$config exists; add these to it yourself:" >&2
    scripts/ci/ci-setup.sh host --prefix MEK_ cargo-config >&2
  fi
  scripts/ci/ci-setup.sh host --prefix MEK_ prune
}

warm() {
  scripts/ci/ci-setup.sh host --prefix MEK_ preflight || return 1
  # What an agent runs first: `cargo c` (check) and `cargo t` (nextest), both on the dev profile.
  cargo fetch --locked &&
    cargo check --workspace --all-targets --locked &&
    cargo nextest run --workspace --locked --features mek/postgres --no-run
}

echo "== system packages"; system_packages || warn "system packages"
echo "== rust $toolchain"; rust || warn "rust $toolchain"
echo "== cargo-binstall"; binstall || warn cargo-binstall
echo "== cargo tools"; cargo_tools || warn "cargo tools"
echo "== shellcheck"; shellcheck_bin || warn shellcheck
echo "== actionlint"; scripts/ci/actionlint.sh "$bin" || warn actionlint
echo "== low-disk mode"; low_disk || warn "low-disk mode"
if $warm; then echo "== warm caches"; warm || warn "warm caches"; fi
echo
if [[ ${#failed[@]} -eq 0 ]]; then
  echo "cloud-env-setup: done. A shell started before this needs $CARGO_HOME/bin and ~/.local/bin on PATH."
  exit 0
fi
echo "cloud-env-setup: failed: ${failed[*]} (re-run to retry; it skips what's already in place)" >&2
$strict && exit 1
exit 0
