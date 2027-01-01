#!/usr/bin/env bash
# verdict.sh against a fake `curl` and a fake ci-verdict: which commits each event plans from, the
# results `result` hands on (tla, lean, migrations and loom as their jobs), and that its exit status is ci-verdict's. No
# network. ci-verdict.toml's rules are tested by mek-classify, which reads the same file.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

mkdir -p "$tmp/repo/scripts/ci" "$tmp/repo/ci" "$tmp/bin"
cp "$here/verdict.sh" "$here/pinned-binary.sh" "$here/tools.sh" "$tmp/repo/scripts/ci/"
# Says what it was asked; for `result`, the jobs it was given, and red when FAKE_RED is set.
cat >"$tmp/ci-verdict" <<'EOF'
#!/usr/bin/env bash
echo "ran $*"
if [[ "$1" == result ]]; then
  jq -c 'to_entries | map({(.key): .value.result}) | add' "$5"
  [[ -z "${FAKE_RED:-}" ]] || exit 1
fi
EOF
chmod +x "$tmp/ci-verdict"
tar -czf "$tmp/archive.tar.gz" -C "$tmp" ci-verdict
cat >"$tmp/bin/curl" <<'EOF'
#!/usr/bin/env bash
while [[ $# -gt 0 ]]; do [[ "$1" != -o ]] || { cp "$ARCHIVE" "$2"; exit 0; }; shift; done
EOF
chmod +x "$tmp/bin/curl"
export PATH="$tmp/bin:$PATH" ARCHIVE="$tmp/archive.tar.gz"

cd "$tmp/repo"
echo "ci-verdict 1.2.3" >ci/tools.txt
hash=$(if command -v sha256sum >/dev/null; then sha256sum "$tmp/archive.tar.gz"; else shasum -a 256 "$tmp/archive.tar.gz"; fi)
for t in x86_64-unknown-linux-musl aarch64-unknown-linux-musl aarch64-apple-darwin; do
  echo "${hash%% *}  ci-verdict-$t-v1.2.3.tar.gz"
done >ci/tools.sha256

out=$(EVENT=pull_request scripts/ci/verdict.sh plan --check rust --check loom) || fail "plan: $out"
[[ "$out" == "ran plan --base HEAD^1 --check rust --check loom" ]] || fail "a pull request plans from its merge commit: $out"
for event in push workflow_dispatch ""; do
  out=$(EVENT=$event scripts/ci/verdict.sh plan --check tla) || fail "plan: $out"
  [[ "$out" == "ran plan --all --check tla" ]] || fail "${event:-no event} runs everything: $out"
done

needs='{"rust":{"result":"success","outputs":{}},"lint":{"result":"success","outputs":{}},"policy":{"result":"failure","outputs":{}}}'
summary="$tmp/summary.md"
out=$(EVENT=push NEEDS=$needs GITHUB_STEP_SUMMARY=$summary scripts/ci/verdict.sh result) || fail "result: $out"
grep -q '^ran result --plan .* --needs ' <<<"$out" || fail "result wasn't asked: $out"
grep -qx '{"rust":"success","policy":"failure","tla":"failure","lean":"failure","migrations":"failure","loom":"success"}' <<<"$out" ||
  fail "tla, lean and migrations end as policy, loom as rust: $out"
for lint in '{"result":"failure"}' '{"result":"cancelled"}' '{"result":"skipped"}' null; do
  out=$(EVENT=push NEEDS=$(jq -c --argjson lint "$lint" '.lint = $lint' <<<"$needs") scripts/ci/verdict.sh result) || fail "result: $out"
  ! grep -q '"rust":"success"' <<<"$out" || fail "the check rust passes only if lint did: $lint: $out"
done
red_rust=$(jq -c '.rust.result = "failure"' <<<"$needs")
out=$(EVENT=push NEEDS=$red_rust scripts/ci/verdict.sh result) || fail "result: $out"
grep -q '"rust":"failure"' <<<"$out" || fail "a green lint hides no red tests: $out"
grep -q '^ran result' "$summary" || fail "the summary has no verdict"
! out=$(EVENT=push NEEDS=$needs FAKE_RED=1 scripts/ci/verdict.sh result) || fail "red must fail: $out"
! out=$(scripts/ci/verdict.sh 2>&1) || fail "no command must fail: $out"

echo "verdict.test.sh: ok"
