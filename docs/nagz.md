# nagz: a clippy replacement, as a standalone tool

Research for [#353](https://github.com/tinkworks/mek/issues/353), part of the epic
[#351](https://github.com/tinkworks/mek/issues/351): owner budget, CI lint in 60 s or less, preferably 1 s.
Measured on 2026-12-19 on simee at `main` (1807 Rust files by the issue's count; the tool below reads 1624 of them
as the workspace's own, see [the prototype](#the-prototype)), toolchain 1.99.1 (simee's pin), on one VM:
4 vCPU, `nproc` = 4; `free` said 3.9 GB when the work started and up to 16 GB later, so the VM was resized
while I worked and I can't say which runs saw which. Every timing is wall clock, three runs unless it says
otherwise. This is not simee's quiet-host protocol: the VM is shared, which may inflate a number but
doesn't hide a ratio of 100.

## Owner decisions this follows (2026-12-19, #351 and #359)

- The replacement is **its own tinkworks repository**, [tinkworks/nagz](https://github.com/tinkworks/nagz) (the owner
  named it; public, empty today): a standalone tool that any repository can run, which mek calls the way it calls
  repo-rules and lock-rules. The crate and the CLI are `nagz`, with no mek internals. mek's side is one thin pipeline
  function ([below](#meks-side)). The worker on [#352](https://github.com/tinkworks/mek/issues/352) builds the same tool:
  this doc is the full-rewrite track's design for it, and the two meet in nagz's tiers.
- The prototype moved to [tinkworks/nagz](https://github.com/tinkworks/nagz) ([how it moved](#moving-nagz-out)); it was `crates/nagz` here, a crate that depends on nothing of mek. The move, scaffolded from tinkworks/rust-build, is its own task; nothing was
  pushed to tinkworks/nagz for this doc.
- tinkworks wants to own a Cranelift backend, tinkworks/brrrlift ([#359](https://github.com/tinkworks/mek/issues/359)); that is not this
  work. [Where the two share infrastructure](#what-nagz-shares-with-brrrlift-the-cranelift-backend-359).

## The answer

**Build the tool, in tiers, and don't promise the whole of clippy.**

| Tier | What it needs | Measured | Answers in |
| --- | --- | --- | --- |
| 1. Syntax | a parse | 8 lints ported; 17 of 17 fixture marks agree with real clippy; 79 extra findings on simee (clippy: 0), from two causes tier 2 removes | 0.3 s warm, 1.6 s cold, on 4 threads |
| 2. Names and modules | the module tree, `cfg` | not built; the 79 extra findings are its first test | ~seconds (estimate) |
| 3. Types | rust-analyzer's `ra_ap_hir` | engine measured, no lint written on it | 0.1 to 20 s per edit in a warm server, 22 s to warm it (measured with rust-analyzer's own server) |
| 4. Exact | rustc (trait solving, MIR, const eval) | real clippy | 108 to 181 s on simee ([table](#real-clippy-on-simee)) |

Tiers 1 to 3 can beat the 60 s budget by one to two orders of magnitude, and tier 1 beats 1 s. Tier 4 cannot,
and no tool that reaches the same answers as rustc can: clippy's time is `cargo check`'s. So the cut the owner has
to make is which lints go to which tier, and that trades coverage for speed, which is the owner's call
([the options](#fidelity-what-only-rustc-answers)). Filed as a `needs-decision` issue with these numbers: [#363](https://github.com/tinkworks/mek/issues/363).

**Recommendation**

1. Build tiers 1 and 2 now, as a standalone tool. The prototype is 1044 lines with its tests, for tier 1 and 8 lints; what is
   left is the lints, the module tree and `cfg`. My estimate (not measured): 3 to 4 weeks for the driver, the module
   tree and `cfg`, then half a day to two days per lint, so the lints that need no types and that fire on simee in
   a month or two. [#352](https://github.com/tinkworks/mek/issues/352)'s census should say which lints those are.
2. Run tier 3 as a spike, not a commitment (two weeks, estimate): one type-level lint on `ra_ap_hir`, to measure
   the thing I could only measure around: how often rust-analyzer's types differ from rustc's.
3. Don't build a replacement for tier 4. Keep real clippy behind `plan({ reach })` ([#341](https://github.com/tinkworks/mek/issues/341))
   or after the merge, as the owner decides. A rewrite of the trait solver and MIR lints is years of work (estimate)
   for lints that fire rarely.

## Real clippy on simee

`cargo clippy --all-targets --profile ci -j 3 -- -D warnings` in simee's root workspace, `CARGO_INCREMENTAL=0`,
`CARGO_PROFILE_DEV_DEBUG=0`, default target and features (one of simee's six CI sets). Exit 0 every time.

| Run | 1 | 2 | 3 |
| --- | --- | --- | --- |
| cold (`rm -rf target`) | 181.0 s | 179.3 s | 178.3 s |
| warm (nothing changed) | 0.74 s | 0.64 s | 0.65 s |
| a comment appended to `emu-fdt`'s `lib.rs` (a leaf) | 12.6 s | 13.5 s | 14.1 s |
| a comment appended to `sim-core`'s `lib.rs` (wide reach) | 114.7 s | 111.8 s | 107.8 s |

What the table says: clippy's cost is the reach. A one-line change in the crate everything uses costs 60% of a
cold run, because cargo rechecks every dependent. I tried to see whether a dependent could be skipped when the
dependency's interface is unchanged: the `.rmeta` of `emu-fdt` has a different SHA-256 after a comment at the end
of the file, after a statement added in one function, and the original again after the revert
(`sha256sum target/ci/deps/libsimee_emu_fdt-*.rmeta`), so cargo can't tell "same interface" from the file. A tool
with its own interface hash can, and that is where a tool beats clippy even on exact lints: [persistent
state](#persistent-state).

The issue says simee's lint table is empty; at the commit I measured, its `Cargo.toml` sets `dbg_macro = "deny"`,
`todo = "warn"` and `unwrap_used = "warn"` plus `unsafe_code = "forbid"`.
Clippy 1.99.1 has 824 lints (`cargo clippy -p simee-emu-fdt -- -W help | sort -u`): 490 on by default (423 warn,
67 deny), 334 off.

## The engine

|  | `ra_ap_*` (rust-analyzer's crates) | `rustc_driver` (what clippy is) |
| --- | --- | --- |
| Toolchain | Any stable. Reads the project's source and its `rust-src`; doesn't call the project's rustc | The exact rustc it was built against: `rustc-dev` (in the stable channel's manifest, per target) and `#![feature(rustc_private)]`, so a nightly or `RUSTC_BOOTSTRAP` |
| Keeping current | Weekly releases to crates.io, version 0.0.372 on 2026-12-15, every crate pinned `=` to the same version. The publish workflow failed every week from 2026-10-19 to 2026-11-23 (rust-analyzer#23713), so a version isn't always there. The CLI says its subcommands "do not provide any stability guarantees" | One build of the tool per toolchain simee pins, and a rebuild when it moves. rustc's own guide: the internal APIs "are always going to be unstable" |
| Types | An approximation: its own inference. On simee 1.99.1: 4 178 765 expressions, 1 965 with an unknown type (`??ty`) and 2 405 partly unknown (`?ty`), 0.1% together. How many of the rest are *wrong* I did not measure | Exact |
| Time | See below | `cargo check`'s time, as in the table above |
| Lints it can host | Anything on syntax, names and its types, with its HIR (`ra_ap_hir`) | Everything, MIR and const eval too |
| Writing a lint | Its own AST and HIR. No clippy source to copy | Clippy's `clippy_utils` and its 490 default lints are the starting point, and have to be kept in step with the pinned rustc |

rust-analyzer on simee (rust-analyzer 1.99.1, the component shipped with the toolchain), no build scripts and no
proc macros (`--disable-build-scripts --disable-proc-macros`):

- `rust-analyzer analysis-stats` over the whole workspace and its dependencies, once, including type inference of every
  body: 303.6 s, peak RSS 7.0 GB. Phases: database load 4.7 s, item trees 20.4 s, item collection 9.7 s, body lowering
  42.4 s, inference 219.9 s. Too slow and too big to run per push. One run, not three.
- Its server, driven by script (`textDocument/diagnostic`, one file at a time, cache priming on): loaded and primed
  in 21.8 s, then for `emu-fdt/src/lib.rs` the first answer took 1.22 s and an edit after it 0.16, 0.10 and 0.10 s.
  For `sim-core/src/lib.rs` an edit answered for that file in 0.19, 0.55 and 0.24 s, and for three files of dependents
  after it (`sim-api`, `sim-mcp` and `apps/simee`, in that order) in 2.2, 0.2 and 20.1 s after the first edit, 0.8, 0.05
  and 17.7 s after the second and 0.45, 0.02 and 19.1 s after the third. The one that takes 18 to 20 s is `apps/simee/src/main.rs`, a large file whose bodies are inferred again. These are
  rust-analyzer's own diagnostics, not lints: a lint on top adds its own walk, which I didn't measure.

Choice: **`ra_ap_syntax` now, `ra_ap_hir` when a lint needs types, and rustc only as clippy itself.** Reasons:
it builds on the toolchain the repository pins with no nightly; a server keeps the work between pushes, which is
the part clippy can't do (0.1 to 0.5 s per edit against 13 to 115 s); and the tools that need rustc already exist.
The cost is rust-analyzer's moving API and its partial types, which is why tier 3 starts as a spike.

## What nagz shares with brrrlift, the Cranelift backend (#359)

A lint engine needs no code generation, so it isn't the Cranelift work and I haven't taken that on. But if tinkworks
also ships a tool on `rustc_private` (a clippy-driver-style tool, or the Cranelift backend, which is also one),
the two share their expensive part: building against each pinned rustc (`rustc-dev` per toolchain and target), a
CI matrix over the toolchains simee and other repositories pin, and a release pipeline that publishes one binary per
toolchain (the homebrew-tap and ci-setup path #359 names). The `ra_ap_*` engine shares none of it, since it needs no
pinned build, which is one more reason to keep tiers 1 to 3 off `rustc_private`. If #359 builds that pipeline, a
tier 4 tool is a small addition to it; if not, it should not pay for the pipeline alone. A note is on #359.

## Persistent state

What a typical PR re-analyzes should be what changed. Three designs, by what they key on:

1. **A file's bytes and the lint levels** (built in the prototype). The key is `SHA-256(version, levels, bytes)`;
   it has no path, so a moved file, another branch's and another PR's copy all hit. A package's levels include what its crate
   root allows for the crate (`#![allow]`, `#![cfg_attr(test, allow(..))]`), so editing the root re-lints the crate and
   nothing else (tested). Size on simee: 123 742 bytes of JSON for 1624 files holding 79 findings. A cold machine
   restores it by reading one file: 0 to 2 ms (`cache_load_ms`, which the tool prints). The state is small enough to
   live anywhere mek already keeps a blob: the warm slot's volume ([machines.md](machines.md#warm-slots)) or grotz.
2. **A crate's interface hash**, for lints that read other files (names, types). A dependent's answer can't change
   when the dependency's public items didn't, which cargo can't see (the `.rmeta` check above). The tool computes
   the hash from its own item tree and skips the dependents. Not built; it is what makes `sim-core`-wide changes
   cost milliseconds and not 108 s. In rust-analyzer's server this is salsa's early cutoff, and its numbers above
   (0.02 to 0.5 s for most dependents) are the evidence it works for most files.
3. **A warm server** (rust-analyzer's database). It holds 2.9 GB for simee's inference and 7.0 GB peak while loading, it has no
   on-disk form I found, and restoring it is recomputing it: 21.8 s. It fits a `mek box` or a warm slot that stays up
   ([#282](https://github.com/tinkworks/mek/issues/282), the decision on warm slots in design.md), not a cold machine.

For the 60 s budget design 1 is enough for tier 1; design 2 is needed for tiers 2 and 3 to hold the budget on a
wide change; design 3 only gets the budget on a machine that is already running.

## Fidelity: what only rustc answers

Lints that need trait solving, MIR or const evaluation: anything that asks "is this type `Copy`" or "what does this
call return". Of simee's own, `unused_must_use` is one (it needs the return type); `unwrap_used` is another in
part, as the prototype flags any `.unwrap()` and clippy only an `Option`'s or `Result`'s. Options, each with its number; **the choice is the owner's** because each trades coverage for speed:

| | Option | Gate time on simee | What can slip through |
| --- | --- | --- | --- |
| A | Real clippy on the crates a change reaches (#341), the tiers as an addition | 13 s to 108 s, as measured above, on the Linux set; the other five sets are more | Nothing clippy catches today, in the crates reached |
| B | Tiers 1 to 3 before the merge, real clippy after the merge on main | under 1 s (tier 1, measured) to ~20 s (tier 3 in a warm server, measured around the lint) | A tier 4 lint is red on main after the merge, not on the PR |
| C | Tiers 1 to 3 only | same as B | Tier 4 lints, for good |

A is the only one with "coverage equal to today's" (the epic's done-when). B meets the time and gives the coverage
back later, in the shape the owner already chose for red main ("an agent fixes forward", design.md). C is a stated gap.
My recommendation is B for lints no one has seen fire on simee in the last ~500 PRs (that census is #352's) and A for
the others, but the numbers behind it aren't mine to produce: the question is in the issue.

## The prototype

[tinkworks/nagz](https://github.com/tinkworks/nagz) (it was `crates/nagz` in mek): a library and a CLI (`nagz <root> [--cache FILE] [--threads N]`), depending on
`ra_ap_syntax`, `ring`, `serde`, `serde_json` and `toml`, and on nothing of mek.

- Lints (8): `clippy::dbg_macro`, `clippy::todo`, `clippy::unwrap_used`, `clippy::too_many_arguments`,
  `clippy::type_complexity` (clippy's score: 10, 50 or 20 per node times the nesting, threshold 250), `clippy::needless_return`
  (in tail position, through `if`, `match` and blocks), `clippy::redundant_field_names`, and rustc's `unsafe_code`.
  They are the simee lints (`dbg_macro`, `todo`, `unwrap_used`, `unsafe_code`) and four default-group lints chosen
  for being decidable without types. Each says [what it gets wrong](https://github.com/tinkworks/nagz/blob/main/src/lints.rs) (`Lint::gap`).
- Levels come from `Cargo.toml` the way cargo reads them: the root's `[workspace.lints]`, a package's own `[lints]`,
  `workspace = true`; `workspace.exclude` and a nested `[workspace]` are skipped; `#[allow]`, `#[expect]` and
  `cfg_attr(test, allow(..))` in test code are honored; `forbid` isn't lowered by an attribute.
- Output is clippy's shape (`warning: ... --> file:line:col`, the lint's name), exit 1 on a deny or forbid.

**Same findings as clippy, on the fixture.** `fixtures/violations.rs.txt` has 17 marked places and
their clean twins. `scripts/fidelity.sh` runs real clippy on it and compares lint and line: *agree,
17 findings by clippy, 17 marks*. A unit test compares the tool with the same marks.

**On simee** (`nagz /workspaces/simee`), against clippy's 0 findings on a clean tree:

| Cause | Findings | Lint | What removes it |
| --- | --- | --- | --- |
| a `#![allow]` inside `mod tests` in one file applies to a child file (`broker/requirement/tests/ported.rs`) | 65 | `unwrap_used` | the module tree: tier 2 |
| `#[cfg(windows)]` or `#[cfg(target_os)]` blocks whose `return` is needed when the other `cfg` is on | 14 | `needless_return` | `cfg` evaluation per target: tier 2 |

Both are the finding of this work and not noise: **a per-file tool is wrong where a rule crosses files or `cfg`s, and
those are exactly what the module tree and the target set give**. Without them the tool shouldn't gate; it can
warn. Before the per-package levels, the crate-root allows and the `extern` fix, the same run gave 1588 findings
(1032 of them `unsafe_code` in simee's FFI crates, which set their own levels), so these two rules were worth 1500
false findings. The false negatives of a clean tree can't be counted, only the fixture's.

On mek itself (`nagz .`, 269 files): 0 findings, as clippy.

**Time** (release build, same VM; "cold" is no cache file, with the sources in the page cache; the runs read and hash
every file, which a push that names its changed files would skip):

| Run | threads | 1 | 2 | 3 |
| --- | --- | --- | --- | --- |
| cold | 4 | 1612 ms | 1555 ms | 1570 ms |
| warm, all 1624 files hit | 4 | 325 ms | 289 ms | 303 ms |
| one file changed, a leaf | 4 | 276 ms | 276 ms | 314 ms |
| one file changed, `sim-core` | 4 | 273 ms | 278 ms | 286 ms |
| cold | 1 | 5162 ms | 5197 ms | 5313 ms |
| warm | 1 | 451 ms | 448 ms | 435 ms |
| one file changed, a leaf | 1 | 459 ms | 446 ms | 460 ms |
| one file changed, `sim-core` | 1 | 452 ms | 457 ms | 476 ms |

Against clippy's 107.8 to 181.0 s for the same "one file changed" cases the tool is 400 times faster on a wide
change and 40 times on a leaf, and it lints every target's code at once, not one `cfg` at a time. That is tier 1 on
8 lints, not clippy: don't read it as a speedup of the same work.

Reading the files and hashing them is what a warm run costs; a tool given the changed files by the push (GitHub's
API, or mek's git mirror) would read only those. Not measured.

## mek's side

One function, `nagz({ allowWarnings })`, beside `lockRules` and `repoRules`: a function that needs no machine
([#367](https://github.com/tinkworks/mek/issues/367)). It is named `nagz`, not `lint`, because `lint()` is already clippy on
a machine, and both stay until nagz matches clippy. mek links the tool as a crate (`crates/mek-github/src/nagz.rs`, nagz
pinned by git rev until its first release is on crates.io), reads the merge's `.rs`, `Cargo.toml` and `clippy.toml` files from its git
mirror into nagz's `Memory`, with its symbolic links, which nagz follows, and posts the findings as one check: a `deny` fails, a `warn` fails unless `allowWarnings`
(nagz's `-D warnings`, so a crate's own `#![allow(warnings)]` holds as it does for clippy).
Such files in `target/`, `vendor/`, `node_modules/` and hidden directories are read before nagz runs when a manifest names
one as a target (`[lib] path = "vendor/lib.rs"`, a `[[bin]]`, `[[test]]`, `[[example]]`, `[[bench]]`, a build script, or a
default `src/lib.rs` behind a link such as `src -> vendor/a/src`) or a link leads there, and are given to nagz as files to
lint from; otherwise they are read only when nagz asks for one, as for a `mod target;` or a member in `vendor/`. nagz then
runs again with them, and with the targets of a member read that way, at most four times in all.
Without a mirror it is neutral; it never reads a tree file by file through GitHub's API. Its inputs are the blobs of
those files wherever they are, of the links and of the submodules, the commit of nagz that mek links and the version of the
rules in mek's `nagz.rs`, so a job with the same inputs gets its earlier answer
([design.md](design.md#from-a-push-to-a-result) item 3), and a new nagz or new rules answer anew.

It is green only for what nagz checked:

| What nagz says | mek's check |
| --- | --- |
| Anything in its report's `unchecked()` (the command's exit 4): a `mod` with no file on every target, a `Cargo.toml` or `clippy.toml` that cargo or clippy refuses, a crate's file that isn't UTF-8 text, nests too deep, is outside of the tree or is in its crates in more ways than nagz follows, a submodule that may hold a crate's files | fails, and names each file and why |
| An `include!` of a file that nagz didn't lint (a link, a file in those directories, a submodule, a directory the root's `Cargo.toml` excludes, another workspace, a file that isn't there), or whose path isn't a plain string literal (a `concat!`, a raw string, a macro's argument); mek finds them with rust-analyzer's lexer | fails, and names it |
| A Rust file over 4 MiB, and the files past 8 MiB of Rust in all, which mek doesn't parse (the owner's rule, 2026-12-20: only these two size caps warn); the 8 MiB go to crate targets first, then files in a `src/`, then the rest | passes, and the `mek` check on GitHub says so in its title and its summary's first line ("Passed with warnings: nagz didn't check … of Rust in … files (over the size cap)"), with each file and its size in the job's section; a check that fails for anything else says "Failed" first |
| A `mod` that only some targets lack, such as a `#[cfg(windows)] mod w;` with no file, and what else cargo only warns about | passes, and shows each warning |
| No Rust file in the merge at all (the command's exit 2) | neutral |
| Rust files in those directories that no crate asks for | passes, and says how many |
| A file it couldn't read that no crate uses, such as a test's data | passes, and names it |
| Rust files of another workspace, or that the root's `Cargo.toml` excludes | passes, and says how many |

So a crate with `include!(concat!(env!("OUT_DIR"), "/gen.rs"))`, as prost and bindgen write, always fails: the file is a
build script's output, which mek never has (it runs no build), so neither nagz nor mek can lint it, as clippy would.

nagz keeps what it parsed until the run ends, and the server has 1 GB: with the caps the worst shape measured peaks at
794 MB. Release build of nagz cbb49872, one thread, on a Mac on 2026-12-23, `/usr/bin/time -l` on mek's `lint` in the
release test binary of mek-github (a test written for this and not kept), the files as modules of one crate, the highest
peak of two runs or more:

| Shape | one 4 MiB file | two 4 MiB files (8 MiB) | four 2 MiB files (8 MiB) |
| --- | --: | --: | --: |
| one chain of `else if a {}` | 477 MB | 794 MB | 627 MB |
| one chain of `else if a == 1 {}`, the number counting up | 415 MB | 655 MB | 773 MB |
| one `println!` with an argument every three bytes | 664 MB | 697 MB | 550 MB |
| calls, `g1(a);`, in one function | 308 MB | 505 MB | 284 MB |
| lines of `pub const A: [u8; 32] = [...]` | 201 MB | 336 MB | 247 MB |
| one-line `fn`s | 258 MB | 396 MB | 300 MB |

nagz 06c7d635 had a cap of 12 MiB. With cbb49872, six 2 MiB `else if` files (12 MiB) peaked at 1,144 MB and three of
3.9 MiB at 1,317 MB, more than the server has, so the cap is 8 MiB. Not measured: Linux, whose allocator differs, and a
pipeline that calls `nagz()` twice at once with different options.

mek's own 6.1 MiB of Rust (307 files linted, 0 findings) peaked at 76 MB and took 1.8 s of one core, the slowest of the
shapes above 4.7 s. On a program that lints the same files with nagz alone, mek took 0.7 s with 06c7d635 and 1.8 s with
cbb49872, which has 184 lints instead of 85. The server's shared core wasn't measured. `mek serve` (release, `postgres`
feature, idle, no database) took 14 MB on 2026-12-20 (`ps -o rss`, same Mac). A larger repository gets the warning;
linting it whole is a follow-up.

The size caps bound memory, not time: mek has no time limit on a run of nagz.

It names at most 20 files of each kind, each cut at 200 characters and each reason at 300. It refuses a merge with over
10,000 symbolic links or 1,000 submodules: nagz compares each submodule with the `mod`s that have no file.

nagz has no release until it covers all of clippy (the owner's rule), so a repository that runs the command itself pins a
commit. On a pull request it runs beside a `cargo check` that fails on the compiler's warnings, and clippy stays
on main until then.

The one-unit part, an interface hash so `plan({ reach })` stops at a dependent whose dependency's public items
didn't change, is [tinkworks/one-unit#63](https://github.com/tinkworks/one-unit/issues/63).

## Moving nagz out

Done ([#364](https://github.com/tinkworks/mek/issues/364)): the crate is at the root of
[tinkworks/nagz](https://github.com/tinkworks/nagz), scaffolded from rust-build, with its own `deny.toml` (the three skips for hashbrown, rustc-hash
and winnow came with it), its own CI and a parity scoreboard that runs nagz and real clippy over a pinned corpus
(the fixtures, and simee at a pinned commit; its README has the last numbers). mek lost the crate, the three skips, its
`MODULE.bazel` and `BUILD.bazel` entries, the `ra_ap_syntax` workspace dependency and 24 packages of `Cargo.lock` (the crate and its 23 dependencies).
Nothing in mek imports it. `nagz()` links the crate again, and the three skips came back with the reason.
The work from here (tier 2, the tier 3 spike, every lint) is in that repository's issues, measured against clippy by its
scoreboard: the owner's decision of 2026-12-19 is to keep iterating until nagz matches clippy and to trade no coverage for
speed ([#363](https://github.com/tinkworks/mek/issues/363)).

## Follow-ups

[#363](https://github.com/tinkworks/mek/issues/363) the owner's decision on coverage against speed;
[#364](https://github.com/tinkworks/mek/issues/364) the repository and the move;
[tinkworks/nagz#2](https://github.com/tinkworks/nagz/issues/2) tier 2, the module tree and `cfg` (was [#365](https://github.com/tinkworks/mek/issues/365));
[tinkworks/nagz#3](https://github.com/tinkworks/nagz/issues/3) the tier 3 spike (was [#366](https://github.com/tinkworks/mek/issues/366));
[#367](https://github.com/tinkworks/mek/issues/367) mek's `lint()`;
[tinkworks/one-unit#63](https://github.com/tinkworks/one-unit/issues/63) the interface hash.

## Not done, and why

- No lint on `ra_ap_hir`. I didn't try to build it here (10 GB disk with about 4 GB free, beside simee's build), and
  measured the engine through rust-analyzer's own binary instead.
- Not measured: rust-analyzer's type errors against rustc's; the lints that fire on simee's last 500 PRs (#352);
  the one-unit `reach`; the other five of simee's six clippy sets; the cost of restoring a type-level state on a
  `mek box`.
- The interface-hash cutoff is an argument and a rust-analyzer measurement, not a measurement of a lint.

## Sources

- rust-analyzer's crates on crates.io: <https://crates.io/crates/ra_ap_syntax> (0.0.372, 2026-12-15, via the registry API).
- Publishing failures: <https://github.com/rust-lang/rust-analyzer/issues/23713>.
- rustc's driver and the instability of its APIs: <https://rustc-dev-guide.rust-lang.org/rustc-driver/intro.html>.
- `rustc-dev` in the stable channel: <https://static.rust-lang.org/dist/channel-rust-1.99.1.toml> (`[pkg.rustc-dev]`).
- Clippy's `type_complexity` score and `too_many_arguments` threshold: the lint's documentation at
  <https://rust-lang.github.io/rust-clippy/rust-1.100.0/index.html#type_complexity>; the fixture checks the port against the real thing.
- Dylint, the same trade by another route (lint libraries built per pinned nightly): <https://crates.io/crates/dylint>.
