#!/usr/bin/env bash
# The formal checks (docs/verification.md): TLC on the TLA+ specs in docs/verification/, loom on
# the modules with `cfg(loom)` tests, Kani on the crates with `cfg(kani)` harnesses. CI runs
# `--require`; locally a missing tool prints what was skipped.
#
#   scripts/verify.sh [--require] tla               each <Spec>.cfg: the safety configs PRs run
#   scripts/verify.sh [--require] tla-all           every config, the slow <Spec>.<name>.cfg too
#   scripts/verify.sh [--require] trace             runs of the provenance log against its spec
#   scripts/verify.sh [--require] loom              each crate's `loom_tests`, under --cfg loom
#   scripts/verify.sh [--require] kani [crate...]   Kani harnesses (default: every crate with one)
#   scripts/verify.sh [--require] aeneas            matching.rs translated again, and its proofs
#
# trace downloads the pinned tlala (ci/tools.txt, https://github.com/tinkworks/tlala), or set TLALA to one.
# TLC needs java; the pinned tla2tools.jar (ci/tools.txt, SHA-256 in ci/tools.sha256) is
# downloaded to target/tools/ on first use, or set TLA2TOOLS to a jar. Kani: `cargo install
# --locked kani-verifier@<ci/tools.txt version> && cargo kani setup`. Everything they write goes
# under target/: TLC's state in target/tlc, builds in target/loom and target/kani. Aeneas: the pinned
# release (ci/tools.txt, SHA-256 in ci/tools.sha256) is downloaded to target/tools/aeneas, or set
# AENEAS_DIR to an unpacked one; Charon needs its rust-toolchain, which rustup installs. The
# proofs need lake (elan), and lake fetches the Aeneas library and Mathlib's cache.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

require=false
if [[ "${1:-}" == --require ]]; then
  require=true
  shift
fi
cmd=${1:-}
shift || true

missing() {
  if $require; then
    echo "$1: $2 not installed" >&2
    exit 1
  fi
  echo "$1: skipped ($2 not installed)"
  exit 0
}

# The pinned tla2tools.jar: $TLA2TOOLS, or a checked download into target/tools/.
tla_jar() {
  local v jar want got
  [[ -n "${TLA2TOOLS:-}" ]] && { echo "$TLA2TOOLS"; return; }
  v=$(scripts/ci/tools.sh version tla2tools) || return 1
  jar="target/tools/tla2tools-$v.jar"
  if [[ ! -f "$jar" ]]; then
    want=$(awk -v n="tla2tools-$v.jar" '$2 == n { print $1 }' ci/tools.sha256)
    [[ -n "$want" ]] || { echo "no SHA-256 for tla2tools-$v.jar in ci/tools.sha256" >&2; return 1; }
    mkdir -p target/tools
    curl --proto '=https' --tlsv1.2 -fsSL --retry 3 -o "$jar.part" \
      "https://github.com/tlaplus/tlaplus/releases/download/v$v/tla2tools.jar" || return 1
    got=$(sha256sum "$jar.part" | cut -d' ' -f1)
    [[ "$got" == "$want" ]] || { echo "tla2tools-$v.jar: SHA-256 $got, expected $want" >&2; rm -f "$jar.part"; return 1; }
    mv "$jar.part" "$jar"
  fi
  echo "$jar"
}

# The pinned Aeneas release, unpacked: $AENEAS_DIR, or a checked download into target/tools/aeneas.
aeneas_dir() {
  local v os arch name tgz want got dir=target/tools/aeneas
  [[ -n "${AENEAS_DIR:-}" ]] && { echo "$AENEAS_DIR"; return; }
  v=$(scripts/ci/tools.sh version aeneas) || return 1
  if [[ ! -x "$dir/$v/aeneas" ]]; then
    case "$(uname -s)" in Darwin) os=macos ;; *) os=linux ;; esac
    arch=$(uname -m)
    [[ "$arch" == arm64 ]] && arch=aarch64
    name="aeneas-$v-$os-$arch.tar.gz"
    want=$(awk -v n="$name" '$2 == n { print $1 }' ci/tools.sha256)
    [[ -n "$want" ]] || { echo "no SHA-256 for $name in ci/tools.sha256" >&2; return 1; }
    mkdir -p "$dir/$v"
    tgz="$dir/$name"
    curl --proto '=https' --tlsv1.2 -fsSL --retry 3 -o "$tgz.part" \
      "https://github.com/AeneasVerif/aeneas/releases/download/$v/aeneas-$os-$arch.tar.gz" || return 1
    got=$(sha256sum "$tgz.part" | cut -d' ' -f1)
    [[ "$got" == "$want" ]] || { echo "$name: SHA-256 $got, expected $want" >&2; rm -f "$tgz.part"; return 1; }
    tar -xzf "$tgz.part" -C "$dir/$v" && rm -f "$tgz.part"
  fi
  echo "$dir/$v"
}

