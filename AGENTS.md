# mek

A self-hosted CI service: a GitHub App backend that decides which checks a change needs, reuses
earlier results and runs the rest on machines it starts. Steps 1 to 3 below exist, and of step 2 only
the functions that need no machine (`plan`, `lockRules`, `repoRules`, `provenance`), from the
[rust-build template](docs/template.md). How it is hosted: [docs/hosting.md](docs/hosting.md).

## Next

In this order, as [docs/design.md](docs/design.md) explains; its "Decided" list is the owner's:

1. One check, no machine: a webhook whose signature is checked before its body is parsed, the two
   versions of `Cargo.lock` from GitHub's API, lock-rules as a crate, and its answer posted as a check
   by the GitHub App. No pipeline and no database. Built: `crates/mek-github`.
2. Pipelines in psychoscript, with the functions that need no machine. Built: a repository's
   `mek/pull-request.js` runs on each pull request, on the files as they would be after the merge, and
   its run and jobs are in `crates/mek-runs` (in memory without a database, in Postgres with one),
   which `crates/mek-github` now uses, with the functions named above. The job queue asks
   Postgres nothing while idle; the live hour on Neon is still to measure (docs/hosting.md).
3. Result reuse: answer from an earlier result when the inputs are the same. Built: `pipeline.rs`
   names a job's inputs (docs/design.md); `crates/mek-runs` reuses a passed answer.
4. The runner interface, with Fly Machines first, small enough to add another provider. A fork never
   gets a machine. mek enforces its limit of $25 a month, its own server included: at the limit it
   is to start the repository's `ci.yml` on GitHub's runners instead (today the job has no answer). An
   owner's budget can be a warning instead (`owner=cents:warn`): jobs go on past it and the check says so.
5. The functions that need a machine, beside rust-build's `ci.yml` until both always agree.
6. The Rune interface, desktop and browser.

The GitHub milestones 1 to 7 hold the issues for these steps and for the owner's decisions of 2026-12-13
in docs/design.md: red main, agents and review, the local daemon, and the forge.

## Working rules

- Work on a branch and open a pull request: it squash-merges once the `ci` check is green and
  the review has no blocking finding. Never push to `main`: a push there deploys.
- The repository and the service are public. Never commit, print or log a secret; the service's are
  Fly secrets (docs/hosting.md). No private names, paths or emails in a file or a commit.
- A public route (`router` in `mek-server/src/api.rs`) shows nothing internal and does nothing for a
  stranger: one that needs a secret checks it first and refuses when it isn't set. Metrics and
  probes go on `internal_router`.
- A secret has no default in the source. Without one, or with a malformed one, `mek serve` leaves off
  what needs it and logs the variable's name. It doesn't refuse to start: a failed deploy takes mek down.
- Nothing asks the database on a timer while mek is idle: that keeps Neon awake (docs/hosting.md).
- CI runs strangers' pull requests: no secret, no environment, no `pull_request_target`.
- New dependencies go in root `[workspace.dependencies]` with `default-features = false` and only
  the features used; crates reference them with `{ workspace = true }`. Never add a crate that
  pulls `aws-lc-rs`/`aws-lc-sys` — TLS stays on `ring` (`cargo tree -i aws-lc-rs` must fail).
- One version of every crate (`deny.toml`). If a bump would duplicate a crate a framework also uses,
  match the framework's version and add a Dependabot `ignore`. A `skip` in `deny.toml` only for
  duplicates we can't control, with a reason.
- Time goes through `mek_core::clock::Clock`, sleeps in retry through `Sleeper`: tests use fakes,
  never real waits.
- Tests that need real threads, sockets or processes follow `docs/timing-tests.md`: wait on the
  event (`mek_core::wait::until`), with wall time only as a generous cap. Retries stay off.
- Keep integration tests in `apps/mek/tests/e2e.rs` (one binary). Prefer unit tests in-module.
- Parsers, codecs and state machines get tear property or model tests (`props`/`model` modules,
  fake clock only); a bug they find gets a named regression test (docs/development.md).
  TLA+, loom, Kani: docs/verification.md.
- Data-layer behavior is checked against the real server, not only the fake: write the test once
  as `*_on_test_backend`, opening its store through `test_database()`. Passing on the fake but
  failing on Postgres is a bug.
- A migration must leave the version before it working: deploys roll back, migrations don't.
- Tests leave nothing behind and read nothing from the host. Files go in an
  `mek_testkit::Scratch`; a child that may start its own uses `mek_testkit::spawn_group`. CI runs
  tests under `scripts/leak-check.sh`.
- Platform code: gate the glue, never the logic (pattern: `mek_tls::keyfile`).
- Sizes from outside (network, files, CLI) use checked math: a module that parses them sets
  `#![deny(clippy::arithmetic_side_effects)]` and uses `checked_*`/`try_from`.
- Line coverage has a floor (`COVERAGE_FLOOR`, `make coverage`): raise it, never lower it.
- No `unsafe` outside the crates in "Unsafe boundaries" below (`scripts/check-unsafe.sh`).
- A number in a doc was measured: say when, where and with which command.
- App actions and `mek` commands match 1:1 (mek-ux).

