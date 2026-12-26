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

Put grotz's address, key and name in `user.bazelrc` at the repository root. Git ignores that file; never
commit any of them: whoever knows the address can wake the machine, and the key lets them build on it.
The last `<...>` says who is calling, so grotz's history shows it: `laptop`, `ci`, `lane` or `mek`.

```
build:cache --remote_cache=grpcs://<app>.fly.dev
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
It has one worker with 8 slots, so `--config=rbe` uses `--jobs=8`.

CI is `.github/workflows/bazel.yml`: one `bazel` check on every pull request and every commit on main,
with the address and key in the repository secrets `GROTZ_APP` and `GROTZ_KEY`. It isn't part of the
required `ci` check. A run outside Fly pays $0.02 per GB it downloads from grotz, until CI runs on mek's
own machines ([#59](https://github.com/tinkworks/mek/issues/59)); `--remote_download_minimal` keeps that small.

Between runs it keeps in GitHub's cache what Bazel fetches before it can start (the rules, the crates' sources, the
Rust toolchain), about 700 MB, and it hides the runner's Swift compiler, which a rule nothing here uses asks about for
23 s. In tinkworks/rust-build that took the job from 84 s to 27 s when little had changed (2026-12-26).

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