# Translates matching.rs again, fails if the committed translation differs, then checks the proofs.
aeneas() {
  local dir out=target/aeneas lean=docs/verification/provenance-aeneas
  command -v lake >/dev/null || missing aeneas lake
  dir=$(aeneas_dir) || { echo "aeneas: no Aeneas release" >&2; exit 1; }
  mkdir -p "$out"
  "$dir/charon" rustc --preset=aeneas --dest-file "$out/matching.llbc" -- --crate-type=lib \
    --crate-name=matching --edition=2024 crates/mek-provenance/src/matching.rs || return 1
  "$dir/aeneas" -backend lean -dest "$out/lean" "$out/matching.llbc" >"$out/aeneas.log" 2>&1 ||
    { cat "$out/aeneas.log"; return 1; }
  if ! diff -u "$lean/Matching.lean" "$out/lean/Matching.lean"; then
    echo "aeneas: $lean/Matching.lean is stale: copy $out/lean/Matching.lean over it, update" \
      "matching.rs.sha256 (the e2e test prints it) and fix the proofs" >&2
    return 1
  fi
  (cd "$lean" && lake exe cache get >/dev/null && lake build)
}

# TLC on each config; its exit status is non-zero on a violation, a deadlock or a bad spec.
tla() {
  local all=$1 jar cfg base spec failed=0
  command -v java >/dev/null || missing tla java
  jar=$(tla_jar) || { echo "tla: no tla2tools.jar" >&2; exit 1; }
  for cfg in docs/verification/*.cfg; do
    base=$(basename "$cfg" .cfg)
    spec=${base%%.*}
    # For `tlala trace`: too large for TLC to search.
    [[ "$base" == *.trace ]] && continue
    [[ "$base" == "$spec" || "$all" == true ]] || continue
    echo "== TLC $cfg"
    if java -XX:+UseParallelGC -cp "$jar" tlc2.TLC -workers auto \
      -metadir "target/tlc/$base" -config "$cfg" "docs/verification/$spec.tla" >"target/tlc/$base.log" 2>&1; then
      grep -E 'No error has been found|distinct states found, 0|^Finished in' "target/tlc/$base.log"
    else
      # The whole log: on a violation it ends in the counterexample trace.
      grep -v '^Picked up' "target/tlc/$base.log"
      failed=1
    fi
  done
  return $failed
}

# Crates whose Cargo.toml or src names a cfg: loom (its dev-dependency) or kani (harnesses).
crates_with() {
  local pattern=$1 where=$2 dir
  for dir in crates/*/ apps/*/; do
    dir=${dir%/}
    grep -rqsE "$pattern" "$dir/$where" && basename "$dir"
  done
}

case "$cmd" in
  tla | tla-all)
    mkdir -p target/tlc
    if [[ "$cmd" == tla-all ]]; then tla true; else tla false; fi
    ;;
  trace)
    if [[ -z "${TLALA:-}" ]]; then
      TLALA=$(scripts/ci/pinned-binary.sh tinkworks/tlala) || { echo "trace: no tlala" >&2; exit 1; }
      # Tests run in their crate's directory. The path is absolute already when PINNED_DIR is.
      [[ "$TLALA" == /* ]] || TLALA="$PWD/$TLALA"
    fi
    export TLALA
    mkdir -p target
    cargo test --locked -p mek-provenance --lib -- --ignored --exact trace::the_logs_runs_keep_to_the_spec --nocapture | tee target/trace.log
    # A test that was renamed or lost its `ignore` would run nothing and pass.
    grep -q '^test result: ok. 1 passed' target/trace.log
    ;;
  loom)
    # The loom dev-dependency, not the workspace-wide `check-cfg` line every crate may repeat.
    mapfile -t crates < <(crates_with "^\\[target\\.'cfg\\(loom\\)'\\.dev-dependencies\\]" Cargo.toml)
    for c in "${crates[@]}"; do
      echo "== loom $c"
      # Its own target dir: --cfg loom changes every unit's flags, so it would evict the main build.
      RUSTFLAGS="${RUSTFLAGS:-} --cfg loom" cargo test --locked -p "$c" --lib --target-dir target/loom -- loom_tests || exit 1
    done
    ;;
  kani)
    command -v cargo-kani >/dev/null || missing kani cargo-kani
    crates=("$@")
    [[ ${#crates[@]} -gt 0 ]] || mapfile -t crates < <(crates_with 'cfg\(.*\bkani\b' src)
    for c in "${crates[@]}"; do
      echo "== kani $c"
      cargo kani -p "$c" --target-dir target/kani --output-format terse || exit 1
    done
    ;;
  aeneas)
    aeneas
    ;;
  *)
    sed -n '2,20s/^# \{0,1\}//p' "$0" >&2
    exit 2
    ;;
esac
