# rustdoc()

The doc lints of a Rust workspace, for the crates a change reaches, with nothing rendered. It replaces two
`cargo doc --workspace --no-deps` passes with `RUSTDOCFLAGS="-D warnings"`, one with and one without
`--document-private-items` (auto-mobile-oss/simee's `scripts/check.sh`). The call is in
[design.md](design.md#what-a-pipeline-can-call); `mek tool rustdoc` is what the machine runs. For a laptop and pre-push, the same runner is `one-unit rustdoc <base>`
([tinkworks/one-unit#65](https://github.com/tinkworks/one-unit/pull/65)), which also finds the crates a change reaches.

```js
rustdoc({
  packages: p.reach.crates,   // plan({ reach: true }): the changed crates and the ones that use them
  profile: "ci",
  runs: [
    {},                       // the host
    { target: "aarch64-apple-darwin", noDefaultFeatures: true, cfg: ["simee_no_apple_sdk"], env: { LIBSQLITE3_SYS_USE_PKG_CONFIG: "1" } },
  ],
})
```

`cfg` reaches rustdoc, as `--cfg` in its flags, and the compiler (cargo's `rustflags`, which builds the dependencies' metadata), in
`rustdoc()` and in `docs()`: cargo gives `rustflags` to the compiler and never to rustdoc, so until 2026-12-20 an item behind such a
`cfg` was not read, and a broken link on it passed. The options of the call are every run's, and a run's own replace them. Each run is one `cargo doc --no-deps
--keep-going` for its target, so the host and the cross targets are one job, and one log that names each run.

## Why the old check is slow

`cargo doc` renders HTML. Every crate's rustdoc writes into one directory, `target/doc`, and takes an exclusive
lock on `target/doc/.lock` to merge its part of the shared search index and crate list. On simee's owner's Mac
the processes sat at 0 % CPU in `flock`, 1632 to 2056 s a pass (tinkworks/mek#340). The two passes also write the
same directory with other flags, and cargo keeps one fingerprint for a crate's docs, so each pass makes the other
stale: a warm run documents every crate twice.

Nobody reads the HTML. The check needs the lints.

## What it does

- **Nothing is rendered, so there is no lock.** cargo runs with `RUSTDOC` naming mek, which for each crate runs
  rustdoc with `--output-format json --emit=dep-info=<file>`: rustdoc resolves every link and checks every doc
  comment, so every lint runs, and it writes nothing but the dep-info. Both flags are unstable; the wrapper sets
  `RUSTC_BOOTSTRAP=1` on rustdoc alone, so cargo's own builds of the dependencies are the ones `cargo check` made.
- **Both lint sets, once.** Each crate is linted as cargo asked and again with `--document-private-items`, at the
  same time, and a diagnostic both report is printed once (the same lint at the same place, whichever pass worded
  it; the first pass's words stay). The log is rustc's own format, as `cargo doc` prints it, with cargo's `could not
  document `crate``, and the run's label, `the host target` or the target's name, above it.
- **Only the crates named.** `packages` is `-p` for each; none is the workspace. With `plan({ reach: true })` that is
  the crates a change reaches. It takes up to 512, and refuses more rather than check some of them.
- **Reuse.** A crate that passed is recorded in `<target dir>/mek-rustdoc/`, one record for each crate and set of rustdoc's
  arguments (the target, features, `--cfg`s and lints, but not where cargo writes or looks), so the host's and a target's are
  both kept and a new state replaces the old one: nothing piles up. A record answers while its state is the one now: the
  toolchain, mek's version, those arguments, the bytes of each dependency's metadata and of every file of the package (below),
  and every file and environment variable rustdoc read (its dep-info) as they were. cargo looks at mtimes, so a fresh checkout
  makes it document every crate again; this looks at what the files hold. A crate with an error is never recorded, nor is one
  with a file that was written while rustdoc ran.
- **A package's files.** rustdoc's dep-info names the files it read, and not one that a proc macro reads on its own (`cargo check`
  misses it too), so a change to such a file kept the old pass. So any change to any file of the package runs rustdoc again for
  that package, and the owner accepts the reruns (2026-12-20). The files are the ones cargo and git say a package has: below the
  directory of its `Cargo.toml` (`CARGO_MANIFEST_DIR`), those git tracks and those it doesn't track and wouldn't ignore (`git
  ls-files --cached --others --exclude-standard`), the ones deleted from the tree not included; with no git repository to ask, every file but
  `.git` and the package's own `target/`, so more than git would count. Never the cargo target directory, nor the files of a nested package,
  a directory below it with a `Cargo.toml` of its own, as cargo has it: those are that package's. A `CACHEDIR.TAG` above the package
  is not the target directory's (cargo adds none to a directory that existed), so a tag at the workspace root excludes nothing.
  git's list is used when it names the package's `Cargo.toml` (an empty one is a directory an outer repository ignores: the walk
  is used); a submodule's files are walked.
- **One rule for what can't be listed.** Every entry of the package is listed and hashed file by file, or no record is kept
  and the crate is linted again each time. A regular file is its bytes. A symlink is its own text, the path it resolves to
  and what it leads to: a file's bytes (a file outside the package too), or, for a directory, a path inside the package whose every
  file is in the list above, so a link to a nested package's directory, an ignored one, the target's, or out of the package, is
  not recorded. A dangling link or a loop is its text and nothing else: it holds nothing to read. A pipe, a device, a socket, a link
  to one (`/dev/zero`), a file that can't be read, or a list without the package's own `Cargo.toml`: not recorded; none is
  opened, so none can hang the job. A record is also refused when a file of the package, or a link's own time, is newer than the start
  of the run.
- **Only a record answers for a crate, never cargo's freshness.** cargo calls a crate fresh when the mtimes in its
  directory and `RUSTDOCFLAGS` are those of the last `cargo doc` in that target directory. It doesn't look at which
  program `RUSTDOC` named, so after `docs()` it would start no rustdoc and the private items would go unread; and it
  doesn't see a change to a file outside the crate that its docs include. So each run passes a flag with an id of its
  own, which the wrapper takes out: every crate reaches the wrapper, whatever ran there before, and is linted or
  answered from its record. cargo keeps one fingerprint per crate and overwrites it, so nothing piles up, and the
  dependencies' metadata isn't built again. A `docs()` after it renders its pages as always, since its flags differ.

## Which pass reports what

Measured 2026-12-19 on rustc 1.100.1, `rustdoc` on one crate for each lint with one defect in it (`RUSTDOC_DEFECTS`
in `apps/mek/tests/e2e.rs`; `rustdoc -W help` lists the lints), once plain and once with `--document-private-items`:

| lint | plain | with private items |
| --- | --- | --- |
| `rustdoc::bare_urls`, `broken_footnote`, `broken_intra_doc_links`, `invalid_codeblock_attributes`, `invalid_html_tags`, `invalid_markdown_table`, `invalid_rust_codeblocks`, `redundant_explicit_links`, `unused_footnote_definition` | reported | reported |
| `rustdoc::missing_crate_level_docs`, `private_doc_tests`, `unescaped_backticks` (off unless the crate warns for them) | reported | reported |
| `rustdoc::private_intra_doc_links` | reported | reported (its note differs) |
| any of the above in the docs of a private item | not reported | reported |
| `rustdoc::missing_doc_code_examples` | unstable: stable rustdoc says `unknown lint` | same |

So the issue's premise that `private_intra_doc_links` fires only without `--document-private-items` does not hold on
this toolchain: it fires in both, and the second pass is the first plus the private items. One pass with private
items would give the same set here. It is not enough to rely on: whether the first is a subset of the second is
rustdoc's, and it changes between releases. Both are run, and the cost is small (below), so the answer is exactly
the union of the two passes the repository runs today on any toolchain.

## Measured

Where: a 4-CPU, 3.8 GB cloud VM with no swap, `-j 4`, `CARGO_INCREMENTAL=0`, Linux x86-64, rustc 1.99.1 (simee's
`rust-toolchain.toml`). What: auto-mobile-oss/simee at 4e5dbd7, 53 workspace packages, `cargo doc --locked
--offline --workspace --no-deps` with `RUSTDOCFLAGS="-D warnings"`, then the same with `--document-private-items`
("old", the two passes together), against `mek tool rustdoc` of one run over the same packages ("new"). Cold is
`rm -rf target` first and includes the build of the dependencies' metadata, which both have to do. Warm is the same
command again with nothing changed. The old and the new each have a target directory of their own. Seconds, wall clock.

| scenario | old: the two `cargo doc` passes (3 runs, seconds) | new: `mek tool rustdoc` (3 runs, seconds) |
| --- | --- | --- |
| cold, host | 199.7, 206.0, 205.5 (each pass 85 to 88, and 112 to 121) | 80.2, 77.2, 79.8 |
| warm, nothing changed | 405.6, 621.2, 861.3 | 2.6, 1.9, 1.8 |
| one crate changed (`simee-aap`, which nothing uses): old documents the workspace again, new `-p simee-aap` | 1054.1, 1290.5, 1866.3 | 5.6, 0.8, 0.8 |
| one crate and the 5 that use it (`simee-rtc`): new `-p` those 6 | the workspace again, as above | 17.5, 17.9, 17.8 |
| cold, `aarch64-apple-darwin --no-default-features` with the `--cfg` (1 run) | 218.6 (87.5 and 131.1) | 77.9 (warm, 1.9) |

The new check's cold time is the build of the dependencies' metadata that the old check also does, so most of the
difference cold is rustdoc rendering the HTML twice. Warm, the old check renders every crate twice again, because each
pass makes the other's output stale; the new one reads its records. The old check got slower from run to run (warm
406, 621, 861 s), and so did the VM: the same cold new run took 79.8 s before the old runs and 105.9 s after them, so
how much of that growth is the old command's I can't say. On the owner's Mac the same pass took 1632 to 2056 s, mostly
in `flock`: this VM has 4 CPUs and the lock matters less with fewer crates running at once, so the gain on a larger
machine is likely higher than here. That is not measured, and nor is CI's runner.

Same diagnostics: on one simee crate given a broken link, a bare URL and a broken link and an unclosed tag in a
private item, the old passes' errors and the new check's are the same 4 diagnostics at the same places (2026-12-19).

Commands, in `/tmp/simee` with simee at 4e5dbd7 and `CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=4`: old,
`RUSTDOCFLAGS="-D warnings" cargo doc --locked --offline --workspace --no-deps`, then the same with
`--document-private-items`; new, `mek tool rustdoc --run '{"label":"host","argv":["cargo","doc","--locked","--offline","--no-deps","--keep-going","--workspace"],"env":{}}'`
(what the `rustdoc()` call makes of `rustdoc({})`).

### With `cfg` and the package's files

Where: the same VM, rustc 1.99.1 (simee's `rust-toolchain.toml`), `-j 3`, `CARGO_INCREMENTAL=0`, each run on a target directory of its
own, 2026-12-20. What: auto-mobile-oss/simee at 185b82a, as `mek/pull-request.js` calls `docs({ when: rust, ...mac })` (the target
`aarch64-apple-darwin`, no default features, `--cfg simee_no_apple_sdk`, `--profile ci`), with `--keep-going` added so every error would
show. Seconds, wall clock, one run each (so a difference of a few seconds is noise):

| run | before: `RUSTDOCFLAGS="-D warnings"` | after: `RUSTDOCFLAGS="-D warnings --cfg simee_no_apple_sdk"` |
| --- | --- | --- |
| cold `cargo doc` | 107 (cargo's "Finished in 1m 47s") | 103.7 |
| errors | 0 | 0: no link turns red |

`mek tool rustdoc` with the same run and the `cfg` (as `rustdoc({ ...mac })` would make it, mek's debug build): cold 84.3 s; warm,
nothing changed, 2.9 and 2.5 s (the package files of 53 packages listed and hashed each time); one untracked file added to one
crate, 2.6 s. Command: `mek tool rustdoc --run '{"label":"mac","argv":["cargo","doc","--locked","--offline","--no-deps","--keep-going","--workspace","--no-default-features","--profile","ci","--target","aarch64-apple-darwin","--config","target.aarch64-apple-darwin.rustflags=[\"--cfg\",\"simee_no_apple_sdk\"]"],"env":{"LIBSQLITE3_SYS_USE_PKG_CONFIG":"1"},"cfg":["simee_no_apple_sdk"]}'`.

## What it does not do

- A file outside the package, a nested package's file or an ignored file that a proc macro reads without declaring it still
  keeps the old pass when it is reached by its path (`../x`, `inner/x`): only the package's own files (above) are looked at. A
  symlink to one is the exception, which is not recorded.
- It lints a crate again for a change to any of its package's files, so a change to a README or to test data that the docs never
  read runs rustdoc for that crate too: that is the price of not trusting dep-info alone.
- It checks no doc test and no HTML: nothing is rendered, and doc tests are `cargo test --doc`, which no function of
  mek runs.
- Both flags it relies on are rustdoc's unstable ones. A toolchain that drops `--output-format json` or
  `--emit=dep-info` fails with rustdoc's own message, and the `rustdoc()` call fails; `docs()` still works.
- `[lints.rustdoc]` in a manifest apply as they always did: cargo passes them to rustdoc. rustdoc's flags are `-D
  warnings` and nothing else, as `docs()` has them, so a `build.rustdocflags` in the repository's cargo config is not
  read.
