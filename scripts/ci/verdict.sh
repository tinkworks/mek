#!/usr/bin/env bash
# CI's plan and verdict, from ci-verdict.toml, with the pinned ci-verdict (scripts/ci/pinned-binary.sh).
#
#   scripts/ci/verdict.sh plan [--check NAME]...   # one line of JSON, or NAME=true|false per --check
#   scripts/ci/verdict.sh result                   # Markdown; exit 1 unless each planned check passed
#
# A pull request's checkout is the merge commit (fetch-depth: 2), so its change is HEAD^1..HEAD. Any
# other event runs every check. A job decides its own steps with `plan --check` as its first step (not
# in a separate job: `needs:` would put a whole job in front of the tests, the critical path).
#
# Env: EVENT (github.event_name); for `result`, NEEDS (toJSON(needs)), and GITHUB_STEP_SUMMARY when
# set. The jobs are `rust`, `lint` and `policy`. The checks `tla`, `lean` and `migrations` are steps of
# `policy`, and `loom` of `rust`, so they ended as their job did. `lint` is the other half of the check `rust`,
# which passed only if both did.
set -euo pipefail
cd "$(dirname "$0")/../.."

bin=$(scripts/ci/pinned-binary.sh tinkworks/ci-verdict)

plan() {
  if [[ "${EVENT:-}" == pull_request ]]; then
    "$bin" plan --base HEAD^1 "$@"
  else
    "$bin" plan --all "$@"
  fi
}

case "${1:-}" in
  plan)
    shift
    plan "$@"
    ;;
  result)
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    plan >"$tmp/plan.json"
    jq '. + {tla: .policy, lean: .policy, migrations: .policy, loom: .rust}
      | if .rust.result == "success" then .rust = .lint else . end | del(.lint)' <<<"$NEEDS" >"$tmp/needs.json"
    # Into the run's summary too, when there is one.
    "$bin" result --plan "$tmp/plan.json" --needs "$tmp/needs.json" | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"
    ;;
  *)
    echo "usage: scripts/ci/verdict.sh (plan [--check NAME]... | result)" >&2
    exit 2
    ;;
esac
