# Development

The everyday commands are in the [README](../README.md#the-fast-loop) and
[AGENTS.md](../AGENTS.md#build--validate). This page covers what is behind them.

## Working in several worktrees

People and coding agents often work several branches at once, one git worktree each. Every
worktree builds into its own `target/`, over a gigabyte once the tests are built, and parallel
`cargo` runs compete for the same cores.

1. **One worktree per branch, one `target/` per worktree.** `make worktree NAME=<branch>` branches
   from `origin/main` (set `BASE` to change that) and puts the worktree under `../mek.worktrees/`
   (set `MEK_WORKTREES` to change that).
2. **Share registry dependencies with sccache.** `make tools`, then `export RUSTC_WRAPPER=sccache`.
   It can't cache incremental units, so it does not help our own crates.
3. **Reuse a finished worktree.** When a branch is merged,
   `make worktree NAME=<next-branch> REUSE=<finished>` checks the next branch out in the same
   directory, where `target/` is still warm.
4. **Run few whole-workspace gates at once.** Each `make ci` or `cargo t` uses every core, and
   several at once make test timeouts fire.
5. **Prune what grows.** `rm -rf target/*/incremental` in a worktree you are not editing.

Don't share one `CARGO_TARGET_DIR` across worktrees: cargo locks the whole directory, and the
crates of two worktrees overwrite each other. Don't hard-link one `target/` into another: cargo
rewrites some files in place.

### Baked paths

A binary that captures a path at compile time, with `env!("CARGO_MANIFEST_DIR")`, `file!()` or an
`OUT_DIR` path, keeps pointing at the checkout that built it. When a `target/` is reused in another
directory, a test then reads the other checkout's files, and can pass on files your branch changed.

So code that reads repository files resolves the path at run time:
`std::env::var_os("CARGO_MANIFEST_DIR")`, which cargo and nextest set. The e2e test
`no_compile_time_manifest_dir_outside_build_scripts` enforces it outside `build.rs`.

## MSRV

The minimum supported Rust version follows the pinned toolchain: `rust-version` in `Cargo.toml` is
`rust-toolchain.toml`'s `channel` without the patch, and `clippy.toml`'s `msrv` matches it (the e2e
test `msrv_matches_the_pinned_toolchain` fails when they drift). `ci/Dockerfile` and `MODULE.bazel`
name the toolchain too. Bump them together: Dependabot's `rust-toolchain` PR is the prompt to do
that, not something to merge alone.

## Lints

`[workspace.lints]` in `Cargo.toml` is the baseline: clippy `pedantic` at warn, with the noisy
lints allowed by name, and `allow_attributes_without_reason` denied. Silence a lint at the site
with `#[expect(lint, reason = "...")]`, which also warns once the suppression is no longer needed.
`clippy.toml` holds thresholds and `disallowed-methods`: `std::thread::sleep` and `Command::new`
need a reasoned `expect`. Rustdoc lints deny broken and private intra-doc links; CI builds the docs
with `-D warnings`.

## Tests on a loaded host

Unit tests use the fake `Clock` and `Sleeper` and never wait. Tests that need real threads,
processes or sockets follow [timing-tests.md](timing-tests.md); `make stress` runs the suite under
a CPU and fork burner, so load-only failures show up on purpose. CI does not retry a failed test. A
heavy test joins a nextest test group (`.config/nextest.toml`) with a reason; a slow test gets an
override with a reason, never a global timeout bump.

## Tests that need pgmig

Ignored in `cargo t`: `mek tool pgmig-lint`'s, as `pgmigLint()` runs it. CI's `rust` runs them with the pinned pgmig, and so does this:

```bash
PGMIG="$PWD/$(scripts/ci/pinned-binary.sh tinkworks/pgmig)" cargo nextest run -p mek --test e2e --run-ignored only -E 'test(/^mek_tool_pgmig_lint_/)'
```

## Property and model tests

Code whose correctness is a rule over every input, or over every sequence of actions, gets a
[tear](https://github.com/anomalyco/tear) test (`tear-pbt`, a dev-dependency) next to its unit
tests, in a `props` (properties) or `model` (action sequences) module:

- **Properties**: parsers and codecs round-trip and never panic on garbage (`mek-core`
  `paginator`), a computation is total over its whole input range (`retry`).
- **Model tests**: a generated sequence of actions and fake-clock jumps against the real type,
  checking after every step only the facts the type exposes, never a shadow re-implementation
  (`circuitbreaker`, `ratelimit`). Bias the generator toward edges: bursts, cancels mid-flight,
  exact boundaries, huge clock jumps. Use `.cover()` so a test fails if the generator never reaches
  the case it exists for.

Time comes only from `mek_core::clock::Fake`; no real sleeps. A failure prints the shrunk
counterexample and a replay line:

```bash
PBT_REPLAY=tpbt2_... cargo test -p mek-core circuitbreaker::tests::model
```

CI runs them at a fixed seed (`PBT_SEED` in `ci.yml`); `make props` runs 50,000 cases per property
at a random seed. A bug they find gets a named minimal regression test beside the fix. Local
failures are saved in `.tear-failures/` (ignored by git) and replayed first on the next run.

Past what a test can reach, [verification.md](verification.md) places the formal checks.

## Keeping `mek-core` splittable

`mek-core` stays cheap to split only while its top-level modules form a DAG. The unit test
`module_graph::top_level_modules_have_no_cycles` fails when a cycle forms. It reads any
`crate::name` or `super::name` text, comments included. To break a cycle, move the shared types it
needs into a small leaf module, so both sides depend on that instead of on each other.

## Cloud agents and fresh VMs

`scripts/cloud-env-setup.sh` takes a fresh Linux VM, container or cloud agent to CI's setup: the
system libraries, the pinned toolchain, every tool in `ci/tools.txt`, and warm caches.

```bash
scripts/cloud-env-setup.sh            # everything, then warm the caches
scripts/cloud-env-setup.sh --plan     # what it would install, at which versions
scripts/cloud-env-setup.sh --no-warm  # tools only
```

It's safe to re-run. A step that fails prints a warning and the rest still run; `--strict` exits 1
instead. `.devcontainer/devcontainer.json` runs it on create. When you bump a tool it downloads as
a tarball (cargo-binstall, shellcheck), add the new SHA-256 to `ci/tools.sha256`: the e2e test
`tool_pins_have_their_checksums` fails without it.

## Small VMs: low-disk mode

Low-disk mode builds without incremental output or debuginfo, runs fewer jobs, and checks free disk
before a build starts. `MEK_LOW_DISK=1` switches it on. Without the variable, `scripts/ci/ci-setup.sh host --prefix MEK_`
(the pinned ci-setup binary, `ci/tools.txt`) switches it on by itself when the disk holding `target/` has less than 20 GB free
(`MEK_LOW_DISK_FREE_GB`) or the host has less than 8 GB of RAM (`MEK_LOW_DISK_RAM_GB`);
`MEK_LOW_DISK=0` keeps it off.

```bash
scripts/check.sh                       # fmt check, clippy, deny, tests, in the mode when it applies
scripts/ci/ci-setup.sh host --prefix MEK_ status      # whether the mode is on, and why
eval "$(scripts/ci/ci-setup.sh host --prefix MEK_ env)" # the mode's variables in this shell, for plain cargo
scripts/ci/ci-setup.sh host --prefix MEK_ prune       # just the pruning
```
