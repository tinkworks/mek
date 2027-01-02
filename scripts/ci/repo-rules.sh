#!/usr/bin/env bash
# Checks repo-rules.toml with the pinned repo-rules binary (version in ci/tools.txt, SHA-256 in
# ci/tools.sha256), downloaded once into target/tools/. Compiles nothing.
#
#   scripts/ci/repo-rules.sh [base]     base: the commit a ratchet compares with (default: HEAD^1)
#
# The default suits CI (fetch-depth: 2): a pull request's merge commit against main, or a push
# against the commit before it. Locally, pass `origin/main`.
#
# A download that fails after its retries fails the job: no rule was checked, so it must not pass.
# Rerun it. A wrong SHA-256, a broken rule and a rule that can't be checked fail too.
set -euo pipefail
cd "$(dirname "$0")/../.."

case "$(uname -s) $(uname -m)" in
  "Linux x86_64") target=x86_64-unknown-linux-musl ;;
  "Linux aarch64") target=aarch64-unknown-linux-musl ;;
  "Darwin arm64") target=aarch64-apple-darwin ;;
  *) echo "repo-rules: no prebuilt binary for $(uname -sm)" >&2; exit 2 ;;
esac

version=$(scripts/ci/tools.sh version repo-rules)
archive="repo-rules-$target-v$version.tar.gz"
want=$(awk -v n="$archive" '$2 == n { print $1 }' ci/tools.sha256)
[[ -n "$want" ]] || { echo "repo-rules: no SHA-256 for $archive in ci/tools.sha256" >&2; exit 1; }

# The SHA-256 is in the name, so a bump or a corrected hash never reuses an older binary.
bin="target/tools/repo-rules-$want"
if [[ ! -x "$bin" ]]; then
  mkdir -p target/tools
  tmp=$(mktemp -d target/tools/repo-rules.XXXXXX)
  trap 'rm -rf "$tmp"' EXIT
  if ! curl --proto '=https' --tlsv1.2 -fsSL --retry 3 --retry-max-time 60 --connect-timeout 5 --max-time 20 -o "$tmp/$archive" \
    "https://github.com/tinkworks/repo-rules/releases/download/v$version/$archive"; then
    echo "::error title=repo-rules didn't run::could not download $archive, so no rule was checked: rerun this job"
    exit 1
  fi
  got=$(sha256sum "$tmp/$archive" | cut -d' ' -f1)
  [[ "$got" == "$want" ]] || { echo "$archive: SHA-256 $got, expected $want" >&2; exit 1; }
  tar -xzf "$tmp/$archive" -C "$tmp" repo-rules
  mv "$tmp/repo-rules" "$bin"
fi

base=${1:-HEAD^1}
# A repository's first commit has nothing before it: compare it with itself. A shallow clone still
# lists the parent it didn't fetch, so there `HEAD^1` stays and fails.
head=$(git cat-file -p HEAD)
if [[ $# -eq 0 && "${head%%$'\n\n'*}" != *$'\nparent '* ]]; then base=HEAD; fi
"$bin" check --base "$base"
