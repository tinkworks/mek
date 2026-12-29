#!/usr/bin/env bash
# Runs a command (the deploy) while asking a public address again and again, and fails if any request
# failed: the check that a deploy takes nothing down. Usage: watch-public.sh URL COMMAND [ARG...]
#
# Each request opens a new connection. Watching goes on for WATCH_TAIL seconds (20) after the command,
# while Fly destroys the old machine. An address that didn't answer before the command is not judged:
# a deploy that repairs an outage must not fail for it.
set -uo pipefail

url=${1:?usage: watch-public.sh URL COMMAND [ARG...]}
shift

ask() { curl --fail --silent --show-error --max-time 10 --output /dev/null "$url"; }

if ! ask; then
  echo "::warning::$url did not answer before the command: not watching it"
  "$@"
  exit
fi

dir=$(mktemp -d)
watch() {
  while [[ ! -e "$dir/stop" ]]; do
    if error=$(ask 2>&1); then
      echo ok >> "$dir/results"
    else
      echo "$(date -u +%H:%M:%S) $error" >> "$dir/failed"
      echo failed >> "$dir/results"
    fi
    sleep 0.5
  done
}
: > "$dir/results"
: > "$dir/failed"
watch &
watcher=$!

"$@"
status=$?

sleep "${WATCH_TAIL:-20}"
: > "$dir/stop"
wait "$watcher"

asked=$(($(wc -l < "$dir/results")))
failed=$(($(wc -l < "$dir/failed")))
summary="$url: $failed of $asked requests failed during the deploy"
echo "$summary"
cat "$dir/failed"
if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
  echo "$summary" >> "$GITHUB_STEP_SUMMARY"
fi
rm -r "$dir"

if ((status != 0)); then
  exit "$status"
fi
((failed == 0))
