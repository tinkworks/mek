# CI

CI is four jobs in one workflow, `ci.yml`, for pull requests and pushes to main. `lint` runs beside `rust`
because they share only the dependencies, which a cache has: clippy and docs check mek's crates, and the tests compile
them anyway. `rust` runs on two runners at once, each with half of the tests (nextest's `--partition`). Each compiles
mek's crates, which costs a second runner's time and no waiting. A test is in the same half until its name changes. What
isn't split is a step of one half. A new test needs no job and no step.

| Job | What |
| --- | --- |
| `rust` | in two halves: every test, the app's (`app/`) among them, and the data-layer tests on Postgres 17 and Valkey 8 |
| `lint` | rustfmt, clippy (default and all features), docs |
| `policy` | what compiles nothing: workflows, shell scripts, spelling, links, `unsafe`, `repo-rules.toml`, new migrations ([below](#migrations)), `cargo deny` (with RustSec advisories), `cargo shear`, tlala on the TLA+ specs and the core-Lean proof |
| `ci` | red unless each check the plan needs passed (`ci-verdict result`). The one check to require |

`deploy.yml` adds one job after CI passes on main ([hosting.md](hosting.md)). `bazel.yml` runs tests and clippy
on grotz as a second, optional check, outside the required `ci` ([bazel.md](bazel.md)).

The repository is public, so CI runs strangers' code. It has a read-only token and no secret, and
only a push to main writes a cache.

A pull request runs only the steps its files can affect: [ci-verdict](https://github.com/tinkworks/ci-verdict)
decides from `ci-verdict.toml` as each job's first step (`scripts/ci/verdict.sh plan`), so a docs-only
change still reports green. The job ids are the names of its checks, and `lint` counts as a part of `rust`; `tla` and `migrations` are steps
of `policy`, `loom` of `rust`. The config is strict: a change to a file that no rule covers fails, and names the
file. `mek-classify` reads the same file, and its tests fail when a tracked file has no rule or when a
test reads a file whose change would skip that test. Main runs everything, and the crash model of the runs (`mek-runs`) on Postgres for
twelve seeds instead of one, which takes about 12 seconds more (`MEK_TEST_LONG`). Pushes to main coalesce: while a run goes, the newest
push waits and replaces an older waiting one.

The `*_on_test_backend` tests run three ways: on the in-memory fakes without feature `postgres`; with
it (`cargo t`, and the `rust` job's `Tests` step), on an embedded [pgmem](https://github.com/tinkworks/pgmem)
server, so the Postgres stores' SQL runs without Docker; and on a real server when
`MEK_TEST_DATABASE_URL` is set; where a fake exists it runs always, and the database as well.
pgmem is a model, not Postgres: what passes on it still has to pass on Postgres 17, which the `rust` job runs too. Since pgmem
0.2.2 its `pg_stat_activity` shows sessions that wait on a lock, so the tests that wait for that run on both.

[nagz](https://github.com/tinkworks/nagz), the clippy-parity linter, has no step here: the `mek` check already runs
it on each pull request (`mek/pull-request.js`), and the `lint` job's clippy, on pull requests and on main, covers its lints
and more. Before a push `scripts/prepush.sh` runs the release that `ci/tools.txt` pins, on what the change adds, right
before clippy; it is advisory there and never stops the push.

## What was cut

The template runs these; mek doesn't. The right column is how to do it by hand.

| Cut | Why | By hand |
| --- | --- | --- |
| `Release`, `Changelog`, the `semver` job | nothing is published | |
| `App broker`, `CI tick` | they serve the template's own automation | |
| `Template`, `Strip` | they test the template itself | |
| `Hosts` (macOS, Windows), `i686`, cross-target clippy | mek runs on x86_64 Linux only | `scripts/cross-clippy.sh <target>` |
| `Web` and the browser tests | there is no web app | |
| `integration` on Postgres 15, 16 and 18 | Neon runs one major; `rust` has 17 | `MEK_TEST_DATABASE_URL=... cargo t` |
| `features` (each feature alone) | two feature sets are built: the default and all | |
| `coverage` | a second full build | `make coverage` |
| `build` | the deploy builds the image | `make docker-dev` |
| `Properties` (nightly) | nobody watches a nightly run here yet | `make props`, `scripts/verify.sh tla-all` |
| `Stress` (weekly) | the same | `make stress` |
| `Reads` (strace after each merge) | a second test run | `mek-classify trace --help` |
| `Audit` (daily) | `cargo deny` checks advisories on every run, and Dependabot alerts cover the quiet days | `cargo deny check advisories` |
| `Devup` | tests the local compose stack | `mek devup up` |
| `Interaction limits` | it needs a token with admin rights | the repository's Settings, Moderation options |
| Kani | no crate has harnesses, and no job would run them | `scripts/verify.sh kani` |
| Self-hosted runners | mek has none | |

## Migrations

`scripts/ci/migrations.sh` checks each migration a change adds or edits with
[pgmig](https://github.com/tinkworks/pgmig), on the Postgres model in its binary; mek still applies its
migrations itself, and pgmig is no dependency. It fails when:

- the up or the down doesn't apply, or the down doesn't give back the schema from before the up: it
  prints what is still missing. The tests' round trip only sees that everything is gone at the end;
- the up can break the version before it (AGENTS.md): it drops or renames a table, a column, a view, a
  function or a sequence, changes a column's type, makes a column required, or adds a required one
  without a default. It also may not drop a primary key or a unique index or constraint, which
  `ON CONFLICT` needs, nor an identity or a default, even of a column that can be null: the version before
  would write a null there. Where that is safe, say why in the up:
  `-- breaks the version before: <why it is safe>`;
- a new migration's number isn't above every merged one's: databases past it would skip it;
- a merged up makes another schema than it did: databases already past it never run it again.
  Rewording its comments is fine.

What it doesn't see, with pgmig 0.2.1:

- triggers, policies, row security, grants and rows: a down that leaves one passes, and so does a merged
  up edited to change only those;
- a lock that blocks a busy table, such as a plain `CREATE INDEX`: pgmig has no lock rules yet;
- `CREATE INDEX CONCURRENTLY` beside another statement: Postgres refuses it, as mek sends a file in one
  go, so the `rust` job's tests on Postgres catch it. pgmig's `migrate validate` would refuse it in a file of
  its own too, where it works;
- a new `CHECK` or unique index that the version before, or the rows already there, don't meet.

`migrate lint` isn't used here (`pgmigLint()` is it, for a pipeline: [design.md](design.md#are-a-changes-migrations-safe)): of the rules above it has only the dropped table, the
number and the edited up, where it refuses a reworded comment too, and it took 26 s for one
new migration where `schema diff` took 3 s. The whole script took 6 s for one migration, and 100 s of CPU time for all 32
(`scripts/ci/migrations.sh --all`), which all pass: on an Apple silicon Mac, 2026-12-29, pgmig 0.2.1.

## Main is red

When a push to main is red, the `ci` job's summary lists the merges since the last green push and the
commands that find the one that broke it (ci-verdict's `red-main`). They start `ci.yml` with its `job`, `ref`
and `test` inputs: one job at one commit. `test` is
a nextest filter. Such a run's last job is named `partial`, not `ci`, so that it never passes for the required check;
the run's conclusion is the job's. When both halves of `rust` failed, as after a merge that doesn't compile, the summary
has no such list yet ([ci-verdict#154](https://github.com/tinkworks/ci-verdict/issues/154)), and mek's own search below still runs.

mek runs the same search by itself ([hosting.md](hosting.md)): it starts the failed job at the middle merge, goes on
from each result, and posts the check `mek: red main` on the red commit with the merge that broke it and each
run linked. Then it opens one issue with the evidence, labeled `mek: red main`, and adds each later red run to it. Its
runs are named `mek bisect ...`. Fix forward on a branch. A red main deploys nothing, and
neither does a run of the bisect.

## Caches

`rust` and `lint` start with [ci-setup](https://github.com/tinkworks/ci-setup), which fetches the code, the toolchain and
the dependencies at the same time. If a cache fails, it warns and the job goes on without it.

Only a push to main saves, after everything passed, and only what ci-setup didn't find:

- **The toolchain**, keyed on `rust-toolchain.toml`.
- **What Bazel fetches** ([bazel.md](bazel.md)): `contents` and `content_addressable` in `~/.cache/bazel-repos` and `MODULE.bazel.lock`,
  about 430 MB, keyed on `.bazelversion`, `MODULE.bazel`, `Cargo.lock`, every `Cargo.toml` and Bazel's patches; and
  rules_rust's second toolchain, `~/.cache/bazel-host-rust`, 276 MB, keyed on the first two. `bazel.yml` saves both.
- **The dependencies**, keyed on `rust-toolchain.toml`, `Cargo.lock`, every `Cargo.toml` and
  `.cargo/config.toml`. When one of them changes, but not the toolchain, a run starts from the nearest entry,
  and main saves a new one, for each of the two jobs (the first half of `rust`). mek's own crates are cleaned out first: they change with every merge.

The app is a workspace of its own that builds into the same `target/`, so the `rust` entry has its dependencies too. Its
`app/Cargo.lock` is not in the key: after a change to it alone, each run builds what changed until a new entry is saved.

A new entry keeps the crates that the last one had, so it grows until the toolchain changes
([ci-setup#17](https://github.com/tinkworks/ci-setup/issues/17)). To start over, delete the entries:

```bash
gh cache list --key deps- --json id --jq '.[].id' | xargs -n1 gh cache delete
```

Dependabot doesn't propose ci-setup's updates: a release's tag still runs the release before it. Pin the
commit after it by hand.

## A broken target dir

An odd build failure is often a broken cache, not broken code. `scripts/ci/ci-setup.sh recover -- <command>`
runs a cargo step, matches a failure's stderr against the table, applies that row's fix once, says
what it did, and retries once. Locally: `scripts/ci/ci-setup.sh recover -- cargo clippy --all-targets`.

| Signature | Fix | Retry |
| --- | --- | --- |
| `E0460` "found possibly newer version of crate", `E0786` invalid metadata | `cargo clean -p` each crate named | once |
| an ICE or panic mentioning `rustc_incremental` or the dep graph | delete every profile's `incremental/` | once |
| `E0463` can't find crate for `core`/`std` | none: `rustup target add <triple>` is missing | never |
| rustdoc "invalid template", a `trait.impl` file, or a failure to modify `doc/` | delete the `doc` directories | once |
| "No space left on device" | prune every `incremental/` | only if that freed space |
| "Blocking waiting for file lock" | none: report who holds the lock | never |

Anything else, an ordinary compile error or a failing test, fails as it would have.

`mek job` does the same for the first two rows, and for a link that misses a symbol named `<name>.llvm.<number>` (a
crate's object files are from two builds, which a job cancelled as it compiled can leave), where it builds incrementally in a target directory it keeps
([machines.md](machines.md#warm-slots)): it deletes every `incremental/` and the
fingerprints of the crates named, and runs the command once more. When a build filled its slot's volume
([machines.md](machines.md#warm-slots)) it deletes all of `target/`, for a `bazel` job the output base too when that isn't
room enough, and runs the command once more from cold.
For a `bazel` job that lost a file its slot's output base remembers, it deletes the output base, fetches again and runs
the command once more.

This repository's `ci.yml` sets `CARGO_INCREMENTAL=0`: its jobs all run on GitHub's hosted runners, from a restored
cache.

## Tool versions

Every tool CI installs is pinned in `ci/tools.txt`, which `make tools` and `scripts/lint.sh` use
too. Bump by editing the line. Actions are pinned by commit; Dependabot proposes updates monthly.
