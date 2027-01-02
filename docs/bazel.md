# Bazel and grotz

A second way to build and test the workspace, next to Cargo. Bazel reuses the result of any
compile, lint or test whose inputs haven't changed, and [grotz](https://github.com/tinkworks/grotz), our
own build machine on Fly.io, shares those results between pull requests, main and your machine, and
runs the rest.

```bash
bazel test //...                    # every crate's unit tests, and the e2e suite
bazel test --config=clippy //...    # the same, plus clippy with warnings as errors
bazel test //crates/mek-core:unit    # one crate
```

`bazelisk` (or a `bazel` that reads `.bazelversion`) is the only thing to install.

## Using grotz

On the computer that makes grotz's tenants, which has the `grotz` command, run this once in each checkout, worktrees
included. The tenant is the repository:

```bash
mek grotz login                  # your own checkout
mek grotz login --client lane    # an agent's: reads the cache, uploads nothing it built itself
```

A tenant with an app of its own, made by grotz's `tenant.sh`, has its address and key in `~/.config/grotz/tenants` (or
`$GROTZ_TENANT_DIR`): name it with `--tenant <tenant>`.

A repository whose scripts give Bazel one file for every checkout on the computer names it with `--output FILE`; then
one login does for all of them.

It works in any repository whose `.bazelrc` has the `cache` and `rbe` configs below and imports `user.bazelrc`. It
asks no server, prints neither the address nor the key, and refuses where git doesn't ignore the file. Run it again
after the key is rotated. On a shared grotz each action must name the tenant too, in the property
`grotz-tenant` of the project's execution platform. Without it grotz refuses to run an action with `--config=rbe`, and to
store a result with `--config=cache`: grotz's README, "A key for each repository", has the platform. A tenant whose key mek derives (its `grotz` setting, [hosting.md](hosting.md)) has another
key than `tenant.sh` made: the command can't know, and `rotate-key` there would shut mek's own jobs out. A lane's read-only cache is a convention, not enforced: the key is the same, and
what runs on grotz with `--config=rbe` is stored there. Read-only tokens are
[#272](https://github.com/tinkworks/mek/issues/272)'s second phase.

Anywhere else, put grotz's address, key and name in `user.bazelrc` at the repository root by hand. Git ignores that file; never
commit any of them: whoever knows the address can wake the machine, and the key lets them build on it.
The last `<...>` says who is calling, so grotz's history shows it: `laptop`, `ci`, `lane` or `mek`.
Leave the `x-grotz-tenant` line out if the key isn't a repository's own, but that of a whole app.

```
build:cache --remote_cache=grpcs://<app>.fly.dev
build:cache --remote_header=x-grotz-tenant=<owner/repo>
build:cache --remote_header=x-grotz-key=<key>
build:cache --remote_header=x-grotz-client=tinkworks/mek/<laptop|ci|lane|mek>
build:rbe --remote_executor=grpcs://<app>.fly.dev
```

| Flag | What it does |
| --- | --- |
| `--config=cache` | Builds here, sharing results through grotz's cache |
| `--config=rbe` | Builds and tests on grotz's x86_64 Linux machine |
| `--config=fly` | The same as `rbe`, under the name grotz's README uses |

grotz sleeps after 10 minutes without a build, and the first call wakes it, which takes a few seconds.
It has one worker with 8 slots, so `--config=rbe` uses `--jobs=8`. A build waits through a deploy of
grotz (`--remote_retries`); when grotz is really gone, it takes about 2 minutes to say so.

CI is `.github/workflows/bazel.yml`: one `bazel` check on every pull request and every commit on main,
with the address and key in the repository secrets `GROTZ_APP` and `GROTZ_KEY`. It isn't part of the
required `ci` check. A run outside Fly pays $0.02 per GB it downloads from grotz, until CI runs on mek's
own machines ([#59](https://github.com/tinkworks/mek/issues/59)); `--remote_download_minimal` keeps that small.

Main keeps in GitHub's cache what Bazel fetches before it can start (the rules, the crates' sources, the Rust
toolchain), about 430 MB compressed, and every run starts from it. Bazel itself is downloaded and started meanwhile. rules_rust's second
Rust toolchain, which it runs only to work out the crates again, is kept by itself (276 MB): a run that changes `Cargo.lock`,
a `Cargo.toml`, `MODULE.bazel`, `.bazelversion` or a patch restores that too. Measured 2027-01-02 on GitHub's runners, five runs each, with everything already on grotz: from the
first step to the end of `bazel test --config=rbe --config=clippy //...` took a median 49.2 s before and 30.4 s with both. The job also hides the runner's Swift compiler, which a rule
nothing here uses asks about for 23 s.

Crates, rules and modules that aren't there Bazel gets through [muztazh](https://github.com/tinkworks/muztazh), our cache
of the public registries, with a token that `muztazh setup bazel` gets for the job, good for 6 hours. The Rust toolchain
comes from its own host. muztazh doesn't give out a version in its first 3 days, but for our own: a pull request that
needs one, as a security update of Dependabot's may, has a red `bazel` check until then. Pull requests from forks get no
token: there, and if muztazh is down when the job starts, Bazel asks the registries. If it goes down later, the check fails.

A pull request from a fork gets no secrets, so its `bazel` check builds on GitHub's runner without the
shared cache, and can't write to it.

## Is it faster?

The template measured it on its own tree: Bazel was faster for tests on a warm machine, slower for
lint, and took more memory and disk. Nothing has been measured here. Cargo is the required check,
and Bazel runs beside it.

## What it covers

Every workspace crate with its default features (plus `conformance` in `mek-jobs` and `mek-runs`): libraries, the
`mek` binary, unit tests, clippy and the e2e suite. Cargo is still the only one that covers:

- the license e2e test, which needs a git checkout;
- optional features and macOS;
- the deployed image. A Bazel-built `mek` reports version 0.0.0.

## Changing things

- **A dependency:** edit `Cargo.toml` as usual. Bazel reads `Cargo.toml` and `Cargo.lock`, so
  third-party crates need nothing else. A dependency on another workspace crate also goes in the
  crate's `BUILD.bazel`.
- **A new crate:** add its `Cargo.toml` to `MODULE.bazel`, a `BUILD.bazel` that calls
  `mek_library` (`bazel/crate.bzl`), and its `:repo_files` to the root `BUILD.bazel`.
- **The toolchain:** `MODULE.bazel` and `rust-toolchain.toml` name the same version.

The e2e test `bazel_names_every_crate_and_the_pinned_toolchain` fails when a crate or the toolchain
version is missing.

`MODULE.bazel.lock` isn't committed: it would change with every `Cargo.lock` update, and
`Cargo.lock` already pins the crates.
