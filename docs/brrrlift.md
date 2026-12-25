# A Cranelift backend for pinned toolchains: the measurements behind brrrlift

**Decided 2026-12-20** ([#389](https://github.com/tinkworks/mek/issues/389)): tinkworks owns a build of upstream's
backend, pinned per toolchain, and no codegen of its own. It is [tinkworks/brrrlift](https://github.com/tinkworks/brrrlift),
whose README says how to install and use it. Required checks stay on LLVM; mek doesn't
enforce that, so a repository keeps an LLVM `test()` beside a Cranelift one ([design.md](design.md#what-a-pipeline-can-call)).

This is the research for [#359](https://github.com/tinkworks/mek/issues/359) that the decision was made on, run on
2026-12-19 with a prototype, before the tool existed.

## The findings

- Upstream `rustc_codegen_cranelift` (cg_clif) works on simee today: every crate builds, 3765 of 3769 tests in
  three crates pass. It cut a clean workspace build by 27% (196 s to 144 s) and a first test build by 27%
  (344 s to 252 s). It cut **nothing** from an incremental rebuild: a leaf change, a `sim-core` change and a test
  relink are within noise of LLVM's.
- Of the gaps the issue lists, two are real for simee: the backend ships as a nightly component and not in stable, and
  4 tests that catch a panic fail (unwinding). The aarch64-apple-darwin gap isn't one (the nightly manifest has it).
- Building upstream against a pinned stable rustc works (138 s, no patch), but only from the source tag of that
  exact release; the neighboring release's source fails with 93 to 147 error lines. A pin that moves is a new build
  and a new matrix cell, every release.
- Our own backend on the `cranelift-codegen` crates isn't worth weighing: cg_clif already is that, and lives in
  rustc's own tree. *(A judgment, not a measurement.)*

## What was measured

Where and how, so it can be repeated:

| | |
| --- | --- |
| Repository | `auto-mobile-oss/simee` at `5a0a56b9c992`, 52 workspace crates, pinned to 1.99.1 |
| VM | 4 vCPU (Intel Xeon @ 2.20 GHz), 3.9 GB RAM, no swap, Linux 6.1, ext4 disk |
| Load | one build at a time, nothing else running. `/proc/loadavg`'s 1-minute figure when a run started was 0.7 (first run), 1.6 to 6.3 (the rest): the average still carried the previous run's build, so it is that build's tail and not a competing job |
| Compilers | `nightly` 1.103.0 (`f80689d74`, 2026-12-18) with `rustc-codegen-cranelift-preview`, for both variants, so only the backend differs; stable 1.99.1 (`58cf8f9c3`) with the self-built backend, below |
| Profile | simee's `dev`, as its Cargo.toml sets it (including its `opt-level` overrides, see "What Cranelift does with them") |
| Variants | LLVM: no flags. Cranelift: `RUSTFLAGS=-Zcodegen-backend=cranelift` (build scripts and proc macros too) |
| Method | each variant, 3 runs, each run in a fresh `CARGO_TARGET_DIR`, deleted after; `cargo fetch` done before; median reported |

Commands, in each run's order, on one target dir (`$TC` is `+nightly`):

```bash
cargo $TC build --workspace --keep-going --locked            # clean, then warm no-op
# append `pub const X: u32 = N;` to crates/sim-mcp/src/lib.rs, build again (leaf), revert
# append it to crates/sim-core/src/lib.rs, build again (sim-core)
cargo $TC nextest run --workspace --no-run --locked          # test targets, after that sim-core change
# append another constant to sim-core, run the nextest line again (test relink after a sim-core change)
```

### LLVM against Cranelift, median of 3 (seconds)

| Step | LLVM | Cranelift | Change | Runs, LLVM | Runs, Cranelift |
| --- | --- | --- | --- | --- | --- |
| Clean `cargo build --workspace` | 195.9 | 144.0 | **-26.5%** | 201.6, 193.6, 195.9 | 145.6, 141.4, 144.0 |
| Warm no-op | 0.4 | 0.4 | none | 0.5, 0.4, 0.4 | 0.6, 0.4, 0.4 |
| One-line change in a leaf crate (`sim-mcp`) | 6.9 | 6.7 | within noise | 6.8, 6.9, 7.4 | 6.5, 6.7, 6.9 |
| One-line change in `sim-core` | 25.4 | 26.0 | within noise | 25.4, 24.0, 26.7 | 27.0, 26.0, 25.1 |
| `nextest run --no-run`, first time after that change | 344.2 | 251.9 | **-26.8%** | 339.6, 344.2, 387.9 | 269.7, 247.4, 251.9 |
| `nextest run --no-run`, after another `sim-core` change | 68.3 | 69.8 | within noise | 65.4, 68.3, 74.8 | 73.2, 68.6, 69.8 |

Every step exited 0 in all 6 runs. **No crate fails to build under Cranelift** on Linux, so the list the issue asks
for is empty. (`--keep-going` was on, so a failure would not have hidden the others.)

Reading it: Cranelift pays when much code is generated, which a clean build and a first test build are. An
incremental rebuild of one crate is dominated by what Cranelift doesn't touch: rustc's frontend, and linking. The
test relink's 68 to 70 s is mostly the linker running over every test binary that depends on `sim-core`.
`cargo check`, which mek#351's 60 s / 1 s lint budget is built on, generates no code, so Cranelift changes nothing
for it.

The 344 s row builds every test target on top of the finished `cargo build --workspace`; it is what a cold CI
run pays for tests, not a steady-state number.

### Stable 1.99.1 with a self-built backend

One run each (not a median: this is the spike's check, not the benchmark), same commands and VM, each in a fresh
target dir:

| Step | LLVM, stable 1.99.1 | Cranelift, self-built, stable 1.99.1 |
| --- | --- | --- |
| Clean `cargo build --workspace` | 189.5 | 137 |
| `nextest run --no-run` after a `sim-core` change | 343.1 | (not run) |
| Test relink after another `sim-core` change | 85.7 | (not run) |

LLVM on 1.99.1 (one run) and on the nightly (median of 3) differ by 3.3% on the clean build (189.5 against 195.9), so the nightly's
numbers stand in for the pinned toolchain's.

### Does the code run? Three crates' tests

`cargo nextest run -p simee-core -p simee-plan -p simee-emu-virtq --no-fail-fast`, on stable 1.99.1, self-built
backend:

| Backend | Tests | Passed | Failed |
| --- | --- | --- | --- |
| LLVM | 3769 | 3769 (9 skipped) | 0 |
| Cranelift | 3769 | 3765 (9 skipped) | **4** |

The four, all `simee-core`, all tests that catch a panic, which is the unwinding gap upstream lists:
`boot_watch::tests::a_call_that_panics_is_lost_not_a_timeout` (SIGABRT),
`boot_watch::tests::an_abandoned_call_that_panics_later_is_no_longer_counted` (SIGABRT),
`worker::tests::a_panicked_job_is_an_error_and_resets_its_workers_state` (SIGABRT) and
`scratch::tests::a_panicking_test_still_removes_it` (FAIL). Only three of simee's 52 crates were run, so
neither "four" nor "everything else passes" is a claim about the rest.

### What Cranelift does with simee's `opt-level` overrides

Not measured. simee's `dev` profile keeps its hot-path dependencies at `opt-level` 2 or 3 (`zlib-rs`, `smoltcp`,
`png`, `blake3`, `simee-body`, ...) so debug runs of the emulator are fast. Cranelift runs its own small
optimizer, not LLVM's passes, so those overrides probably buy less; the tests above ran, but their time was not
compared. Before anything ships on this, run the tests that carry a time budget under both.

## Why own it: what upstream lacks, checked

| Candidate gap (from the issue) | Finding | How |
| --- | --- | --- |
| Stable toolchain | **Real.** The component is in nightly's manifest, and in stable 1.99.1's and 1.100.1's with 0 targets available. `cargo +nightly` ignores the repository's pin, so a Cranelift build is a different compiler than CI's | the three `channel-rust-*.toml` manifests, fetched 2026-12-19 |
| aarch64-apple-darwin | **Not a gap.** Available in the nightly manifest (and `x86_64-apple-darwin`, `aarch64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`); upstream's table has it fully supported and tested. Not run on a Mac here | manifest; Readme of the 1.99.1 source |
| Unwinding | **Real, small on simee.** 4 of 3769 tests in 3 crates | table above |
| SIMD intrinsics | Not a build gap on simee (no crate fails). Upstream says `std::arch` is only partly supported, so a crate that uses it at run time can still differ; no test run here covered that | upstream Readme; builds |
| Inline asm | Not tested. No crate failed to build; upstream's `inline_asm_sym` is behind its `unstable-features` feature | upstream Cargo.toml |
| Debuginfo | Not tested | |

What the gaps say: upstream is further along than the issue guessed. The one gap that decides anything is that
it is nightly-only, and tinkworks's own build (below) answers that without owning a codegen.

## What "own" means, and which

| Meaning | Measured or known | Cost | Verdict |
| --- | --- | --- | --- |
| **A. A fork that carries our patches** | There is nothing to patch: simee builds with no failing crate, and its one gap, unwinding, is a hard upstream problem ([upstream issue 1567](https://github.com/rust-lang/rustc_codegen_cranelift/issues/1567)) | A fork rebases on every release, like B, and also owns every conflict | No: no patch exists to carry |
| **B. Our own build of upstream, pinned per toolchain** | **Works**: 138 s release build against 1.99.1's `rustc-dev`, from the 1.99.1 source tag, no patch, `RUSTC_BOOTSTRAP=1`. Output ran simee on stable (137 s clean build) | one build per pin per target, a CI matrix cell, a release artifact | **Chosen**: brrrlift |
| **C. Contributions only, plus a release pipeline** | A pipeline is what B is; contributions come with it | maintainer time on someone else's roadmap | B includes this |
| **D. Our own backend on `cranelift-codegen`** | Not measured, not built | A codegen's work: the MIR lowering, ABI, intrinsics, linking and object emission cg_clif has years of | No |

### The spike: building cg_clif from source against stable 1.99.1's `rustc-dev`

Source: `compiler/rustc_codegen_cranelift` at the `1.99.1` tag of rust-lang/rust (`58cf8f9c3`, the commit
`rustc 1.99.1` reports), its own `Cargo.lock`. Tools: `rustup component add rustc-dev llvm-tools --toolchain
1.99.1` (19 s, 1.5 GB on disk in total with the toolchain).

```bash
RUSTC_BOOTSTRAP=1 cargo +1.99.1 build --release --locked   # in compiler/rustc_codegen_cranelift
RUSTC_BOOTSTRAP=1 rustc +1.99.1 -Zcodegen-backend=$PWD/target/release/librustc_codegen_cranelift.so hello.rs
```

| Question | Result |
| --- | --- |
| Does it build? | **Yes**, first try, no patch. 138 s on the 4 vCPU VM with the registry warm; the crates are cranelift 0.134.0 |
| Does the output work? | Yes: a hello world ran, its `.comment` section reads `rustc version 1.99.1 ... with cranelift 0.134.0`, and simee's 52 crates built with it (above) |
| Why `RUSTC_BOOTSTRAP`? | The crate has `#![feature(rustc_private)]`; `1.99.1` is a stable channel. It's the only way on stable, and it is the toolchain's own opt-in for this |
| What broke? | Nothing for the matching pair. Mismatched pairs broke, below |

The pin that moves, measured with the same command (release builds, one run each):

| cg_clif source | `rustc-dev` | Result | Time |
| --- | --- | --- | --- |
| 1.99.1 tag | 1.99.1 | builds | 138 s |
| 1.100.1 tag | 1.100.1 | builds | 140 s |
| 1.99.1 tag | 1.100.1 | **fails**, 147 error lines: `bug!`/`span_bug!` macros moved (54), `PassMode::Indirect` lost `on_stack` and gained `address_space` and `mode` (28), `try_to_target_usize` and `to_branch` gone from `Const`, `saturating_float_casts` removed from the unstable options, `InlineAsmSize::bytes` gone | 130 s to fail |
| 1.100.1 tag | 1.99.1 | **fails**, 93 error lines: `sym::sin`, `log`, `exp` ... missing, `ty::consts::ConstExt` gone, the same `PassMode` change in reverse | 122 s to fail |

So the cost of a pin is not "fix the API", it is "use the source that shipped with that release". Between the 1.99.1
and 1.100.1 tags, `src/` of cg_clif changes by 569 lines (`diff -r`, counting `<` and `>` lines), and the cranelift
crates move from 0.134.0 to 0.135.0. A per-pin build needs no human while the tag exists; it needs one when a
pin points at a release whose tag has a build break, which didn't happen in either of the two tried.

## The cost of rebuilding against each pinned rustc

Measured: one build is about 2.3 minutes on 4 vCPU (138, 140 s), and fails in about 2 minutes on a mismatch. Per pin
and target, the artifact is 15.9 MB (`librustc_codegen_cranelift.so`, release build).

brrrlift's `toolchains.txt` lists the pins it builds (1.99.1 and 1.100.1 on 2026-12-20), each for x86_64 and aarch64
Linux and for Apple silicon macOS. A pin that moves adds a line there, and one build per target.
The nagz design (`docs/nagz.md`, [#369](https://github.com/tinkworks/mek/pull/369))
makes the same point for a `rustc_private` lint tool: a build per pinned rustc, a matrix, a release per toolchain.
nagz's tiers 1 to 3 need no pinned build.

How far behind upstream may we fall: not at all behind a toolchain, since a pin's source is that release's tag.
Behind cg_clif's `master` as far as the owner likes, since nothing needs it that the tag doesn't have.

## Where it plugs in

Written before brrrlift existed, and not run beyond the measurements above; each is a mapping, with its first check named.
brrrlift sets itself as `RUSTC_WRAPPER` and leaves `RUSTFLAGS` alone, so where a row says `RUSTFLAGS`, read
`brrrlift env`. It builds in `target/brrrlift` unless `CARGO_TARGET_DIR` is set, so the two backends don't rebuild each other.

| Place | How it plugs in | First thing to check |
| --- | --- | --- |
| **mek machines** ([machines.md](machines.md)) | The image holds the Rust toolchains (`ci/machine/toolchains.txt`) in `/opt/rustup`. The backend `.so` is a file per toolchain beside them, and a pipeline names it through `RUSTFLAGS`. A job gets no network after the fetch phase, so the `.so` must be in the image or the fetch phase's packed cache | the image grows by ~16 MB per toolchain; `RUSTC_BOOTSTRAP` set only for the job |
| **ci-setup** | Fetches the toolchain and the dependency cache, keyed on `rust-toolchain.toml`. It would fetch the backend with the toolchain, keyed on the same file, so a pin move replaces both | the key must also name the backend's own version |
| **one-unit** | Runs `cargo test` for the affected crates. It would pass the same `RUSTFLAGS`; the result for a crate depends on the backend, so a pass under one is not a pass under the other | the 4 unwinding tests show they can differ |
| **grotz and Bazel cache keys** | A Bazel action's key includes its command line, so a rustc flag that names the backend changes it, and its output can't be reused by an LLVM build. Whether rules_rust passes `-Zcodegen-backend` through and keys on the backend file's contents, not only its path, is not tested | an action with the flag, then with the file changed, against grotz's cache; never share a remote-cache namespace with LLVM's until it is |
| **Cargo's own cache** | `RUSTFLAGS` is in cargo's fingerprint: switching backend rebuilds, and a target dir doesn't mix the two. That is why every variant above has its own dir | not measured: every run above used its own target dir, and switching backend in place was not tried |

**What can't use it.** The required `ci` check, `dist` builds, anything that publishes: those stay on LLVM (the
four tests above, the optimizer overrides, a different compiler than the pin on a nightly). The backend would be
for a lane that gives faster feedback and is not required.

## The payoff on simee

On this VM:

- **Cold builds**: about 50 s of 196 s clean, and about 90 s of 344 s for the first test build.
- **The inner loop**: none. A leaf or `sim-core` change rebuilds in the same time, and `cargo check` doesn't generate code.
- **mek#351's budget (60 s / 1 s lint)**: unchanged. It is a `check`-class budget.
- **mek's monthly limit** (once `MEK_MACHINE_BUDGETS` sets it): a cold CI run on simee is the case that gains; a machine started warm gains little. The
  saving is 27% of a cold compile, not of a job (checkout, fetch, test run and link are not shortened).

A dollar figure is not given: no CI run was priced.

## The options, as they were put to the owner

1. **Don't own it; revisit.** Recommended here, and declined: the measured win is 27% of cold builds and 0% of
   incremental ones, with a correctness cost (unwinding) and a build to keep.
2. **Own a build of upstream, per pin** (B above). Chosen: a release pipeline and no code of our own in the backend,
   about 2.3 minutes of CI per toolchain and target.
3. **A fork or our own backend** (A, D). Not recommended: the first has nothing to carry, the second is a codegen.

## Sources

- Upstream Readme, platform table and "Not yet supported" (rust-lang/rust at the 1.99.1 tag,
  `compiler/rustc_codegen_cranelift/Readme.md`) and its [unwinding issue](https://github.com/rust-lang/rustc_codegen_cranelift/issues/1567).
- rustup channel manifests, `static.rust-lang.org/dist/channel-rust-{nightly,1.99.1,1.100.1}.toml`: `rustc-codegen-cranelift-preview`
  and `rustc-dev` availability, fetched 2026-12-19.
- tinkworks/rust-build#315 (the measurement this feeds): no findings were published when this was written, so every
  number here is from this session's own runs.
