#!/usr/bin/env bash
# web-key.sh in a throwaway repository: the key moves with every input of the web app (everything the stages
# copy, so the toolchain file and Cargo's config too), stays put for what scripts/ci/web-key.ignore names,
# and the script refuses a list or a Dockerfile that disagree, and a repository git can't read.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
# edit FILE FROM TO: replace the first FROM in FILE (sed -i isn't the same on GNU and BSD).
edit() {
  local content
  content=$(<"$1")
  printf '%s\n' "${content/"$2"/"$3"}" >"$1"
}
fail() { echo "FAIL: $*" >&2; exit 1; }

cd "$tmp"
git init -q .
git config user.email t@example.com
git config user.name t
mkdir -p .cargo scripts/ci ci app/src crates/ux crates/core crates/server docs
cp "$here/web-key.sh" scripts/ci/
# The repository's own list, with the crate the test's server uses.
cp "$here/web-key.ignore" scripts/ci/web-key.ignore
echo '^crates/server/ :: crates only the server uses' >>scripts/ci/web-key.ignore
echo 'channel = "1"' >rust-toolchain.toml
echo '[alias]' >.cargo/config.toml
echo "#!/bin/sh" >ci/entrypoint.sh
cat >Cargo.toml <<'T'
[workspace]
members = ["crates/*"]
[workspace.package]
version = "0.1.0"
[workspace.dependencies]
core = { path = "crates/core" }
serde = "1"
tokio = "1"
T
cat >app/Cargo.toml <<'T'
[package]
name = "app"
[dependencies]
ux = { path = "../crates/ux" }
T
cat >crates/ux/Cargo.toml <<'T'
[package]
name = "ux"
[dependencies]
core = { workspace = true }
serde = { workspace = true }
T
echo "// core" >crates/core/lib.rs
echo "[package]" >crates/core/Cargo.toml
echo "// server" >crates/server/lib.rs
cat >ci/Dockerfile <<'T'
# syntax=docker/dockerfile:1.7
ARG APP_FROM=app
FROM rust AS build
COPY ci/entrypoint.sh /e
RUN cargo build -p server
FROM rust AS first
COPY . .
RUN first
FROM rust AS web
ARG RUNE_REV=aaa
RUN web
FROM scratch AS app
COPY --from=web /web /app
FROM ${APP_FROM} AS served
FROM debian
COPY --from=build /mek /mek
T
echo app >app/src/lib.rs
echo t >app/src/tests.rs
echo r >app/README.md

commit() { git add -A && git commit -q -m "$1"; }
key() { scripts/ci/web-key.sh; }
commit start
base=$(key)
[[ "$base" =~ ^[0-9a-f]{16}$ ]] || fail "not a key: $base"
[[ "$(key)" == "$base" ]] || fail "the key isn't stable"

moves() { # moves WHY: the key differs from the base after the edit just made
  commit "$1"
  [[ "$(key)" != "$base" ]] || fail "$1: the key didn't move"
  git reset -q --hard HEAD~1
}
stays() {
  commit "$1"
  [[ "$(key)" == "$base" ]] || fail "$1: the key moved"
  git reset -q --hard HEAD~1
}

echo "// more" >>app/src/lib.rs; moves "a change in app/"
echo 'channel = "2"' >rust-toolchain.toml; moves "the toolchain file"
echo '[env]' >>.cargo/config.toml; moves "Cargo's config"
echo "# more" >>app/Cargo.toml; moves "the app's manifest"
echo "// more" >>crates/ux/lib.rs; moves "a change in a crate the app names"
echo "// more" >>crates/core/lib.rs; moves "a change in a crate only workspace = true names"
edit ci/Dockerfile 'aaa' 'bbb'; moves "the Rune revision"
edit ci/Dockerfile 'RUN web' 'RUN web --other'; moves "the web stage's recipe"
edit Cargo.toml 'serde = "1"' 'serde = "2"'; moves "a version the crates inherit"

