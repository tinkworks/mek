#!/usr/bin/env bash
# Times a job of erk with nothing compiled, and with its dependencies compiled before.
set -euo pipefail
kind=$1 here=$(cd "$(dirname "$0")" && pwd)
nproc; free -g | head -2; zstd --version
sudo mkdir -p /work /opt/t && sudo chown "$USER" /work /opt/t
get() { # url sha file
  curl -fsSL -o "/tmp/$3" "$1" && echo "$2  /tmp/$3" | sha256sum -c - && tar xzf "/tmp/$3" -C /opt/t; }
get https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.152/cargo-nextest-0.9.152-x86_64-unknown-linux-gnu.tar.gz d039b43c3e0958441b6ad0a39c8884d018b3d2e8fb9928f209074b1100b5e17a n.tgz
get https://github.com/taiki-e/cargo-llvm-cov/releases/download/v0.9.2/cargo-llvm-cov-x86_64-unknown-linux-gnu.tar.gz 1e0ed5c64f11e9217f7b9d7c776b3125eab26f27d49313919c909881a2fc7cff l.tgz
rustup toolchain install 1.101.0 --profile minimal --component clippy,rustfmt,llvm-tools-preview >/dev/null 2>&1
repo=erk now=0fa01174a9720ee1c9acff07eb4e0c0cf9fbf53b olds="64e0b23 54320c8 d76800a" sub=.
if [ "$kind" = desktop ]; then
  repo=spectra now=origin/main olds="" sub=desktop
  grep -v '^#' "$here/../ci/machine/packages.txt" | xargs sudo apt-get install -y --no-install-recommends >/tmp/apt.log 2>&1 || { sudo apt-get update >/dev/null; grep -v '^#' "$here/../ci/machine/packages.txt" | xargs sudo apt-get install -y --no-install-recommends >/tmp/apt.log 2>&1; }
fi
git clone -q "https://github.com/tinkworks/$repo" /tmp/erk
run() { # a job's environment
  env -i HOME=/work/home CARGO_HOME=/work/home/.cargo RUSTUP_HOME="$HOME/.rustup" PATH="/opt/t:$HOME/.cargo/bin:/usr/bin:/bin" CARGO_TERM_COLOR=never "$@"; }
source_at() { # commit: a new home with its crates, a new source, no target
  rm -rf /work/src /work/home; mkdir -p /work/src /work/home
  git -C /tmp/erk archive "$1" | tar x -C /work/src
  # The same toolchain at each commit: another one shares nothing.
  git -C /tmp/erk show "$now:rust-toolchain.toml" > /work/src/rust-toolchain.toml
  cd "/work/src/$sub"; run cargo fetch --locked -q; }
job() {
  case $kind in
  clippy) run cargo clippy --locked --offline --workspace --all-targets --profile ci -- -D warnings && run cargo clippy --locked --offline --workspace --all-targets --all-features --profile ci -- -D warnings ;;
  test) run cargo nextest run --locked --offline --workspace --cargo-profile ci -E 'none()' --no-tests pass ;;
  desktop) run cargo nextest run --locked --offline --workspace --cargo-profile ci -E 'none()' --no-tests pass ;;
  coverage) run cargo llvm-cov nextest --locked --offline --no-report --workspace -E 'none()' --no-tests pass ;;
  esac; }
ms() { date +%s%3N; }
timed() { # label
  local t; t=$(ms); if ! job >/tmp/log 2>&1; then tail -40 /tmp/log; echo "FAILED $1"; return; fi
  echo "RESULT $kind $1: $(($(ms) - t)) ms, built $(grep -cE '^ +(Compiling|Checking) ' /tmp/log || true) ($(grep -E '^ +(Compiling|Checking) ' /tmp/log | grep -vc '(/work/src' || true) from elsewhere)"
  grep -E '^ +(Compiling|Checking) ' /tmp/log | grep -v '(/work/src' | awk '{print $2}' | sort | uniq | head -40 | xargs echo "  from elsewhere:" || true; }
save() { # file
  run cargo metadata --locked --offline --format-version 1 --all-features > /tmp/meta.json
  du -sm target | cut -f1 | sed 's/^/target MB: /'
  local t; t=$(ms); python3 "$here/prune.py" target < /tmp/meta.json; echo "prune: $(($(ms) - t)) ms; $(du -sm target | cut -f1) MB, $(find target -type f | wc -l) files left"
  t=$(ms); tar --format=pax -cf - target | zstd -3 -T0 -q -c > "$1"; echo "pack: $(($(ms) - t)) ms, $(stat -c %s "$1") bytes"; }
restore() { local t; t=$(ms); zstd -d -q -c "$1" | tar -xf -; echo "RESULT $kind unpack: $(($(ms) - t)) ms"; }
source_at $now; timed "cold, first"; save /tmp/now.zst
n=0
for old in $olds; do
  n=$((n + 1)); source_at "$old"; timed "cold at $old"; save "/tmp/old$n.zst"
done
for _ in 1 2 3; do
  source_at $now; timed "cold"
  source_at $now; restore /tmp/now.zst; timed "restored"
  for n in $(seq "$n"); do source_at $now; restore "/tmp/old$n.zst"; timed "restored, $n lockfile changes of the list older"; done
done
# What cargo must see by itself: another flag, another feature, a changed toolchain.
source_at $now; restore /tmp/now.zst
run() { env -i HOME=/work/home CARGO_HOME=/work/home/.cargo RUSTUP_HOME="$HOME/.rustup" PATH="/opt/t:$HOME/.cargo/bin:/usr/bin:/bin" CARGO_TERM_COLOR=never RUSTFLAGS="-C debug-assertions=off" "$@"; }
timed "restored, other RUSTFLAGS"
