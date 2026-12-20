#!/usr/bin/env bash
# web-key.sh in a throwaway repository: the key moves with every input of the web app, including a crate
# only a `workspace = true` dependency names, and stays put for what only the server uses.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

cd "$tmp"
git init -q .
git config user.email t@example.com
git config user.name t
mkdir -p scripts/ci ci app/src crates/ux crates/core crates/server docs
cp "$here/web-key.sh" scripts/ci/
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
FROM rust AS build
RUN cargo build -p server
FROM rust AS first
RUN first
FROM rust AS web
ARG RUNE_REV=aaa
RUN web
FROM scratch AS app
COPY --from=web /web /app
FROM debian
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
echo "// more" >>crates/ux/lib.rs; moves "a change in a crate the app names"
echo "// more" >>crates/core/lib.rs; moves "a change in a crate only workspace = true names"
sed -i 's/aaa/bbb/' ci/Dockerfile; moves "the Rune revision"
sed -i 's/RUN web/RUN web --other/' ci/Dockerfile; moves "the web stage's recipe"
sed -i 's/serde = "1"/serde = "2"/' Cargo.toml; moves "a version the crates inherit"

echo "// more" >>crates/server/lib.rs; stays "a change in a crate only the server uses"
sed -i 's/cargo build -p server/cargo build -p server --release/' ci/Dockerfile; stays "the server's stage"
sed -i 's/tokio = "1"/tokio = "2"/' Cargo.toml; stays "a server dependency's version"
echo "x" >docs/a.md; stays "a document"
echo more >>app/README.md; stays "the app's README"
echo more >>app/src/tests.rs; stays "the app's unit tests"
echo ok
