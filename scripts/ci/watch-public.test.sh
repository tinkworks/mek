#!/usr/bin/env bash
# Tests of watch-public.sh against a curl that is a script: no network.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -r "$tmp"' EXIT

# Fails while $tmp/down exists, and counts the requests.
cat > "$tmp/curl" <<'STUB'
#!/usr/bin/env bash
echo x >> "$FAKE/asked"
if [[ -e "$FAKE/down" ]]; then
  echo "curl: (7) down" >&2
  exit 7
fi
STUB
chmod +x "$tmp/curl"
# The command under watch: returns once two more requests were made, so at least one saw its state.
cat > "$tmp/deploy" <<'STUB'
#!/usr/bin/env bash
before=$(wc -l < "$FAKE/asked")
if [[ $1 == outage ]]; then : > "$FAKE/down"; fi
if [[ $1 == repair ]]; then rm "$FAKE/down"; fi
for _ in $(seq 600); do
  (($(wc -l < "$FAKE/asked") >= before + 2)) && break
  [[ $1 == repair ]] && break
  sleep 0.1
done
exit "${2:-0}"
STUB
chmod +x "$tmp/deploy"

run() {
  : > "$tmp/asked"
  status=0
  out=$(FAKE="$tmp" PATH="$tmp:$PATH" WATCH_TAIL=0 GITHUB_STEP_SUMMARY='' \
    "$here/watch-public.sh" https://example.invalid/healthz "$tmp/deploy" "$@" 2>&1) || status=$?
}

expect() {
  if [[ $status != "$1" || $out != *"$2"* ]]; then
    echo "FAIL: $3: exit $status, not $1; output: $out" >&2
    exit 1
  fi
}

run fine
expect 0 ": 0 of " "a deploy with no failed request passes"
run fine 3
expect 3 ": 0 of " "a failed deploy keeps its exit status"
run outage
expect 1 "curl: (7) down" "a failed request fails the run"
run repair
expect 0 "did not answer before" "an address that was down is not judged"
echo "watch-public.test.sh: ok"