echo "// more" >>crates/server/lib.rs; stays "a change in a crate only the server uses"
edit ci/Dockerfile 'cargo build -p server' 'cargo build -p server --release'; stays "the server's stage"
echo "/target" >.dockerignore; moves ".dockerignore: it decides what COPY . . copies"
echo "[build.args]" >fly.toml; moves "fly.toml: its [build.args] override the stages' ARGs"
edit ci/Dockerfile 'ARG APP_FROM=app' 'ARG APP_FROM=other'; moves "a global ARG"
edit ci/Dockerfile '1.7' '1.8'; moves "the # syntax line"
edit ci/Dockerfile 'COPY --from=web /web /app' 'COPY --from=web /web /srv'; moves "a changed COPY in the app stage"
edit ci/Dockerfile 'COPY --from=build /mek /mek' 'COPY --from=build /mek /bin/mek'; stays "the final stage"
edit Cargo.toml 'version = "0.1.0"' 'version = "0.2.0"'; moves "the version the crates inherit"
printf '[workspace.lints.rust]\nunused = "deny"\n' >>Cargo.toml; moves "a new table of the root Cargo.toml"
edit Cargo.toml 'core = { path = "crates/core" }' 'core = { path = "crates/core", features = ["x"] }'; moves "a feature of a crate the crates inherit"
edit crates/ux/Cargo.toml 'serde = { workspace = true }' $'serde = { workspace = true }\ntokio = { workspace = true }'; moves "a dependency the crates now inherit"
edit Cargo.toml 'tokio = "1"' 'tokio = "2"'; stays "a dependency that only the server's crates inherit"
echo 'axum = "1"' >>Cargo.toml; stays "a new dependency that only the server's crates inherit"
printf '# why\n[profile.release]\nstrip = true\n' >>Cargo.toml; stays "a profile of the root, which the app's workspace doesn't use"
echo "x" >docs/a.md; stays "a document"
echo more >>app/README.md; stays "the app's README"
echo more >>app/src/tests.rs; stays "the app's unit tests"
echo "x" >scripts/a.sh; stays "a script"

# A COPY in the stages of a file the list leaves out can't be reused safely: the script refuses.
refuses() { # refuses WHY: no key on stdout, exit 1
  commit "$1"
  local out
  if out=$(scripts/ci/web-key.sh 2>/dev/null); then fail "$1: the script gave $out"; fi
  [[ -z "$out" ]] || fail "$1: it printed $out"
  git reset -q --hard HEAD~1
}
edit ci/Dockerfile 'RUN web' $'COPY docs/a.md /x\nRUN web'; refuses "a COPY of a file the list leaves out"
edit ci/Dockerfile 'RUN web' $'COPY --chown=1 crates/server /x\nRUN web'; refuses "a COPY of a directory the list leaves out"
edit ci/Dockerfile 'RUN web' $'COPY sp\\ docs/a.md /x\nRUN web'; echo s >"sp docs"; commit "a COPY of a path with a space, which no pattern covers"
[[ "$(key)" != "$base" ]] || fail "a COPY of a path with a space: no key"
git reset -q --hard HEAD~1
edit ci/Dockerfile 'RUN web' $'COPY ux.txt /x\nRUN web'; echo u >ux.txt; commit "a COPY of a file it covers"
withcopy=$(key)
echo v >ux.txt; commit "that file changed"; [[ "$(key)" != "$withcopy" ]] || fail "the file a COPY names didn't move the key"
git reset -q --hard HEAD~2
edit ci/Dockerfile 'RUN web' $'ADD x /x\nRUN web'; refuses "ADD in the web stage"
edit ci/Dockerfile 'RUN first' 'RUN --mount=source=.,target=/s first'; refuses "a bind mount in the first stage"
edit ci/Dockerfile 'RUN first' 'RUN --mount=type=bind,source=.,target=/s first'; refuses "an explicit bind mount"
edit ci/Dockerfile 'COPY --from=web /web /app' 'COPY --from=debian /web /app'; refuses "a COPY from another image in the app stage"
echo "^app/web/ :: wrongly" >>scripts/ci/web-key.ignore; mkdir -p app/web; echo x >app/web/a; echo y >app/web/b; refuses "a pattern over part of the app"
echo "^crates/ux/ :: wrongly" >>scripts/ci/web-key.ignore; refuses "a pattern over a crate the app compiles"
echo "^x/ ::" >>scripts/ci/web-key.ignore; refuses "a pattern with no reason"

# No readable repository: no key, exit 1.
rm -rf .git
if out=$(scripts/ci/web-key.sh 2>/dev/null); then fail "without git it gave $out"; fi
[[ -z "$out" ]] || fail "without git it printed $out"

# The real list and the real Dockerfile agree.
(cd "$here/../.." && scripts/ci/web-key.sh >/dev/null) || fail "the repository's own list and Dockerfile disagree"
echo ok
