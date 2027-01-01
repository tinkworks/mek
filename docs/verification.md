# Verification

Which checker to aim at which kind of bug, and where it runs so that it costs no runner slot.
Formal tools pay for themselves in a Rust workspace only when they are aimed narrowly: one design,
one lock-free protocol, one piece of arithmetic on untrusted input. Aimed at a whole crate, they
either don't finish or need a proof project nobody maintains.

## The ladder

| Tool | Aim it at | Example here | Pull requests | By hand |
| --- | --- | --- | --- | --- |
| Unit, property and model tests (tear) | every parser, codec and state machine | `props`/`model` modules ([development.md](development.md#property-and-model-tests)) | every Rust change, fixed seed | 50,000 cases, random seed |
| TLA+ (`tlala check`) | a design with several actors and crash exits, before its code | [`JobLease.tla`](verification/JobLease.tla): mek-jobs' claim, rescue and finish; [`Provenance.tla`](verification/Provenance.tla): which lines an agent wrote; [`GroupSplit.tla`](verification/GroupSplit.tla): who broke a red merge-queue group | safety config, when a spec changes | every config, liveness included |
| `tlala trace` | whether the code keeps to a TLA+ spec, on the runs of a model test | [`trace.rs`](../crates/mek-provenance/src/trace.rs): the provenance log against [`Provenance.tla`](verification/Provenance.tla) ([provenance.md](verification/provenance.md#the-codes-runs-tlala-trace)) | every Rust change, fixed seed | `scripts/verify.sh trace` |
| Lean 4 | one small lemma a design's soundness rests on, in a single file with no dependencies | [`Provenance.lean`](verification/provenance-lean/Provenance.lean): replaying proven edits | `tlala prove` in `policy` | `scripts/verify.sh lean` |
| Aeneas (Rust to Lean) | a pure core of shipped code, written in the subset Aeneas translates | [`matching.rs`](../crates/mek-provenance/src/matching.rs): the line matching under provenance labels ([provenance.md](verification/provenance.md#aeneas-the-code-that-ships-proved)) | an e2e test fails if the code changed without a new translation | `scripts/verify.sh aeneas` |
| loom | a lock-free protocol's atomic steps, in one dependency-free module | `mek_core::quota`: `mek loadgen`'s request budget | when that module changes | every loom test |

Climb only as far as the bug needs. Tests and fuzzing cover what can be run; a TLA+ spec covers a design
that has no code yet; loom covers interleavings no test run will hit; Kani covers every value of a
few bytes where a test samples some.

### Measured elsewhere

The table that set this placement comes from a spike in another project, kaeawc/simee (#2792,
#2793 and a comment on #2285), on 2026-12-08, on an Apple M3 Max. These are that project's
results, not this repository's (their timings are in those issues):

| Tool | Target | Result |
| --- | --- | --- |
| TLA+ (TLC 1.8.0) | a lease/lock/release design, before its code existed | 2 design gaps found, 1 rule shown load-bearing |
| loom 0.7 | a shared-memory seqlock, its exact orderings | passes; both removed-fence regressions caught |
| Kani 0.68 | a targeted harness on a header decoder's arithmetic | a real u64 overflow found |
| Kani | a whole-decoder harness (32 symbolic bytes, `String` errors, `format!`) | did not finish |

## Placement

No check gets a job of its own. Each is a step inside a job that already runs, gated on the paths
it checks (the checks `tla` and `loom` of `ci-verdict.toml`). Nothing is scheduled, so
run the slow configurations by hand when you change what they check. ci-verdict decides from paths,
not from what a file holds: a new file with `cfg(loom)` tests, or a crate that gains them, needs its
own line in the `loom` check of `ci-verdict.toml`.

| Check | Job in `ci.yml` | Runs on a PR when | Pushes to main | By hand |
| --- | --- | --- | --- | --- |
| `tlala check`, `<Spec>.cfg` | `policy` | `docs/verification/`, `scripts/verify.sh`, `ci.yml` or the tool pins change | yes | every `*.cfg` |
| `tlala prove`, `provenance-lean/` | `policy` | the proof, `scripts/verify.sh`, the scripts that fetch Lean and tlala, `ci.yml` or the tool pins change | yes | |
| loom | `rust` | a file with `cfg(loom)` tests, its crate's manifest, the lockfile, `scripts/verify.sh` or `ci.yml` changes | yes | |
| `tlala trace` | `rust` | the Rust tests run, or the spec changes | yes | `scripts/verify.sh trace` |
| Kani | none: no crate has harnesses yet, and `ci-verdict.toml` has no check for it | | | every harness |

The same commands run locally. A missing tool prints what was skipped (CI passes `--require`),
but for `tla` and `trace`, which download the pinned tlala and fail without it:

```bash
scripts/verify.sh tla                # tlala on each <Spec>.cfg (fetches the pinned tlala)
scripts/verify.sh tla-all            # every config, liveness included
scripts/verify.sh trace              # runs of the provenance log against its spec (fetches the pinned tlala)
scripts/verify.sh lean               # tlala prove on the core-Lean proofs (needs `lean` on PATH: scripts/ci/pinned-lean.sh)
scripts/verify.sh loom               # each crate's loom_tests, under --cfg loom
scripts/verify.sh kani [crate...]    # Kani harnesses (default: every crate with one)
"$(scripts/ci/pinned-binary.sh tinkworks/ci-verdict)" plan --base origin/main   # which of them it touches
```

## TLA+: designs before code

A design with several actors that can crash, retry or time out has interleavings no test run
covers. Write a small spec of the design before the code, let `tlala check` search every interleaving of a
small model in seconds, and settle the design while it is still cheap to change.

[`docs/verification/JobLease.tla`](verification/JobLease.tla) models mek-jobs: one job row,
competing workers that claim it (`fetch`), finish it (`complete`, `fail`, `snooze`) or crash, and
the rescuer that makes a running row available again. It models the code as it is; time is left
out, because without a heartbeat a live worker can always be slower than `rescue_after`. The specs
sit under `docs/` because they are design documents: a spec change runs tlala and none of the Rust
jobs.

| Config | Checks | Runs |
| --- | --- | --- |
| [`JobLease.cfg`](verification/JobLease.cfg) | a runnable row has an attempt left, a running row was claimed, `completed` and `discarded` are final | PRs |
| [`JobLease.liveness.cfg`](verification/JobLease.liveness.cfg) | every job finishes when handlers complete or fail (one that snoozes forever may) | by hand |
| [`JobLease.fenced.cfg`](verification/JobLease.fenced.cfg) | the fix for the known gap below | by hand |

Conventions: `<Spec>.cfg` is the safety config PRs run and stays at seconds; `<Spec>.<name>.cfg`
runs by hand; `<Spec>.trace.cfg` is for `tlala trace` alone, and `tlala check` never gets it. Bound an unbounded model with a `CONSTRAINT`, and spell out the final state (`Quiet`
in `JobLease.tla`) so that the deadlock check still flags any other stuck state. Check that a
property has teeth: drop the fairness it relies on, or the guard it protects, and watch it fail
(without `WF_vars(Rescue)`, a crashed worker's job never finishes).

[tlala](https://github.com/tinkworks/tlala) is pinned (`ci/tools.txt`, checksums in `ci/tools.sha256`). It is
one binary and needs no Java. It took TLC's place on 2026-12-29, after both gave the same answer on every
config here. Measured that day on an Apple M3 Max, in use by other builds, with `scripts/verify.sh tla-all`,
tlala 0.1.7 on 6 threads against TLC 1.7.4:

| Config | Result of both | Distinct states of both | tlala | TLC |
| --- | --- | ---: | ---: | ---: |
| `JobLease.cfg` | no error | 9,894 | 0.64 s | under 1 s |
| `JobLease.fenced.cfg` | no error | 7,274 | 0.41 s | under 1 s |
| `JobLease.liveness.cfg` | no error | 322 | 0.33 s | under 1 s |
| `Provenance.cfg` | no error | 68,642 | 0.63 s | 3 s |
| `Provenance.deep.cfg` | no error | 1,728,546 | 2.3 s | 83 s |

TLC's times are the ones it prints; tlala's are of the whole run.

### The known gap

`complete`, `fail` and `snooze` update a row `WHERE id = $1 AND state = 'running'`. After a
rescue and a new claim, the row is running again, so a worker still holding the old run decides
the new one. tlala finds it in four steps: worker A claims the job, the rescuer makes it available,
worker B claims it, and A's `complete` marks it completed while B still runs it. A stale `fail`
can discard B's run or make the job available beside it, and a stale `snooze` refunds B's attempt.

`OnlyTheCurrentRunDecides` states the rule; uncomment it in `JobLease.cfg` to see the trace.
`JobLease.fenced.cfg` checks the fix before it is written: with the guard also matching the attempt
the worker was handed (`Fence = "attempt"`, `AND attempt = $2`), tlala finds no stale outcome in its
model (three workers, up to ten claims), though `snooze` makes attempt numbers repeat; no new
column would be needed. mek-jobs does not have that fence yet; the spec records the gap rather than
failing a check on it.

### Provenance

[`Provenance.tla`](verification/Provenance.tla) checks a proposal before its code: which lines of a
push mek may call an agent's, against a user's machine that lies. `Provenance.cfg` runs on PRs,
`Provenance.deep.cfg` by hand. [provenance.md](verification/provenance.md) has the design, the gap
analysis, the bounds and results, the Lean proof beside it, and the Aeneas proofs about the
matching `label.rs` ships.

### Splitting a red merge-queue group

[`GroupSplit.tla`](verification/GroupSplit.tla) models how mek finds the commit, and so the pull request, that broke a
group (`crates/mek-github/src/split.rs`), for a group of 6 and every way a job can go at each part of it: pass, fail or
no answer, in any order, main red by itself included, and mek stopping at any moment. One judgment may say "failed" of
code that passes: an outage that the job took for the code's. `GroupSplit.cfg` runs on PRs and has its liveness too, as
it is small: 17,523 distinct states in under 0.1 s (`scripts/verify.sh tla`, tlala 0.1.7 on an Apple silicon Mac,
2027-01-01).

- `NamedBrokeIt`: a commit whose own changes pass is never named. Its own changes are its step in the group: the job
  passes on the part before it and fails with it. One that passes alone but fails after an earlier one of the group did
  break the group, and is named.
- `Ends` and `FewTests`: a split always ends, within `ceil(log2 n) + 1` tests and one second judgment.

Each has teeth: with `TestBase = FALSE` (main taken as green on trust) or `Twice = FALSE` (a failure believed at once)
tlala finds a commit named that broke nothing, and without `WF_vars(Work)` a split that never ends. Two outages in one
split could still name a wrong one, if both hit the same part; the code gives no answer for those it knows of. How a
commit's pull request is found is not in the spec. `split.rs` has the same properties as a tear test, for groups up to 80.

## loom: lock-free protocols

Code that shares state through atomics, not a lock or a channel, is correct only under every
interleaving and every reordering the memory model allows. loom runs a test under each of them.

The pattern avoids a workspace-wide shim:

- The protocol's few atomic steps live in one module with no other dependencies, in a crate with
  few dependencies. `mek_core::quota` holds `mek loadgen`'s request budget: a stop flag and a ticket
  counter that hands out exactly `--requests` tickets across all workers.
- The module takes its atomics from `loom` under `cfg(all(loom, test))` and from `std` otherwise.
  loom is a `[target.'cfg(loom)'.dev-dependencies]` entry, so ordinary builds never compile it.
- Its tests sit in a `loom_tests` module under `#[cfg(all(test, loom))]`.
  `RUSTFLAGS="--cfg loom"` changes every unit's flags, so it rebuilds the whole dependency tree of
  the crate under test (`scripts/verify.sh loom` uses `target/loom`, so the main build is kept):
  in `mek-core` that is serde, base64 and loom's own tree.

`quota`'s loom tests check that workers share exactly the budget and that a stop racing them never
overspends. `a_check_then_act_quota_is_caught` runs loom on the broken version, a load and a store
in place of `fetch_add`, and expects the failure: proof that the model would catch that regression.

`cargo deny` does not see loom's dependencies: `cfg(loom)` is no target's cfg, so the policy's
target list prunes them. Its Windows-only subtree (`generator`) would bring a second `windows-link`;
loom only ever runs on Linux here.

## Kani: arithmetic on untrusted input

Sizes, offsets and values from the network, files or the CLI go through checked math
(AGENTS.md). Kani proves, for every value of the bytes under test, that the math neither overflows
nor refuses valid input. The harness rule: build a valid input, or call the small function that
does the arithmetic, and make only the fields under test symbolic. Never push a whole symbolic
buffer through a parser and its UTF-8 checks, allocations and `format!` paths: it does not finish.

`cfg(kani)` and `cfg(loom)` are declared in the workspace's `unexpected_cfgs` check, so clippy
stays clean.

Install Kani at the pinned version; `cargo kani setup` downloads its own nightly toolchain and
solver bundle:

```bash
cargo install --locked "kani-verifier@$(scripts/ci/tools.sh version kani-verifier)" && cargo kani setup
```

## Not worth it here

- **Lean 4 projects** in general: a proof project with its own dependencies (Mathlib), in another
  language, that nobody maintains beside the code. Two exceptions the owner asked for, both in
  [provenance.md](verification/provenance.md): one core-Lean file for one design lemma, and the
  Aeneas proofs of `matching.rs`, kept from drifting by an e2e test on its hash.
- **Verus, Creusot, Prusti**: each needs its own toolchain or accepts only a subset of Rust, and
  Prusti has gone stale.
- **Miri where the `unsafe` is FFI or mmap**: it can't execute foreign calls. Miri stays on the
  boundary crates whose `unsafe` it can run ([unsafe-boundaries.md](unsafe-boundaries.md)).
