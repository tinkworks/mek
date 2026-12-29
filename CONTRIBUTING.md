# Contributing

[AGENTS.md](AGENTS.md) holds the working rules and the project map; this file says where each step
of a change is described, without repeating it.

## Set up

- Toolchain: `rust-toolchain.toml` (rustup installs it on first `cargo` use).
- Tools at CI's versions: `make tools` (versions in `ci/tools.txt`).
- Go, any version from 1.19: the tests of `goFormat` and `goTest` run it, and fail without it.
- Several branches at once: `make worktree NAME=<branch>` ([docs/development.md](docs/development.md)).

## The loop

`cargo c` → `cargo t` → `cargo lint` while you work (`make watch` re-checks on save). Before you
push, run what CI runs: `make ci`. CI's layout, and what to do when main is red:
[docs/ci.md](docs/ci.md). A TLA+ spec, a loom-tested module or a Kani harness you touched:
`scripts/verify.sh` ([docs/verification.md](docs/verification.md)).

## Rules a change has to follow

- Dependencies: root `[workspace.dependencies]`, `default-features = false`, only the features
  used, one version of every crate, no `aws-lc-rs` ([AGENTS.md](AGENTS.md#working-rules),
  `deny.toml`).
- What a route shows without a secret is public: the deployed service has no login yet
  ([AGENTS.md](AGENTS.md#working-rules)).
- Time and sleeps go through `Clock` and `Sleeper`; tests never wait on wall time.
- No `unsafe` outside the boundary crates ([docs/unsafe-boundaries.md](docs/unsafe-boundaries.md)).
- Line coverage only goes up (`COVERAGE_FLOOR` in the `Makefile`).

## Issues and pull requests

Open an issue with a form (bug or feature). A feature issue says why, the steps, and when it's
done; the PR template asks how you checked that.

A security problem doesn't go in an issue: use "Report a vulnerability" on the repository's Security
tab, which only the maintainers can read.

By contributing you agree that your contribution is licensed under FSL-1.1-ALv2, as in
the [README](README.md#license).
