#!/usr/bin/env bash
# One-time setup of a Mac as a mek runner (docs/runners.md): per slot, a hidden user with no login
# shell, its directory under /var/mek, its own rustup and cargo-nextest in the cache `mek job` puts
# first on PATH, and a sudoers line that lets you start `mek job` as it and nothing else.
# It also takes away the pf rule earlier versions loaded at every boot, which froze the Mac's network.
# Run it as yourself; sudo asks for your password. Running it again changes nothing that is set.
# Usage: scripts/mac-runner-setup.sh [SLOTS]   (default 1)
set -euo pipefail

slots=${1:-1}
mek=/usr/local/bin/mek
# The version ci/tools.txt pins.
nextest=0.9.152

[[ $(uname -s) == Darwin ]] || {
  echo "a Mac runner is set up on macOS" >&2
  exit 1
}
# The install hint names rust-toolchain.toml's channel: bump it with that file.
[[ -x $mek ]] || {
  echo "install mek at $mek first:" >&2
  echo "  rustup toolchain install 1.100.1 --profile minimal && cargo +1.100.1 install --locked --git https://github.com/tinkworks/mek mek && sudo install -m 755 ~/.cargo/bin/mek $mek" >&2
  echo "  (cargo install builds with your default toolchain, not the one mek pins in rust-toolchain.toml)" >&2
  exit 1
}

# Earlier versions cut jobs off with a pf rule on their group (`block ... group _meknonet`). For such a rule
# macOS looks up every outgoing packet's socket while the sender holds that socket's lock, which can
# deadlock with incoming packets: all networking then hangs until a forced restart. Never a `user` or
# `group` rule here again (docs/runners.md, "No network").
anchor=/etc/pf.anchors/mek
daemon=/Library/LaunchDaemons/dev.mek.pf.plist
if [[ -e $anchor || -e $daemon ]]; then
  sudo /sbin/pfctl -a com.apple/mek -F rules 2>/dev/null
  sudo launchctl bootout system/dev.mek.pf 2>/dev/null || true
  sudo rm -f "$anchor" "$daemon"
  echo "removed the pf rule of an earlier setup"
fi

# The job users may not enter the folder you run this from: what runs as them starts in /.
cd /

# The job users have a group of their own.
group=_mekjob
dscl . -read "/Groups/$group" >/dev/null 2>&1 || sudo dseditgroup -o create "$group"
gid=$(dscl . -read "/Groups/$group" PrimaryGroupID | awk '{print $2}')

users=()
for n in $(seq 1 "$slots"); do
  user="_mekjob$n"
  dir="/var/mek/$n"
  if ! id "$user" >/dev/null 2>&1; then
    # A random password nobody keeps: the account is only ever reached through sudo.
    sudo sysadminctl -addUser "$user" -fullName "mek job $n" -shell /usr/bin/false -home "$dir" -password "$(openssl rand -hex 24)"
    sudo dscl . create "/Users/$user" IsHidden 1
  fi
  # Also for a user an earlier setup made.
  sudo dscl . create "/Users/$user" PrimaryGroupID "$gid"
  if [[ " $(id -Gn "$user") " == *" staff "* ]]; then
    echo "$user is still in the group staff: remove it from that group and run this again" >&2
    exit 1
  fi
  sudo mkdir -p "$dir/cache"
  sudo chown -R "$user:$group" "$dir"
  sudo chmod 700 "$dir"
  # rustup with no toolchain (a job's `rustup show` installs what the repository pins, once per slot),
  # and cargo-nextest, as the slot's user.
  sudo -u "$user" env HOME="$dir" CARGO_HOME="$dir/cache/cargo" RUSTUP_HOME="$dir/cache/rustup" NEXTEST="$nextest" sh -c '
    set -e
    [ -x "$CARGO_HOME/bin/rustup" ] || curl -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal --default-toolchain none
    [ -x "$CARGO_HOME/bin/cargo-nextest" ] || curl -LsSf "https://get.nexte.st/$NEXTEST/mac" | tar zxf - -C "$CARGO_HOME/bin"
  '
  users+=("$user")
done

allowed=$(
  IFS=,
  echo "${users[*]}"
)
{
  echo "$(id -un) ALL=($allowed) NOPASSWD:SETENV: $mek job *"
} | sudo tee /etc/sudoers.d/mek-runner >/dev/null
sudo chmod 440 /etc/sudoers.d/mek-runner
sudo visudo -cf /etc/sudoers.d/mek-runner
echo "ready: $slots slot(s) under /var/mek"
echo "a Mac can't cut a job's network: \`mek runner run\` takes no jobs here without --host-network" >&2