## Layout

Parallel PRs conflict on shared append points and long lines, not on code:

- One item per line, sorted where order doesn't matter. No length-typed arrays (`[T; N]`) for
  registries.
- A new entry goes in its own file where the tool allows it: migrations in
  `crates/mek-db/migrations/`, a subcommand in `apps/mek/src/cmd/`.
- Tables that mirror code are checked against it: the README's command and route tables (e2e).

## CI and deploys

Three jobs: `rust`, `policy` and the required `ci`. Add a step, not a job: each Rust job compiles
the workspace again. What was cut is in docs/ci.md. When CI passes on main, `deploy.yml` deploys that
commit to Fly.

## Build & validate

```bash
cargo c                      # check --all-targets
cargo t                      # nextest; data layer on pgmem
cargo lint                   # clippy --all-targets -D warnings
cargo fmt --all
cargo deny check             # dependency policy (make tools installs it)
scripts/prepush.sh           # CI's commands for what changed (hook: make hooks)
# On real servers: MEK_TEST_DATABASE_URL and MEK_TEST_VALKEY_URL set, as CI's `rust` does
cargo nextest run -p mek --features postgres,valkey --test e2e -E 'test(/postgres|valkey|on_test_backend/)'
```

After any change: `cargo c && cargo lint && cargo t`. Before pushing: `scripts/prepush.sh`.

To check only the crates a change touches ([one-unit](https://github.com/tinkworks/one-unit) 0.2.0,
`cargo binstall one-unit@0.2.0`):

```bash
one-unit affected origin/main --ignore docs --ignore README.md --ignore AGENTS.md
one-unit test <crate>::<target> <test name> --range <last green sha>..<red sha>  # which commit broke it
```

- Exit 125 means "can't tell", never "passed": a change to `Cargo.lock` or to a file outside every crate.
- It tests the changed crates and lints the crates that use them. CI still runs everything.
- It runs `cargo test`, not nextest.
- Don't ignore `scripts/` or `.github/`: tests of `mek` and `mek-classify` read them.
- It doesn't lint with `--all-features`; `scripts/prepush.sh` does.

## Unsafe boundaries

The only paths that may use `unsafe`; a new one: docs/unsafe-boundaries.md.

- `app`: the shim `#[rune::split]` generates.

## Map

- `app` — the app in Rune, web and desktop; served under `/app/`.
- `apps/mek` — CLI; one module per subcommand under `src/cmd/`. `serve` is what Fly runs.
- `crates/mek-accounts` — accounts (docs/accounts.md).
- `crates/mek-classify` — which CI jobs a change needs (`ci-verdict.toml`), per-job inputs, audit of files tests read (`ci/runtime-reads.txt`).
- `crates/mek-cli` — `mek run`, `pr`, `mcp` and `hook` (signed edit records for provenance): one table of operations, the GitHub backend, limits on what agents change, tokens, text from strangers.
- `crates/mek-client` — `HttpClient` (custom TCP+TLS connector, ALPN h2), `loadgen`.
- `crates/mek-core` — clock, idgen, random, retry, circuitbreaker, ratelimit, kv, eventbus, paginator, stats, wait.
- `crates/mek-db` — Postgres pool + TLS (feature `postgres`), migrations, `ValkeyCache` (feature `valkey`).
- `crates/mek-fake` — the twin.
- `crates/mek-git` — git mirrors (#51).
- `crates/mek-github` — the GitHub App: webhook, API calls, the check on `Cargo.lock`, a repository's pipeline (`mek/pull-request.js`, on the merged files) with one check, `mek`, listing the jobs, main's Actions runs, a fake GitHub.
- `crates/mek-jobs` — background jobs: `MemStore`, `PgStore` (feature `postgres`), `Runner`, the `Store` contract suite.
- `crates/mek-machines` — machines for jobs within the $25 limit.
- `crates/mek-provenance` — which lines of a push an agent wrote: signed edit records, an RFC 9162 log, the replay that labels lines (docs/verification/provenance.md).
- `crates/mek-runs` — runs of pipelines and their jobs, who may reuse whose answer, main's Actions runs; in memory or Postgres, with a crash model.
- `crates/mek-ux` — the app's surfaces and actions as data.
- `crates/mek-settings` — settings: a server default, values stored for a tenant and a repository with an audit log, `Mek-*` trailers (docs/settings.md); the action log, undo, irreversible exceptions.
- `crates/mek-server` — axum routers, public and internal (`api.rs`), the static page, serve loop, probes.
- `crates/mek-telemetry` — logs, OpenTelemetry (feature `otel`), Prometheus metrics.
- `crates/mek-testkit` — test support (dev-dependency only): `Scratch`, `spawn_group`.
- `crates/mek-tls` — rustls (ring) configs, self-signed certs, key file permissions.
- `docs/cli.md` — the CLI and its MCP server: decided and proposed.
- `fly.toml`, `.github/workflows/deploy.yml` — hosting (docs/hosting.md).
