#!/usr/bin/env bash
# mek-deps.sh against a fake gh: it takes the dependencies only from a run of deploy.yml that `workflow_run` started on this
# repository's main, never from another run's artifact of the same name. And build-mek.sh's name for them moves with each
# crate from outside, and not with mek's own.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

mkdir "$tmp/bin"
cat >"$tmp/bin/gh" <<'G'
#!/usr/bin/env bash
set -euo pipefail
case "$1 $2" in
  "api "*artifacts*) jq -r "$4" "$FAKE/artifacts.json" ;;
  "api "*/runs/*) jq -r "$4" "$FAKE/run-${2##*/}.json" ;;
  "run download") echo "from $3" >"${!#}/new.tar.zst" ;;
  *) exit 9 ;;
esac
G
chmod +x "$tmp/bin/gh"
export PATH="$tmp/bin:$PATH" FAKE="$tmp" GITHUB_REPOSITORY=o/r

# artifact RUN CREATED [HEAD_REPOSITORY] [BRANCH] [EXPIRED]
artifact() {
  jq -n --argjson run "$1" --arg at "$2" --argjson head "${3:-1}" --arg branch "${4:-main}" --argjson expired "${5:-false}" \
    '{created_at: $at, expired: $expired, workflow_run: {id: $run, repository_id: 1, head_repository_id: $head, head_branch: $branch}}'
}
# run ID PATH EVENT [BRANCH] [REPOSITORY]
run() {
  jq -n --arg path "$2" --arg event "$3" --arg branch "${4:-main}" --arg repo "${5:-o/r}" \
    '{path: $path, event: $event, head_branch: $branch, head_repository: {full_name: $repo}}' >"$tmp/run-$1.json"
}
# expect WANT WHAT ARTIFACT...: WANT is the run it takes, or `none`
expect() {
  local want=$1 what=$2 got=none
  shift 2
  printf '%s\n' "$@" | jq -s '{artifacts: .}' >"$tmp/artifacts.json"
  rm -rf "$tmp/out"
  if "$here/mek-deps.sh" fetch mek-deps-x "$tmp/out" 2>/dev/null; then
    got=$(<"$tmp/out/deps.tar.zst")
    got=${got#from }
  fi
  [[ "$got" == "$want" ]] || fail "$what: took $got, not $want"
}

deploy=.github/workflows/deploy.yml
run 1 $deploy workflow_run
run 2 $deploy workflow_run
run 3 .github/workflows/ci.yml push
run 4 $deploy pull_request
run 5 $deploy push
run 6 $deploy workflow_run main fork/r
run 7 $deploy workflow_run other
expect none "nothing kept"
expect 2 "the newest deploy" "$(artifact 1 2027-01-01)" "$(artifact 2 2027-01-02)"
expect 1 "an expired one" "$(artifact 1 2027-01-01)" "$(artifact 2 2027-01-02 1 main true)"
expect 1 "another workflow's is newer" "$(artifact 1 2027-01-01)" "$(artifact 3 2027-01-02)"
expect none "a push to main by CI" "$(artifact 3 2027-01-02)"
expect none "deploy.yml as a pull request changed it" "$(artifact 4 2027-01-02)"
expect none "deploy.yml as a branch changed it" "$(artifact 5 2027-01-02)"
expect none "a fork's main" "$(artifact 1 2027-01-02 2)"
expect none "a run of a fork" "$(artifact 6 2027-01-02)"
expect none "another branch" "$(artifact 1 2027-01-02 1 other)" "$(artifact 7 2027-01-02)"

mkdir -p "$tmp/r/scripts/ci" "$tmp/r/ci" "$tmp/r/.cargo"
cp "$here/build-mek.sh" "$tmp/r/scripts/ci/"
cd "$tmp/r"
echo 'FROM rust:1.1.0-slim AS build' >ci/Dockerfile
printf '[build.args]\nPROFILE = "release"\nFEATURES = "postgres"\n' >fly.toml
echo '[alias]' >.cargo/config.toml
printf '[workspace.dependencies]\ncore = { path = "core" }\nserde = "1"\n[profile.release]\nopt-level = 3\n' >Cargo.toml
printf '[[package]]\nname = "core"\nversion = "0.1.0"\n[[package]]\nname = "serde"\nversion = "1.0.0"\nsource = "registry"\nchecksum = "aa"\n' >Cargo.lock
key() { scripts/ci/build-mek.sh key; }
first=$(key)
[[ "$first" =~ ^mek-deps-[0-9a-f]{32}$ ]] || fail "a name: $first"
# changed FILE FROM TO: the name after replacing the first FROM in FILE, which is then put back
changed() {
  local before after
  before=$(<"$1")
  [[ "$before" == *"$2"* ]] || fail "$1 has no $2"
  printf '%s\n' "${before/"$2"/"$3"}" >"$1"
  after=$(key)
  printf '%s\n' "$before" >"$1"
  echo "$after"
}
moves() { [[ "$(changed "$2" "$3" "$4")" != "$first" ]] || fail "$1 doesn't move the name"; }
stays() { [[ "$(changed "$2" "$3" "$4")" == "$first" ]] || fail "$1 moves the name"; }
moves "a crate's checksum" Cargo.lock aa bb
moves "a crate's version" Cargo.lock 1.0.0 1.0.1
moves "a crate's features" Cargo.toml 'serde = "1"' 'serde = { version = "1", features = ["derive"] }'
moves "the profile" Cargo.toml 'opt-level = 3' 'opt-level = 2'
moves "the image" ci/Dockerfile 1.1.0 1.2.0
moves "mek's features" fly.toml postgres full
moves "Cargo's configuration" .cargo/config.toml '[alias]' '[build]'
stays "mek's version" Cargo.lock 0.1.0 0.2.0
stays "a crate of mek's" Cargo.toml 'core = { path = "core" }' 'other = { path = "other" }'
echo "ok"
