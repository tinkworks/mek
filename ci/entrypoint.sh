#!/bin/sh
# mek's container entrypoint (ci/Dockerfile): give MEK_GIT_DIR to the unprivileged user,
# then run `mek serve` as that user. Without MEK_GIT_DIR it only drops to that user.
set -eu
uid=65532
if [ -n "${MEK_GIT_DIR:-}" ]; then
  mkdir -p "$MEK_GIT_DIR"
  chown "$uid:$uid" "$MEK_GIT_DIR"
fi
exec setpriv --reuid="$uid" --regid="$uid" --clear-groups /mek serve "$@"
