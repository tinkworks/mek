#!/usr/bin/env bash
# repo-rules.sh against a fake `curl`: a failed download fails, a wrong SHA-256 fails,
# the binary is downloaded once, its exit code is passed on, and the base is the commit before HEAD.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

mkdir -p "$tmp/bin" "$tmp/repo/scripts/ci" "$tmp/repo/ci"
cp "$here/repo-rules.sh" "$here/tools.sh" "$tmp/repo/scripts/ci/"
# The fake tool prints its arguments and exits with $FAKE_RC; the fake curl copies it to `-o`.
printf '#!/bin/sh\necho "ran $*"\nexit "${FAKE_RC:-0}"\n' >"$tmp/repo-rules"
chmod +x "$tmp/repo-rules"
tar -czf "$tmp/archive.tar.gz" -C "$tmp" repo-rules
cat >"$tmp/bin/curl" <<'EOF'
#!/usr/bin/env bash
echo x >>"$FAKE/downloads"
[[ ! -e "$FAKE/offline" ]] || exit 6
while [[ "$1" != -o ]]; do shift; done
cp "$FAKE/archive.tar.gz" "$2"
EOF
chmod +x "$tmp/bin/curl"
export FAKE=$tmp PATH="$tmp/bin:$PATH"

cd "$tmp/repo"
sums() {
  local t
  for t in x86_64-unknown-linux-musl aarch64-unknown-linux-musl aarch64-apple-darwin; do
    echo "$1  repo-rules-$t-v1.2.3.tar.gz"
  done >ci/tools.sha256
}
echo "repo-rules 1.2.3" >ci/tools.txt
sums "$(sha256sum "$tmp/archive.tar.gz" | cut -d' ' -f1)"
git init -q
commit() { git -c user.name=t -c user.email=t@example.invalid -c commit.gpgsign=false commit -q --allow-empty -m "$1"; }
commit first
check() { scripts/ci/repo-rules.sh "$@" 2>&1; }

touch "$tmp/offline"
if out=$(check); then fail "a failed download passed: $out"; fi
grep -q '^::error title=repo-rules' <<<"$out" || fail "a failed download gave no error: $out"
if grep -q '^ran ' <<<"$out"; then fail "ran without a download: $out"; fi
rm "$tmp/offline" "$tmp/downloads"

[[ "$(check)" == "ran check --base HEAD" ]] || fail "the first commit isn't compared with itself"
commit second
[[ "$(check)" == "ran check --base HEAD^1" ]] || fail "the default base isn't HEAD^1"
[[ "$(check origin/main)" == "ran check --base origin/main" ]] || fail "the base argument is ignored"
[[ "$(wc -l <"$tmp/downloads")" -eq 1 ]] || fail "downloaded more than once"
for want in 1 2; do
  rc=0; FAKE_RC=$want check >/dev/null || rc=$?
  [[ $rc -eq $want ]] || fail "exit code $want came back as $rc"
done

sums 0000
if out=$(check); then fail "a wrong SHA-256 passed"; fi
grep -q 'expected 0000' <<<"$out" || fail "unexpected failure: $out"
: >ci/tools.sha256
if out=$(check); then fail "a missing SHA-256 passed"; fi
grep -q 'no SHA-256' <<<"$out" || fail "unexpected failure: $out"
echo "repo-rules.test.sh: ok"
