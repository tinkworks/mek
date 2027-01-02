# Machines

A job that needs a machine runs `mek job` on one: it reads its spec from mek, fetches the source, runs
the spec's `prepare` commands with the network, then its command without, and sends its log and report
back (`crates/mek-machines/src/job.rs`, `apps/mek/src/cmd/job.rs`). The machine is destroyed after.

## From a pipeline

`test({ workspace })` runs the merge's tests on a performance-8x machine paid for by the repository's owner:
`rustup show` and `cargo fetch --locked` with the network (offline first, which answers on a warm slot), then `cargo nextest run --workspace --locked
--offline --no-fail-fast` with none, for at most 30 minutes. The machine starts when the call is made, so a
pipeline's calls run at once; the check is the report, with the log's end. Without machines (the variables in
[hosting.md](hosting.md)) it answers "no machine", and mek is red. The worker looks at up to 24 pull requests
at once, at most 16 of them one repository's, so one waiting on a machine holds up no other and a busy repository
leaves places for the rest.

When the kernel killed processes for want of memory while the command ran, the log says how many
(`apps/mek/src/cmd/job/memory.rs`).

Every machine check says where its time went, from dispatch to answer, in one line: `start` (booking and the
provider's calls), `boot and report` (what the machine's own phases leave: its boot and the report's way back),
`spec`, `source` (a slot's checkout or the tarball), `ready` (handing the files to `job`, a slot's cache), the
`fetch phase` and the `command`. The check's value has the same numbers as `phases` and `timing`.

A job that an earlier attempt began, as of the mek before a deploy or one whose start got no clear answer, counts from its
booking (`booked_ms`). How long the start took went with that attempt, so the line says `start, boot and report` as one,
and that an earlier attempt began it. Where nothing says when the job began (a runner's job has no booking), the line says `at least`, with what the
machine's own phases took. Answers from before 2027-01-02 counted from the takeover: one whose phases are longer than
its time reads as `at least` too.

The answer doesn't wait for the machine to be stopped and its booking settled
([#408](https://github.com/tinkworks/mek/issues/408)): both go on after it, and mek's log says how long they took
(`settle_ms`). The booking holds its maximum until then, which counts against the month's limit for a job that starts in
that moment. If mek stops in between, the next start's [sweep](design.md#the-sweep) does both. The line has a `settle`
part only for what did wait: a job whose machine never reported, and the build that a partitioned `test()`'s shares
wait for.

What looks like a secret in a job's log or in its report's summary shows as `[masked]`: mek masks both before it
stores the answer, and cuts the log to its last 48 KiB after that. What is left of the log is in
[object storage](hosting.md#logs) for 7 days. [erk](https://github.com/tinkworks/erk) (`erk-scan`)
and mek's own rules both read the whole log, and what either finds is masked (`crates/mek-github/src/scrub.rs` lists
what the rules look for, and what stays though it looks alike). If erk can't scan a log, the check says so and shows
nothing the machine wrote. When mek cuts, the check also has the first lines before the cut that
start with `ERROR:`, `FAILED:`, `FATAL:`, `error:` or `error[`: at most 6 KiB, 1,000 bytes of each. A private key's first line without its last hides the rest of the
log, and the log then ends with a line that says so. It is no guarantee, so a job shouldn't print a secret. An answer
stored by a mek before this is masked each time its summary is shown. A check already posted on GitHub stays as it was.

Two other texts are not masked. `mek box` output goes only to the developer who ran the command and to whoever holds
`MEK_DAEMON_TOKEN`, and never enters a check: masking it would hide the developer's own output from
them. What mek stores of it for the next mek is masked ([boxes.md](boxes.md#over-a-deploy)). A check's log that a deploy interrupts is stored
encrypted instead, until the next mek takes it, and masked at the job's end as any ([hosting.md](hosting.md#handover)). An app session ([sessions.md](sessions.md)) holds no output: its strict format takes only the window's layout and
app paths, and only its own person can read it.

Masking took 5.9 ms for a log of 48 KiB, 126 ms for 1 MiB and 1.5 s for 8 MiB, the longest log mek keeps (2027-01-01,
Apple M3 Max with other builds running, best of 5; `cargo nextest run --release -p mek-github --lib --run-ignored only
--no-capture -E 'test(how_long_masking_takes)'`). It runs off the async threads. In place, as what is stored of `mek box` output, it
took the same (1.0 s for 8 MiB; the same test).

`test({ on: "mac" })` runs the same spec on the repository owner's own Mac, through a runner that asks mek for
work ([runners.md](runners.md)): nothing is booked, as it costs mek nothing. With no runner of the owner's
online, it answers at once with no machine. `on: "fly"` is the default.

`bazel({ targets, command, configs, sdk, workspace })` builds (`command: "build"`, the default) or tests
(`"test"`) Bazel targets with a [fetch phase](#the-fetch-phase): Bazel at the version `.bazelversion` names and the
`sdk` packages, both from mek's pins, then `bazel fetch` and `bazel shutdown` with the network, then the command with
`--nofetch` and none. Targets start with `//` or `@`, `configs` are `.bazelrc` names. Before any job is made, mek reads
`.bazelversion`, `MODULE.bazel` and the module files it includes at the merge: a call whose Bazel or SDK package mek
doesn't pin, or with no `MODULE.bazel`, is refused, and the verdict says why. simee's `ondevice-android` is:

```js
await bazel({
  command: "test",
  targets: ["//ondevice/android:apks", "//ondevice/android/protocol:tests"],
  configs: ["android", "ci"],
  sdk: ["build-tools;37.0.0", "platforms;android-37.1"],
});
```

## Warm slots

A clean machine builds everything: a cargo workspace's own crates as well as its dependencies. For a repository in
`MEK_MACHINE_SLOTS` (`owner/name=count:gb`, [hosting.md](hosting.md)), a Fly job runs on a slot instead
([#162](https://github.com/tinkworks/mek/issues/162), `crates/mek-machines/src/slots.rs`):

- **A slot** is a machine and a volume of `gb` GB of its own, in `MEK_MACHINE_REGION`, made by the slot's first job
  and named by it (`mek_slot` in the machine's metadata, `mek_<hash>_<n>` the volume, no snapshots). The volume is
  mounted at `/cache` and `mek job` gets `MEK_JOB_CACHE=/cache`: `CARGO_HOME`, `CARGO_TARGET_DIR` and `RUSTUP_HOME`
  are there, as on a [runner's slot](runners.md). The first job copies the image's toolchains in.
- **The source** is a git checkout on the volume (`/cache/src`), moved to the job's commit instead of a tarball:
  a tarball gives every file the commit's time and cargo would rebuild every crate, a checkout rewrites only the
  files that changed. Its repository (`/cache/git`) is root's alone, partial (blobs as a checkout needs them), and
  fetched with the job's token in git's environment, hooks off. On simee, 30 commits and 293 files apart, the move
  took 2.0 s against 5.2 s for the tarball (2026-12-19, a cloud dev container); a slot's first checkout 6.7 s. The
  job gets a `.git`. When git fails, the tarball.
- **A download that crawls** is dropped after 10 s under 1 MB/s and tried on a new connection: the tarball, git's
  fetches and `cargo fetch`; the last try has no limit. In 15 of simee's runs (2026-12-25 12:00 to 2026-12-26 16:00
  UTC, mek's own job times) one machine took 155 to 308 s for the 63 MB the run's others had in 2 to 6 s, and one
  311 MB git dependency took 1,000 s, not 40.
- **Between jobs** the machine is stopped, not removed, and its config names no job: only mek's address and the
  machine's own token (`MEK_MACHINE_TOKEN`, an HMAC of its id). The next job is noted on mek's board for that
  machine, its label goes on with Fly's metadata call, and the machine is started as it is; `mek job` asks
  `GET /machine/seats/{machine}` which job it was started for and gets the job's token and spec in one answer.
  Only a config that differs (a new image after a deploy, another size) is updated first, with `skip_launch`:
  Fly applies an update before it starts the machine, 2.5 s of a 3.6 s start on simee (2026-12-19). The image is
  already on its host, and the build is warm. The rest of the machine's disk starts clean every time. A spare is
  moved to that config when mek starts, and started for no job then: `mek job` finds no seat and ends.
- **Which jobs:** only the functions that build: cargo's (`check`, `coverage`, `docs`, `features`, `lint`, `releaseCheck`, `test`)
  and `bazel`, whose `~/.cache` (Bazel's output base and repository cache) is the volume's `home-cache`, kept between
  jobs. An Android build also outgrows a machine's 8 GB root file system: simee's ran out of room extracting the JDK
  on 2026-12-19. `format` and the shell and Python checks take a spare or a clean machine and leave the slots free,
  `shellTest` too: it reads git, which [every machine has](#git-on-every-machine).
- **Which slot:** a `bazel` job takes a free slot that holds Bazel's output base, and any other job takes such a slot
  only when no other is free. Among those, a job takes the free slot that last ran its kind (`commands::kind`: the
  function and the options that change what cargo compiles, so test shards over different packages are one kind), else
  one that has run none, else any. Of equal ones a `bazel` job takes the last and any other the first, so that Bazel's
  cache and cargo's builds tend to slots of their own; they still share when many slots are busy.
- **Which slot holds an output base:** `mek job` says in its report whether the volume has one as the job ends, so one
  that a cargo job dropped for room no longer counts. mek keeps the answer in the slot's machine's metadata
  (`mek_bazel`, written when a `bazel` job starts there too) and reads it back from Fly when it starts: no database. A
  job that sends no report leaves what was known, and a machine image from before this says nothing. Until mek has
  read the machines, a job is placed without knowing.
- **What stays, and what it costs** ([#541](https://github.com/tinkworks/mek/issues/541)): a slot's volume costs its
  size every day, its machine stopped or not, and Fly can't shrink one. So when mek starts it reconciles the slots on Fly
  with the plan (`FlyProvider::reconcile`, before the spares are prewarmed): a slot the plan dropped (`n` past the
  count, or a repository no longer in `MEK_MACHINE_SLOTS` or `MEK_BOXES`) loses its machine, then its volume; a volume
  of another size than the plan's is destroyed with the machine on it, and the slot's next job makes both again. It
  never touches a slot a job holds, a machine that isn't stopped, a volume or machine with another name, or the spares.
  It destroys nothing unless `MEK_MACHINE_SLOTS` and `MEK_BOXES` are both set and each names a repository: an unset,
  empty or malformed one (or `","`) is never "keep no slot", and the log names it. What failed is tried again at the
  next start. Once the reconcile has listed the volumes, no job runs on one of another size it left (a job held the
  slot, its machine ran, or the reconcile was off): `start_slot` refuses that slot's machine until the next start,
  and none of the job's tries takes that slot again: it takes another free slot, else what the job would get with
  every slot busy (below): a spare or a clean machine, or for a `bazel` job or a box, a wait for a slot of the plan's size. Before that listing (or when it fails) a slot's existing machine isn't checked; a slot with no machine never
  gets a volume of another size. Each tenant's month books
  each planned slot at the plan's size or its size on Fly, the larger, and its volumes past the count as Fly has
  them, at $0.15 a GB a month ([design.md](design.md#what-fly-bills)), and `MEK_MACHINE_VOLUME_GB_MAX`
  caps them: a plan over it gives no warm slots, and no new volume passes it.
- **Busy or broken:** a job takes a free slot. With none it waits for one, as long as slots have usually taken to
  come: a second over the 90th percentile of the repository's last 100 acquisitions (a free slot counts as zero;
  `Slots::patience`, the owner's rule of 2026-12-19), and never past 90 s (`commands::WARM_PATIENCE`, before any is
  seen): on simee a warm slot's clippy answers in 1.4 s and a clean machine's in about 2 minutes. So a clean machine
  starts as soon as a warm one is unlikely to come in time. Then, or when Fly refuses the slot's update or start, or its
  machine is still running 15 s after its last job (`wait?state=stopped&timeout=15`), it tries another free slot at
  once, and with none it gets a spare or a clean machine. So that the machine stops soon, `mek job` ends what the job's
  commands left running on a slot, such as Bazel's server, before it reports.
  A `bazel` job or a box, which a clean machine's disk can't hold (`commands::needs_room`, `Wait::Always`), never does:
  it waits for a slot, and for every reason a slot's start can be refused (the machine still running after 25 s, an
  update or a start Fly refuses) it tries another free slot at once, and with none it takes one again after 5 s,
  this slot or another but never one refused for its volume's size. All its tries together wait at
  most 5 minutes (`fly::SLOT_LIMIT`, a choice: simee's own check waits 900 s). Past it the job has no machine and its
  check says "no slot came in 5 minutes: mek's own limit", not a failure of the repository. A repository with no slots
  gives every job a clean machine at once. A start that got no answer may be running the job, so it gets no second
  machine and no second try, whatever its `Wait`. The log's `the slot's machine was still running` line has the
  machine's state and how long it waited, and `waited for the slot's machine to stop` the same of one that stopped in time.
- **Fly makes no machine for now:** it refuses a new one when the organization has as many as it may ("Your organization
  has reached its machine limit"; 40 jobs of simee in a minute on 2026-12-27), or when too many are asked for at once
  (429). The job then waits up to 2 minutes (`fly::LIMIT_WAIT`, a choice) for the first of its repository's slots or the
  spares to come free, and asks for a new machine every 30 s, each job at a moment of its own. Past it the job has no
  machine and its check says what Fly said. Slots have no queue: while this lasts, these jobs take slots that a job which
  must have one is waiting for too.
- **How warm was it:** one line of the job's log, `mek job: slot <n>:`, says what the job found
  (`apps/mek/src/cmd/job/slot.rs`): the slot's last job (its commit, its function and eight digits of its command's digest) and
  its last one with this same command (a filter aside) that ran to its end, each with how many files differ from this
  job's commit, and `cut off` when the last job's command didn't end; how many files the checkout rewrote; how long git took; what was dropped for room; the free space.
  The numbers are at the end of the check's `Time:` line too (`Slot <n>: ...`). The checkout leaves the modification time
  of every file that is the same in the slot's last commit, whosever that was. One that went to another content and back
  gets a new time, and its crates are built again: with its old time cargo would take the build of the content in between
  for its own. A lock that a machine stopped in the middle of a checkout left in `/cache/git` is removed first,
  and a repository there that git still refuses is made again once.
- **Incremental:** `mek job` sets `CARGO_INCREMENTAL=1` for a cargo command whose target directory is the slot's
  (a [runner's slot](runners.md) and a [box](boxes.md) too), unless the call says `incremental: false`, which is a
  kind of its own (`apps/mek/src/cmd/job/incremental.rs`). When the command fails on the kept state
  ([ci.md](ci.md#a-broken-target-dir)), the state is dropped and the command run once more, in what is left of its
  time. Before the command, the oldest crates' state goes until `incremental/` is at most 10 GiB (a choice, not a
  measurement). sccache refuses to run with it: a repository whose cargo config has sccache as its `rustc-wrapper`
  says `incremental: false`. On a box, `mek box run -- env CARGO_INCREMENTAL=0 cargo ...` builds without it.
- **Release check:** `releaseCheck()` builds in `target/mek-release-check/`, the directory cargo gives its profile, so it
  overwrites nothing of another command's. It has its own 4 GiB for incremental state (a choice, not a measurement), not
  counted in the 10 above. When a slot is short of room its directory goes before anything else, for every job, and
  `releaseCheck()` itself asks for a fifth of the volume free and not for a build's 16 GiB. When its build fills the
  volume only that directory is dropped for the second try, and another cargo command's loses it first, and the rest of
  `target/` only when that leaves less than 16 GiB free. mek's own 60.5 MiB binary took
  1.7 GiB there, 0.8 of it incremental state, and 3.2 GiB with its tests (one check). The build took 273 s cold, 0.4 s with
  nothing changed and 4.7 s after adding an unused function to `mek-github`; the first check 489 s more to compile the tests, and
  1.3 s the next time (2027-01-01, a Mac at a load of 21 to 47, 2 cores granted: `mek tool release-check --profile release
  --args '["-p","mek"]'`, with `--check` for the last two). Not measured on a slot, nor for simee.
- **Docs:** `docs()` on a slot starts without the pages earlier ones left (`target/doc`, `target/<triple>/doc`). rustdoc
  merges each crate into files that all crates share, under one lock, so on a kept directory each run took longer than
  the last: on simee a slot's `cargo doc` took 218 s at the median and up to 900 s, a clean machine's 80 s (162 and 68
  jobs, 2026-12-25 16:16 to 2026-12-26 13:40 UTC, from the jobs' `Time:` lines). The dependencies' builds stay.
- **Full:** before the job's source and command, a job on a slot wants a fifth of the volume free, a `bazel` job 16
  GiB (a choice, not a measurement; `apps/mek/src/cmd/job/room.rs`) and a cargo build 16 GiB or a third of the volume,
  the smaller. Short of it, it drops one rung at a time and stops when there is room. A cargo job drops `target/`'s
  incremental state, then Bazel's output base (`~/.cache/bazel`), then its repository cache (`~/.cache/bazel-repo`,
  with the record that the slot holds it), then all of `~/.cache`, then `target/`; one that keeps a cache of its own
  there (cargo-xwin's) drops `target/` before `~/.cache`. For the 16 GiB only Bazel's go, and before them the
  incremental state when Bazel's are there to keep; the rest goes for a fifth. A `bazel`
  job drops the incremental state, then `target/`, then Bazel's output base, then `~/.cache`: what the job reads goes
  last. The first two go for more room than the rest: what a whole build takes, 30 GiB or two thirds of the volume,
  the smaller. What Bazel's caches on the slot already hold counts towards that figure, and towards the 16 GiB before
  those caches themselves go, so a slot with a whole build of Bazel's keeps it. A `bazel` job with less than 16 GiB
  free after every rung doesn't start: its report, `Broken`, names mek's limit, the free and total bytes and what was
  dropped, and says a larger volume is the owner's decision. The job's log has `mek job: room:` (what was dropped) and
  `mek job: disk before/after the fetch phase:` and `after the command:` (root file system and volume, used and free),
  and a fetch phase that fails with either under 1 GiB free says the disk filled.
- **Why 16 GiB:** simee's whole `test()` build is 6.7 GiB on a clean machine (`target before the trim` in its `linux` job
  of 2026-12-28 19:04 UTC on GitHub, no incremental state), and a slot's `target/ci/incremental` was 5.6 and 5.8 GiB after
  one (`du` on two slots, 2026-12-28 about 19:35 UTC): about 12 GiB when a version bump builds every crate again beside
  its old output. Two such builds failed that day with 10.7 and 10.6 GiB free of 48.8. On five slots measured then,
  `target/` held 6 to 12 GiB and Bazel's caches with cargo-xwin's 15 to 22, as Bazel's jobs had run on every slot.
- **Why 30 GiB for Bazel:** a slot of 48.8 GiB held 33.7 after simee's whole Android build (2026-12-28 23:34 UTC, a
  run that passed): about 5 of rustup, cargo, cargo-xwin and the source, 6.8 of repository cache, and so at most about
  22 of output base. Slots with a cargo build kept 17 to 21 GiB in `target/` (`du` on seven of them, 2026-12-29 about
  00:30 UTC), and the two don't fit on one: of the ten Android jobs begun from 22:39 to 00:07 UTC, three ended with
  less than 1 GiB free and one with 1.8. So on a volume of this size the next cargo build on that slot is a cold one.
- **A build that fills it all the same:** a `bazel` job that fails with less than 1 GiB free, or with less than a
  fifth when its stderr has "No space left on device", has `target/` dropped, and its output base too when less than
  16 GiB are free then or it also lost a file (below); it runs `prepare` again and its command once more, in what is
  left of its time. A cargo command that fails has `target/` dropped and is run once more, from cold, in what is left
  of its time, in two cases: it said that it had no room, on a volume with less than a fifth free, or it failed in any
  words with less than 1 GiB free. It says so with "No space left on device" as rustc's, cargo's or the linker's
  error, or with a linker killed by a bus error, which is how lld can end when its output file finds no room. The log
  has the retry. Only stderr is read, so a `clippy()` job's rustc errors, which go to stdout, count only through the
  free space.
- **A Bazel build that lost a file:** a slot's output base outlives the remote cache's files it refers to: after that
  cache was emptied, a build of simee's failed on a jar that wasn't there (2026-12-28 14:16 UTC; that the emptied
  cache did it is likely, not shown). So `mek job` drops the output base of a `bazel` job on a slot (the repository
  cache stays), runs `prepare` again and the command once more, in what is left of its time, when the command exits
  with Bazel's 39 (the remote cache lost a file), with 36 and a missing digest, or with 1 where Bazel gave up on a
  lost file or a failed action's tool didn't find a file of `bazel-out/` or `external/`. The log says so. An action
  that doesn't declare such a file fails with the same words: it costs one more build, from cold, and stays red. Only
  in a `bazel` job's second run, this one or a full volume's, does `prepare` run after a command: with the network, on
  what the pull request's command left in the home and the source. That is no more than its repository rules may do in
  the fetch phase: no secret is on the machine, every process of the command is ended first, and nothing is saved to
  the bucket afterwards.
- **Whose:** only the named repository's jobs use its slots, so what one job leaves is read by the next of the same
  repository. A fork never gets a machine: a machine function in its pull request has no answer, so `mek` is red. Nor
  does a merge group unless mek knows it is one of the repository's own pull requests alone, with the code that passed
  (docs/design.md, "Who may write the cache"); a group of several is not named yet and gets none.
- **Paid for:** each job its own run, from its `start` event to the `exit` after it. The volumes every month, run
  or not: Fly's $0.15 per GB, booked against the owner's limit when mek starts (`auto-mobile-oss/simee=2:100` is
  $30 of a month).

Measured on simee's `lint` (`cargo clippy --all-targets -- -D warnings`, 47 crates), 2026-12-19, iad, from the
check's own output and its times on GitHub ([simee#4427](https://github.com/auto-mobile-oss/simee/pull/4427), a
one-line change to `mek/pull-request.js` each push):

| Where it ran | clippy | Push to check |
| --- | --- | --- |
| A clean machine (image pull about 20 s, fetch 15 to 32 s) | about 91 s | about 2 min 8 s |
| A slot, first job (everything built once) | 106 s | 128 s |
| A slot, after a checkout that rewrote 11 crates' files | 25.0 s | 40 s |
| A slot, warm (only `mek/` changed) | 0.61 s | 33 s |
| GitHub's `linux-lint` on the same kind of push, for comparison | | about 102 s |

Before [#295](https://github.com/tinkworks/mek/pull/295) every warm job re-checked all 47 crates (38 s): the
`chown` after a checkout changed every file's ctime and owner, so git rewrote all 13,747 files and cargo saw them
as new. With `core.checkStat=minimal` and `core.trustctime=false` the same move rewrote 284. A warm job's 33 s is
now almost all before the command: the push reaching mek, the machine's start and the source's fetch.

## The image

[ci/machine/Dockerfile](../ci/machine/Dockerfile), built by each deploy and named by `MEK_MACHINE_IMAGE`
([hosting.md](hosting.md)):

- Ubuntu 24.04, pinned by digest, as GitHub's runners: a tenant's C dependencies build here as there.
- The system packages in [packages.txt](../ci/machine/packages.txt), which every job sees. A pipeline can't install
  anything.
- mek's list, [listed-packages.txt](../ci/machine/listed-packages.txt): the packages a repository names in its
  [`packages` setting](settings.md#packages), each pinned to a version (`name=version`; a version apt doesn't have fails
  the build), in a layer of their own near the end. Each one's programs are in `/opt/mek/packages/<name>`, and
  `/usr/bin/<program>` is a link: `mek job` points it at the program for a named package, or for every package while the setting isn't set, and else at a script that fails
  and says which setting names it. So Bazel's fixed `PATH`, an absolute path and clang's search for `ld.mold` all find the
  same thing. It tells a repository what to name and is no wall: a job can still run the file under `/opt/mek`. A warm
  slot's build directory outlives a change of the setting, so a build script cargo doesn't run again keeps what it made; nor does
  Bazel's remote cache know which packages an action's job saw.
  To add a package: a line there, one in `crates/mek-core/src/packages.rs`, and a release.
- The Rust toolchains in [toolchains.txt](../ci/machine/toolchains.txt) with clippy and rustfmt, in
  `/opt/rustup`. A repository that pins another installs it in the job's network phase: the machine runs one
  job, so `/opt/rustup` belongs to the job's user.
- cargo-nextest at the version `ci/tools.txt` pins, checked against `ci/tools.sha256`.
- The tools the machine functions run (docs/design.md, "What a pipeline can call"), each in a layer of its own after
  the toolchains': shellcheck, shfmt, actionlint, zizmor and cargo-llvm-cov at `ci/tools.txt`'s versions, checked
  against `ci/tools.sha256`.
- yamllint at `ci/tools.txt`'s version, from PyPI's wheels (its own, pathspec's and PyYAML's, each in
  `ci/tools.sha256`), in `/opt/yamllint`: 2 MB. Ubuntu's older one is still in `/usr/bin`, hidden by it on `PATH`.
- Ubuntu's jq, in a layer of its own after those: shell scripts and their tests read JSON with it (simee's
  `scripts/ci`, which `shellTest` runs).
- repo-rules at `ci/tools.txt`'s version, checked against `ci/tools.sha256`, in a layer of its own after jq: a
  repository's tests of its own rules run it (simee's `scripts/test-repo-rules.sh`), and a job has no network.
- tlala at `ci/tools.txt`'s version, checked against `ci/tools.sha256`, for `verify({ check: "tla" })`.
- Go at `ci/tools.txt`'s version, checked against `ci/tools.sha256`, in a layer of its own near the end, for `goFormat`
  and `goTest`: 195 MB without its own tests and documentation (276 MB with; 70 MB to download; unpacked on a Mac,
  2026-12-28, `du -sh`). `go` is on every job's `PATH`.
- uv, likewise (33 MB unpacked), for `pythonLint`. ruff and mypy aren't in the image: each repository's `uv.lock` pins
  its own, downloaded in the fetch phase (92 MB unpacked for simee's, on a Mac, 2026-12-28, `du -sh .venv`).
- A `job` user (uid 1001). `mek job` starts as root, hands the source to `job`, and runs every command
  as `job`; the command also gets a network namespace with only loopback (`unshare --net`, then `ip link set lo up`: a new namespace's loopback is down, and Bazel's client reaches its server over it).
  What `mek job` runs itself, the steps before a command included, comes by its absolute path from `mek job`'s own `PATH` and
  gets none of the job's variables: `env` sets those, for the command alone.

Its layout on the machine: the source in `/work/src`, `HOME` and `CARGO_HOME` in `/work/home`, and what
only `mek job` reads (the fetch phase's signed URLs, a packed cache) in `/var/tmp/mek-job`, root's alone.

## A partitioned test builds once

`test({ partition: "m/n" })` starts n machines that each build the same thing and run every n-th test
([#407](https://github.com/tinkworks/mek/issues/407)). On simee's pull request 4609 (2026-12-20) the owner reported
its three `test` jobs at 266, 255 and 258 s, two of them partitions 1/2 and 2/2 that each built the same. Read on
2026-12-20 from the `mek` check's job table (`gh api "repos/auto-mobile-oss/simee/commits/<sha>/check-runs?check_name=mek"`,
heads 3ce8f7a, 730fbf2 and 92e5aa7), the partitions took 244 to 257 s; the table gives each passed job's total only, so how
much of that is the build is **not measured** (a warm slot's clippy command over the same crates was 85 s).

**When to turn it on:** only once every mek that may serve the repository has the table of
[splits](#split-by-recorded-time) (`mek_first_value`) and is steady. A rollback or a deploy to a mek without it, between two
shares of one commit, could mix splits: one share runs by time and the other by count, and a test is in neither.

**Building once is something a repository asks for:** `test({ partition: "m/n", archive: true })`. Without `archive: true`
nothing changes, whatever mek's settings, so a deploy changes no repository that didn't ask. With it, on a mek with a store
([the fetch phase's](#the-fetch-phase): `MEK_CACHE_*`):

1. **The build** is a job of its own, started by the first share's call: `cargo nextest archive --locked --offline <the
   call's build options> --archive-file ~/mek-tests.tar.zst`, with the fetch phase's `rustup show` and `cargo fetch`. When it
   passes, `mek job` puts the file to the store (`Spec::handoff`, `apps/mek/src/cmd/job/handoff.rs`) with one `PUT`, at most 4
   GiB (R2's single upload is 5). The report says how long that took (`publish_ms`, "publish" in the time line). It asks for
   a warm slot as a whole `test()` with the same options does, the same kind: cargo compiles the same for both, so what
   either left in the slot's `target/` is fresh for the other. With no free slot it gets a spare or a clean machine.
2. **The shares** are the call's other copies. Each waits for the build, then starts a machine that gets the archive before its
   command, runs `rustup show` only and then `cargo nextest run --no-fail-fast --archive-file ~/mek-tests.tar.zst
   --workspace-remap . --extract-to /cache --extract-overwrite --partition count:m/n`, with the call's `threads`, `ignored`,
   `filter` and `env`. Nothing is compiled and no crate is fetched. A share takes no slot. `mek job` downloads the archive
   while the source comes, straight into zstd and tar (`apps/mek/src/cmd/job/beside.rs`), and gives nextest the unpacked
   files instead (`--binaries-metadata`, `--cargo-metadata`, `--target-dir-remap`), so the archive is never on the disk
   beside what is in it. It is unpacked in a directory of its own and becomes `/cache/target` only once it is whole. An
   archive with a link, or anything but files and directories, is refused, as nextest does. A
   download that fails or crawls is tried once more, 1.5 s later. When the archive or the source fails, the other is ended first.
3. **Same paths:** paths compiled into tests (`env!("CARGO_MANIFEST_DIR")`, `env!("CARGO_BIN_EXE_*")`, `env!("OUT_DIR")`) lead
   where the build had them: every machine of the call has the source in `/cache/src` and cargo's target directory in
   `/cache/target`, where a warm slot has them (`Handoff::root`). A machine with no slot has no volume there, so `mek job`
   makes the directory on its own disk, unpacks the source in it and sets `CARGO_TARGET_DIR`; no mount is needed. The slots
   stay as they were, so this rebuilds nothing on them: moving theirs to `/work/src` would have cost each slot one cold
   build. A job whose source isn't there (a slot's checkout failed, and the tarball went to `/work/src`) ends with "mek
   handoff failed" before its command (point 6). `CARGO_TARGET_DIR` in the call's `env` moves `target/` where the share does
   not look: don't.
   `env!("CARGO")` is the toolchain's own path, on a slot `/cache/rustup/toolchains/<name>/bin/cargo`, while the image's
   toolchains are in `/opt/rustup`: on a machine with no slot `mek job` links `/cache/rustup` there (`handoff::toolchains`), and
   what its `rustup show` installs is at both paths. Compiling the image's path on a slot too would have meant another
   `RUSTUP_HOME` there, and one cold build for each slot. Two limits: a repository that pins no toolchain gets the image's
   default, which can be newer than the one a slot copied; and a share fetches no crate, so a test that has cargo build or
   resolve something with dependencies finds none.
   The e2e test `the_shares_of_an_archive_run_every_test_once` has a test of each of the four kinds, which pass
   with the archive extracted and the toolchains linked, and fail without.
4. **Which shares take one build:** the same build options (`packages`, `features`, `noDefaultFeatures`, `profile`, `env`,
   `incremental`, `workspace`), the same n and the same commit. Shares that differ in `filter`, `threads` or `ignored` share it
   too. The archive's key is in every dispatch key of its build and shares (`machines::dispatch_key`), so after a restart no
   job takes the machine, or the report, of another group's on the same commit.
5. **A build that fails is one failure.** The share that started it shows the build's own result and log tail; the others say
   they did not run because of it and start no machine. A build with no answer (its machine failed, not the code) is built
   again by the next share that asks, which is how a share's second attempt gets one; a share's own machine failing is tried
   again on the same archive.
6. **When the archive can't be handed over:** the store refuses the `PUT`, the file is over 4 GiB, a share can't get it, or the
   build or a share fails with less than 1 GiB free on its machine's own disk. The
   report says "mek handoff failed" and the call runs as it would without `archive`: its own machine builds and runs (on a
   warm slot, as before). The build's cost is then spent for nothing.
7. **A run that ends** (a newer push replaced it) while the build is on its machine starts no share. The build ends as it was.
8. **A fork's change and a merge group that isn't known to be one own pull request's get neither the build nor a share:** both start below `Context::dispatch`'s refusal ("no machine for this change").
9. **Without a store**, with `on: "mac"`, with no `partition`, or without `archive: true`: every machine builds and runs as before.
10. **Cost and time:** when the share that started the build ran on its own machine, the build's time line is on its
   check ("built once for every share"). What they cost is in mek's database, never in a check.

### Split by recorded time

`count:m/n` deals each binary's tests in turn, so a slow test lands where it falls. When main's own run has recorded how long
each test takes, the shares are split by that instead (`crates/mek-machines/src/split.rs`):

1. **Who records.** Only [main's own run](design.md#mains-own-run), once a week: the first push to main of the week runs the
   call too, on machines with no warm slot, as a slot holds what pull requests' jobs left. nextest writes a JUnit report there
   (`--tool-config-file`), and each share puts its tests' names and milliseconds to
   `times/<owner>/<repo>/main/<build options>/<n>/<week>/<m>`. That it tried is kept (`mek_first_value`), so a machine that
   fails isn't started again by every push. A pull request's job gets a URL to read those files and none to write one. A
   repository that sets its own `junit.path` in nextest's default profile records nothing.
2. **Who splits.** The machine that built the archive gets this week's times, or last week's. With none it stops there, for the
   price of a request or two. Otherwise it lists the built tests (`cargo nextest list`), gives each its time, an unknown one
   the median, and deals them out, the longest first, each to the share with the least so far. Most binaries go whole. Only the
   longest tests of a long one are named alone, as a command's arguments hold 128 KiB each. The shares wait for the list: how
   long it takes on simee's 18,405 tests is **not measured**, and the build's log says it ("the shares split the tests … (… ms)").
3. **What each share runs.** One nextest filterset (`-E`) in place of `--partition`. The last share's is "all but the others'",
   so a test that no list had still runs once.
4. **One split for a commit.** mek keeps the first split under the commit in its database (`mek_runs::Firsts`) before a share
   starts. Every share runs by what is kept: one that builds for itself (point 6 above), a second attempt, one after a
   restart, and one of a later round, where another share may keep its answer of this one. "By count" is kept the same way. A
   split is at most 128 KiB, mostly far less, one for each commit. A new one takes at most 20 old ones with it, never on a timer:
   those over 30 days old whose commit has no open run and none that ended in the last 30 days. So that a share's answer
   never outlives its split, a Re-run keeps none from a run that ended 29 days ago or earlier. A
   database that doesn't answer leaves the share with no answer, as a guess could lose a test.
5. **By count, as before:** nothing recorded, fewer than half of the tests known (a list that doesn't match), a share that would
   get no test, a list that fails or takes over 60 s, times that give no better split, no archive, or a call with `filter` or
   `ignored`.

Not measured: what it saves on simee, and whether simee's build fits a clean machine's disk in main's run. If it doesn't, nothing
is recorded and the shares go on by count.

**No test is lost or run twice:** every share runs nextest's `count:m/n` over the same archive, or its filterset of one split, so
they split one list, and a share that builds for itself (point 6) takes the same tests as it would from the archive. A property
test holds that of any list and any times (`every_test_is_in_exactly_one_share`). `the_shares_of_an_archive_run_every_test_once` builds a 17-test workspace as a
whole `test()` does, then into an archive with the command a machine runs, which compiles nothing more. It
moves the build's directories away and runs the three shares in fresh checkouts at the same path with no `target/`: the union
of what they ran is the `nextest list` of the archive, each once, and the output has no "Compiling".

**Who may read it:** the object is `handoff/<owner>/<repo>/<merge commit>/<key>` and is signed for that one object, so only the
jobs of that run's build and shares can name it. It is not main's cache, and no pull request writes what another run reads
([design.md](design.md#who-may-write-the-cache)). `mek job` ends the job's processes, then opens the file once without
following a link, checks that it is a regular file inside the job's home, and uploads from that descriptor, so a link the
command left is never read as root. Nothing deletes the objects: a lifecycle rule on `handoff/` that expires them after a day
does, as for `fetch/*/*/pr-*` (the owner's setting in the bucket).

**What it costs:** machines are performance-8x, 37 cents an hour, at least a cent a job. For n shares the build is paid once
instead of n times, and one more machine runs (the build's) with a transfer between machines: it saves `(n - 1)` builds and
adds one machine's start and source, and the archive's packing, `PUT`, `GET` and unpacking. Before its first test a share
pays its start, the longer of the source's tarball and the archive's `GET` (one stream) with its unpacking, and `rustup show`. Its
log says how long the archive took and how much of that came after the source; that part is in the check's `fetch phase`.
Which is more is a measurement after a deploy: a build's `command` plus `publish` against `start` + `source` + `fetch phase` of
the share's check, on the same pull request (the `Time:` line of each check).

**Known limits (each an issue):** a share's source token is made when its machine is dispatched
([#477](https://github.com/tinkworks/mek/issues/477)), not when the call is made: it has at least 20 minutes
left (`Tokens::MACHINE_MS`), as every job's has, and a machine that waits for a start longer than that, or a retry of the same machine long after, can
still find it expired. After a mek restart the first share asks the store with a signed `HEAD` (good for 5 minutes, used
once per key and run) whether the archive's object is there, and builds only when it isn't or the store can't say
([#478](https://github.com/tinkworks/mek/issues/478)). The object counts as whole when the store answers 200 with a length
from 1 byte to the 4 GiB `mek job` puts: the build puts it once, after it passed, with one `PUT` that names its length,
and a store makes an object of a `PUT` only when all of it has arrived. The name holds the repository, the merge commit
and the key, so it is no other run's. The archive's key holds the round when it is over 1 (round 1 keeps the key it had), so a re-run builds its own archive and a bad one doesn't outlive the press (docs/design.md, "Which answers a round may take"); the build's booking and machine are named by the dispatch key, which names the round too. With the archive there, no build is dispatched, but the build an earlier mek started may still hold a booking (an open one counts at its
maximum, and nothing else closes it): the first share looks it up by its dispatch key, in a task the shares don't wait for. None or closed:
nothing. Open with its machine running: stopped and paid at what it cost. Ended: paid at its cost. Gone from the provider: paid at the
most it could cost. Open and naming no machine: left to the [sweep](design.md#the-sweep), as one may have started all the same. A failure (the store of bookings, the provider) is logged and fails no share; the next share of
the key tries again, and nothing does on a timer. An archive deleted between the question and a share's `GET` makes that share run as
a call with no `archive` (point 6), never a green check without its tests. Not measured: the live cost of the `HEAD` on R2.
The archive is one file, not binaries stored by hash, which is what is left of #407. A build that got no slot has its machine's
8 GB disk for the source, the crates, `target/` and the archive, and a share has the same for the source and what
is in the archive: one that fills it costs its time, and then the call builds on each share's machine (point 6). `workspace` must be the Cargo workspace's root, not a member, or the shares fail.

## Several checks on one machine

`together({ checks: [...] })` ([design.md](design.md#several-checks-on-one-machine-together)) gives one machine a `Spec` with
`parts`, one for each check without an answer (`crates/mek-github/src/together.rs`, `apps/mek/src/cmd/job/parts.rs`).

The checks run in stages, by how much of the repository's code they can run (`commands::stage`):

| Stage | Checks | What of the repository can run |
| --- | --- | --- |
| 0 | `goFormat`, `shellLint`, `textLint` | nothing: the tools read the files; `mek tool text-lint` takes only the keys of `lychee.toml` that run no program and write no file (`LYCHEE_KEYS`), and lychee keeps no cache |
| 1 | `format` | a toolchain that `rust-toolchain.toml` names by `path` |
| 2 | `check` with `locked: true`, `features` | what `.cargo/config.toml` names, such as a `rustc-wrapper`, in their `prepare` too |
| 3 | `goTest`, `pythonLint`, `pythonTest` | their tests. `go vet`, part of `goTest`, runs none of it, but gives C in a package to gcc with the flags its `#cgo` lines ask for. `pythonLint` runs the programs `uv.lock` names, from where it says, and mypy the plugins its configuration names; in its `prepare`, uv may run the project's build backend |

`mek tool shell-lint` starts its longest calls first and gives shellcheck one script a call, as many at once as there are
processors; the log keeps the scripts' order. It cut them into one equal number for each processor before, and the scripts that
source a long one, neighbors by name, shared a call. On simee's 361 scripts (d31b6bf) shellcheck 0.12.0 takes 75.3 s of
processor time, 75 s in one call as in 361. On 8 processors the longest of the old calls was 30.5 s of it, and all of them
end after 9.4 s with a call each: the processor time of each script on an M-series Mac, 2026-12-29 (`shellcheck <script>`
under `wait4`), laid out on 8 processors by calculation, not timed on a machine. Without `external-sources=true` in the root's
`.shellcheckrc`, or with another configuration that may differ, the calls stay as they were: shellcheck then reports
SC1091 for a source that isn't in its own call.

In each stage first `prepare` runs, with the network, one check after another (a command that several checks of a
workspace name runs once), then the commands, all at once, each with no network. Every process of the job user is stopped
before the next stage, its `prepare` included, starts. So a check can't change the answer of one in an earlier stage, and
the answers a later run may reuse, `textLint`'s, `shellLint`'s, `goFormat`'s and `format`'s, come first. `format` can be fooled by the
repository's own toolchain, as it can on a machine of its own. A `prepare` that fails (`cargo fetch --locked` on a stale
lockfile) gives the checks that name it no answer, and no other.

`check` with `locked: true` reads a dependency's manifest at one commit, and stable cargo clones a git dependency's whole
history for it: with simee's one, that was most of its `prepare`. So in `together`, `mek tool shallow-fetch` first clones
them without history, with cargo's unstable `-Zgit=shallow-deps`, and puts the clones where stable cargo looks. The
ordinary `cargo fetch` then runs as before and checks and completes them, and stable cargo alone gives the answer. If the
shallow fetch fails (a toolchain without the flag, a stale lockfile), what it left is removed, and the ordinary fetch clones all of it. On
an M-series Mac, 2026-12-29, `cargo +1.99.1 fetch --locked` of a crate with only that dependency, into a new `CARGO_HOME`,
took 41 s and 69 s with the flag and 116 s and 150 s without, in turn, on a slow network; the clone is 132 MB instead of
318 MB (`du -sk`). It isn't timed on a machine yet. A `together` with `features` clones whole: a dependency's build script
could tell the difference. So does a check on a machine of its own, whose warm slot keeps its clones.

The parts share the longest of their time limits. One still running at its end is stopped and fails; one that ended
keeps its answer. Each part's output is kept apart, up to 481 KiB of it in whole lines, and goes to mek when all have ended, so
nothing of it shows before that. mek cuts the job's log at lines that hold a random mark, which only `mek job` and mek
know.

A part with no answer (its `prepare` failed, its command didn't start, or the machine went away) gets its second
attempt as any job does; those of one call share the second machine too. The first check of the call carries the
machine's cost, the others zero; every check shows the machine's times and how long its own command took.

A `together` machine takes no warm slot: a spare or a clean machine.

## The fetch phase

A job that needs downloads gets them before its command, with the network on, and then runs offline
([#230](https://github.com/tinkworks/mek/issues/230), the owner's decision; `crates/mek-machines/src/fetch.rs`,
`apps/mek/src/cmd/job/fetching.rs`). In order, all before the command:

1. **Restore.** The spec's `fetch.cache` has signed `GET` URLs for the cache's levels, the job's own first. The
   first that answers is streamed through `zstd` into the job's home; a level that is missing or breaks partway
   leaves nothing behind.
2. **Downloads.** Each file mek pins (`fetch::SDK`, `fetch::BAZEL`) is fetched with `curl`, checked against its
   SHA-256, and put in the home: a program in `~/bin`, an SDK package's zip unpacked under `~/android-sdk`. One
   already there from the cache, with the same SHA-256 beside it, is skipped. A pipeline names a package, never a
   URL; adding one is a mek release.
3. **`prepare`.** The spec's commands, as the job's user, with the network: for Bazel, `bazel fetch` of the job's
   targets into the repository cache, then `bazel shutdown`, so the build's server doesn't keep this phase's
   network.
4. **Save.** Only when nothing was restored: every process of the job's user is ended, the cache's directories
   are packed and put to the job's own level with a signed `PUT`. Nothing the command does afterwards reaches the
   cache.

The command then runs with only loopback, `--nofetch` for Bazel. In `prepare`, the command and the environment's
values, a leading `~/` is the job's home.

**The key** is a SHA-256 over the files that declare what is fetched (`.bazelversion`, `MODULE.bazel`, its lock,
each `include()`d module file and `lock_file`), the downloads and the `prepare` commands. A key that misses a file
costs downloads, never a wrong build: Bazel's repository cache is addressed by each file's own SHA-256, and the
fetch phase still runs after a restore and gets what the cache lacks.

**The levels** follow [Who may write the cache](design.md#who-may-write-the-cache): a run of main reads and writes
`fetch/<owner>/<repo>/main/<key>`; a pull request reads its own level, then main's, and writes only
`.../pr-<n>/<key>`. What `bazel fetch` runs is not only mek's code: a repository's module extensions and
repository rules run in that phase, as the job's user, with no secret on the machine. What they leave reaches
only their own level, and main's only from main.

**The objects** of a level are the packed `tar.zst` cut into parts of 4 GiB, `<key>.tar.zst.0` to `.7` (one `PUT`
each, under R2's 5 GiB for a single upload), and `<key>.manifest`, which names each part's length and is written
last: a save cut off partway leaves no manifest, and the level counts as missing. A cache over 32 GiB packed isn't
saved, and the log says so. simee's Android repository cache was 5.9 GB packed on 2026-12-19 (the
`mek / bazel` check's log on simee#4428), over the single object's 4 GiB that came before.

**On a warm slot** the cache's directories under `~/.cache` are the volume's, and `~/.cache/mek-fetch-key` records
whose they are. The same key: nothing is restored or saved. Another key: nothing is restored (the fetch adds what
that cache lacks, which beats unpacking gigabytes over it), and the save runs only when the job's level has no
manifest yet. On a slot the parts are cut on the volume, not the 8 GB root file system. A slot that holds no cache yet
restores one as a clean machine does, but `~/.cache` is a link there, which tar doesn't unpack through: the level is
unpacked in `~/.cache/mek-restore`, on the volume, and its directories are moved into place.

**A store that stalls** doesn't hold a restore: a level that sends under 1,000 bytes a second for a minute is broken, and
the next one, or a fetch, takes its place.

**The store** is any S3-compatible bucket, Cloudflare R2 first (no charge for traffic out). mek signs one URL per
object and method (AWS Signature Version 4, `crates/mek-machines/src/store.rs`, checked against AWS's own example)
and never carries the bytes. Its variables, all needed, none with a default: `MEK_CACHE_ENDPOINT`
(`https://<account>.r2.cloudflarestorage.com`), `MEK_CACHE_BUCKET`, `MEK_CACHE_KEY_ID`, `MEK_CACHE_SECRET`, and
`MEK_CACHE_REGION` (default `auto`). Without them a job downloads everything every time. A pull request's
level is `pr-<number>`. A merge group that has a machine reads
main's level and writes nothing.
Main's level is written by the run that a push to the default branch starts, and only by it
([Main's own run](design.md#mains-own-run)). A pull request's level
should go when it closes: a lifecycle rule on `fetch/*/*/pr-*` that expires objects after 14 days does that
without mek asking the store anything.

**For simee's `ondevice-android`** the cache holds Bazel, two Android SDK packages and Bazel's repository
cache. Measured on 2026-12-19 from a cloud dev container, by a `HEAD` of each artifact in
`ondevice/android/maven_install.json` at simee bfaa080: the 262 of its 474 Maven artifacts served by Google's Maven
are 82 MB. Not measured yet: the other 212, on Maven Central, and Robolectric's 12 `android-all-instrumented` jars
(Central redirects to a host that container couldn't reach), Bazel, the SDK packages and the JDK Bazel fetches. A
run of the job on a machine puts the cache's packed size and the restore, download and save times here; the
report's `restore_ms`, `download_ms` and `save_ms` carry them.

### Crates and git dependencies

Off unless `MEK_CRATE_CACHE` names the repository ([hosting.md](hosting.md)). On tinkworks/erk it took 3.1 to 4.6 s off the fetch phase of
each of the eight jobs that fetch crates, and 4.1 s off the longest (11.72 to 7.65 s): the `Time:` lines of one check without it
(erk#225, 2027-01-02 00:06 UTC) and one with it (erk#227, 00:54 UTC).
Before naming a repository, check that its copy fits the time limit below (spectra's `desktop`, 179 MB, has 11 s: 16 MB/s), that
no build script of its git dependencies reads their history (below), and that it uses no registry with a git index, as `tidy` checks only `git/db`. With it a job on a clean machine restores what cargo downloaded
for main before its `cargo fetch`, and downloads the difference only (`crates/mek-github/src/crate_cache.rs`,
`apps/mek/src/cmd/job/crates.rs`). A warm slot has a cargo home of its own and restores nothing. Nor do a Windows
target's jobs, whose cache is cargo-xwin's SDK, and the checks of a `together`.

- **What is kept:** `registry/index`, `registry/cache` (the crates as they came) and `git/db` (the bare clones) of the job's
  `CARGO_HOME`. Not `registry/src` and `git/checkouts`, which cargo unpacks again, and not its configuration or credentials.
- **Git dependencies without their history.** main's job runs `mek tool shallow-fetch` first ([above](#several-checks-on-one-machine)), so a
  kept clone has one commit. Stable cargo takes it, offline too, and a pull request that names another commit of the dependency downloads what is
  missing (10 s for rune, 12 s on a whole clone; busy Mac, cargo 1.100.1, 2027-01-02). The price: a build script that counts a git dependency's history (`git describe`,
  `git rev-list --count`) sees one commit on such a machine. None does in what erk, reseetz, spectra and tot build (their git dependencies' `build.rs`
  searched for `git`, 2027-01-02: only rune-cli's has it, and none of them builds rune-cli).
- **One copy** for each workspace, main's newest, as `fetch/<owner>/<repo>/main/crates-<hash of the workspace>`. Its manifest
  names the SHA-256 of the `Cargo.lock` it is of, and the digest's first digit is in the part's name, so that two saves of main for other lockfiles
  write one part only when that digit agrees (1 in 16); the checks below then apply. A pull request that changes `Cargo.lock` restores the same copy. A job that reads while
  main writes finds a part of another length or SHA-256 than the manifest says and fetches everything. The SHA-256 is compared
  once the archive is unpacked and before anything of it is used; until then it is in a directory of its own. It is no protection
  from who can write the bucket, as the manifest is beside the part.
- **A copy from before the SHA-256** (2027-01-02) is used by no job. main's run saves it anew at the repository's next push to main, whatever that
  changes; until then each job downloads its own.
- **A save that fails** leaves no copy: main's job first writes a manifest that names no part, then the part, then the manifest. So a part never
  stays with another's manifest, which jobs would refuse and main take for whole. The price is that an older `Cargo.lock`'s copy is gone too, and for the seconds
  of each save there is none. Jobs download their own until main saves again: at the next push with another `Cargo.lock`, or the first after
  mek's next start.
- **Not noticed:** main asks only whether the part is there, not what is in it. One that the store damaged later, or that two jobs
  of main wrote at once across a deploy, is refused by each job until `Cargo.lock` changes.
- **Who writes it:** main's own run alone ([design.md](design.md#mains-own-run)), from its first call that fetches the workspace's crates, and only when
  main's `Cargo.lock` isn't the copy's. That job takes no slot, restores nothing and saves before its command runs. Its command then runs too, so
  a changed `Cargo.lock` costs a whole `lint` or `test` more for each workspace. When saving fails, mek tries again for another
  `Cargo.lock` or after its next start, not at every push. Jobs of pull requests and merge groups have no URL that writes.
- **Who reads it:** jobs of the same repository. A machine has no credentials for git or a registry, so a private dependency is
  in no copy unless its repository's own job could download it.
- **A copy that is slow or bad** costs seconds, never the job. A restore ends after 6 s, or what it takes at 15 MB/s when that is longer, up to 20 s (so a copy over 300 MB has to come faster than 15 MB/s), or 2 s under 1 MB/s (2 s for the manifest), an upload after 60 s, or 10 s
  under 1 MB/s. When cargo refuses what was restored, its home is emptied and `prepare` runs once more without it.
- **What is checked.** Cargo checks a crate's SHA-256 when it downloads it, and never again: a changed `.crate` in
  `registry/cache` is unpacked and compiled without a word. So `mek job` compares each restored crate with the job's `Cargo.lock` and removes
  the others; if it can't, it removes all. Git objects cargo checks itself, offline too: another content under a blob's id ends
  the fetch with "object hash mismatch", and the commit is the one `Cargo.lock` names. (Both tried with cargo 1.101.0 on a Mac, 2027-01-01, on copies of
  erk's.) `mek job` keeps
  and uses no link, no hook of a clone and no clone whose `config` has other keys than libgit2 writes. Nothing checks the index (its checksums must agree with
  `Cargo.lock`'s, its features needn't). What protects it is that only main writes.

Measured on a Mac under load, 2027-01-01, `cargo fetch --locked` into an empty home against the kept parts unpacked and `cargo fetch --locked --offline`, 3
runs each. The download from the bucket isn't in it.

| | Packed | Empty home | Unpack + fetch |
| --- | --- | --- | --- |
| erk | 35 MB | 6.4 to 6.9 s | 1.5 to 2.3 s |
| reseetz | 38 MB | 5.8 to 9.2 s | 3.3 to 3.6 s |
| spectra | 56 MB | 8.2 to 11.5 s | 3.5 to 4.8 s |
| spectra's `desktop` | 268 MB | 22.5 to 26.5 s | 6.4 to 9.3 s |

Packed with the history and without it (`tar | zstd`, `cargo fetch --locked` into an empty home, 2027-01-02):

| | With | Without |
| --- | --- | --- |
| tot | 31 MB | 26 MB |
| reseetz | 38 MB | 33 MB |
| spectra | 56 MB | 48 MB |
| spectra's `desktop` | 267 MB | 179 MB |

On mek's machines, in the checks of pull requests from 2026-12-28 to 2027-01-02, before any of this: the whole fetch phase of spectra's longest
job took 25.4 s (median of 14 pushes), and `cargo fetch` in simee's `desktop`, which has rune too, 46.8 s (median of 19 jobs); the Mac's 22.5 to
26.5 s above are for the fetch alone. mek's other caches came at 31 MB/s (144 MB in 4.6 s) or faster, at which 179 MB take 5.8 s. What a
restore saves is measured on a machine for erk only.

With the copy of an older `Cargo.lock` of reseetz (1,909 lines differ) the fetch took 1.8 and 2.0 s, against 5.6 and 5.7 s.

**What is left of `cargo fetch`** after a restore, 2.3 to 2.5 s on erk's machines (erk#227), is no download: its log
names none. It is unpacking the crates of every target and checking out the git dependencies; on a Mac the offline try, the first, passes. Measured on a busy Mac on 2027-01-01 with cargo 1.101.0, erk
at 30d044f, `cargo fetch --locked --offline` in a new `CARGO_HOME` that holds what is kept, 3 runs each:

| | Seconds |
| --- | --- |
| With what is kept | 1.75, 1.81, 2.50 |
| And `registry/src` there | 0.65, 0.72, 1.17 |
| And `git/checkouts` there | 1.14, 1.16, 1.26 |
| And both there | 0.17, 0.17, 0.19 |

None of these is worth a second, so none was done:

- **Keep what is unpacked.** The copy grows from 35.3 to 63.5 MB, and unpacking it took 1.5 to 4.8 s, not 0.1 to 0.2 s. Nothing
  would check it either: cargo reads `registry/src` and `git/checkouts` as they are.
- **Fetch for Linux alone** (`--target x86_64-unknown-linux-gnu`): 0.6 to 1.0 s less (1.16 to 2.00 s against 1.74 to 3.00 s in the same rounds), and a command that
  reads every target's crates, as `cargo metadata` does, then unpacks the rest.
- **Unpack the crates side by side**, outside cargo: `tar` took 0.3 to 0.6 s for 8 at once and 1.0 to 1.7 s for one after another.

The log says how long each try of the fetch took and how it ended.

### Crates through muztazh

[muztazh](https://github.com/tinkworks/muztazh) is a registry in front of crates.io that holds back a version that is too new or known to
be bad ([#704](https://github.com/tinkworks/mek/issues/704)). Off unless `MEK_MUZTAZH_SECRET` is set and `MEK_MUZTAZH_REPOSITORIES` names the
repository ([hosting.md](hosting.md)). Then a job on a clean machine fetches its crates there (`apps/mek/src/cmd/job/muztazh.rs`), before
`prepare`, whose own `cargo fetch` finds them all.

**Never** for a fork's change, and never on a warm slot, which keeps cargo and its home
between jobs. Nor for what fetches more than the crates of the job's own workspace (`sets` with another
`workspace`, the checks of a `together`) or without a source of its own workspace, `check({ locked: true })`: those go to crates.io as before.

What each rule is for: a token reads every crate muztazh has for 15 minutes, and it is for the fetch alone.

- **mek's server asks** for the token when it starts the machine, with its own secret, and gives it to the machine once (`POST
  /machine/jobs/{id}/crates-token`). The spec says only that there is one. A job that turns out to need none says so before
  `prepare` (`DELETE`, the same route), and mek gives none out after that. A job that was already on its machine when
  posted gets none: one that then asks ends as one the machine couldn't run.
- **The machine asks mek** only after `cargo fetch --offline` failed: when the restored crates are all there is to get, no token is used.
- **No token after `prepare` began.** A fetch that fails with restored crates is tried again without them before it. When
  `prepare` itself fails, a job whose crates came through muztazh ends.
- **`cargo fetch` runs** before any command of the spec and after every process of the job's user was ended, and again so after it. Its folder
  is empty and the job's user can't write there, so cargo reads no configuration of the repository's and rustup no toolchain file.
  `mek job` reads the toolchain file, and names the toolchain. One with a `path` fails the job. The source, its
  index and the credential provider come by `--config`, the token by cargo's variable for it. None of the spec's variables is set.
- **The log** never has the token: of all that cargo prints, a line ends where `mzj_` or a part of the token's secret begins.
- **Afterwards** `CARGO_HOME/config.toml` names the source and its index, without a token, so that the job's commands look for the
  crates where they are. A repository whose own `.cargo/config.toml` replaces crates.io wins over that.

**crates.io stands in** only when muztazh can't be reached, or answers 401 or a 5xx whose text doesn't have `muztazh-held:`. `mek job` asks muztazh itself to
know: what cargo prints is the repository's to shape. The log says so in capitals, and a 401 as a setup error. Every other failure fails the
job, a token that mek gave out already included: a held version with its name, when it may pass and what to do; "no matching version" with the remark that one may be held.

**With the crate cache**, the index is in the name of the copy, as cargo 1.101.0 names three directories by it: crates.io's are
`index.crates.io-1949cf8c6b5b557f` under `registry/index`, `registry/cache` and `registry/src`, another index's have its host and another hash (seen
2027-01-01). Those of git dependencies stay the same. Main's run writes a copy for each source that its jobs fetch from, through that source. So a job never
downloads a copy of the wrong source: there is none by its name, which the log says ("cache level 0") after one request for a manifest, and
the job fetches everything. That is so from the switch until main's next run has saved. After crates.io stood in, nothing is
saved, and a job that had restored crates fetches them all again. The copy's git dependencies have their history: `mek tool shallow-fetch` comes after
this fetch and finds them there. A version that was let through and is found bad later still comes out of the copy.

**Compiled dependencies** depend on that directory too: cargo builds them again when the source changes. Measured on a busy Mac,
2027-01-01, cargo 1.101.0 with 8 jobs, `cargo check --locked --offline --workspace --all-targets` of erk at 0fa0117 in one target directory,
against a stand-in for muztazh on localhost:

| | Crates checked | Seconds |
| --- | --- | --- |
| From crates.io, empty | 50 | 11.56 |
| Again | 0 | 0.05 |
| From muztazh | 49 | 9.59 |
| Again | 0 | 0.05 |
| From crates.io again | 49 | 9.75 |

A warm slot stays with crates.io, so it throws nothing away. [Compiled dependencies](#compiled-dependencies) kept for clean machines name the source in
their manifest (`source`), so a set of the other source is a miss. Main makes a set again only for other files or another image: after
a repository's switch every job misses until then. A job that goes through muztazh downloads its set after the fetch and not beside it, as the
fetch runs with no other process of the job's user.

**The time it adds** is in the log of each job: the whole, and the part that went on the token. The `--offline` try is 0.04 s without
crates and 0.14 to 0.28 s with them (same Mac, day and erk, 3 runs each). The token is asked for while the machine starts, so a
job waits for one request to mek. Not measured yet: that request and muztazh's own speed, from a machine.

### Compiled dependencies

A trial, off unless `MEK_BUILT_DEPS_TRIAL` names the repository ([hosting.md](hosting.md)). Main keeps what cargo compiled of the
dependencies, a *set*, and no check uses one yet: a pull request's job runs as it does today and counts, and then runs once more with main's set.
mek logs what differs and posts nothing (`crates/mek-github/src/built_deps.rs`, `crates/mek-machines/src/built.rs`,
`apps/mek/src/cmd/job/built.rs`). `coverage()` alone for now, on mek's own machines.

- **What is kept:** of `target/`, what cargo built of the packages that `Cargo.lock` takes from a registry or from git, build scripts'
  output and proc macros too. At most 600 MB packed and 3 GB unpacked, in up to 8 parts that are downloaded and unpacked side by side. Jobs have no
  secret in their environment, so none gets into a build script's output.
- **What isn't:** the repository's own crates, those at another path, incremental state, and anything with a link in it. A `[patch]` to a local path is
  the repository's own code: `Cargo.lock` gives it no source. Cargo compiles it in each job, and then the dependencies that use it.
- **Who writes it:** main's own run alone, when its set is of other files or another image. Its job compiles and runs nothing, takes no slot, starts with no
  `target/` at all (it doesn't build on the set before), and saves after the command passed. Its answer is neutral and never reused. When it fails, mek
  tries again for other files or after its next start. Jobs of pull requests and merge groups have no URL that writes.

The name picks the set, the manifest says what it was made of, and then cargo decides for each crate. A wrong hit would be something that changes what is
compiled and that neither sees. Cargo sees the version of rustc, features, profile, `RUSTFLAGS`, target, the graph of the dependencies, and what a build script declares. So the
name and the manifest have the rest, and much of that again:

- **The name** is a hash of the workspace and of the command that only compiles: packages, features, profile, every `runs`. What changes nothing of the
  build (`filter`, `ignored`, `threads`, `floor`) is left out. There is one set of each name, main's newest: nothing piles up.
- **The manifest** has a line for each of these. A job compares them with its own before it takes anything, and one difference is a miss, which the log names:

| Line | What it is | Why |
| --- | --- | --- |
| the format | a version number of mek's own | raising it drops every set at once |
| `config` | every `rust-toolchain(.toml)` and `.cargo/config(.toml)` of the repository, by git's blob ids | what they may say at all is below |
| `lock` | every `Cargo.lock` and `Cargo.toml`, the same way | with its checksums, patches and profiles |
| `image` | the Dockerfile, the pinned tools (cargo-llvm-cov, nextest), toolchains and packages, and the packages the job sees | mek's server can tell it before a machine starts |
| `system` | the machine's own list of installed packages and their versions (`dpkg`'s) | the image's recipe (`image`) pins no version of the C compiler, linker, libc, cmake or pkg-config, and `ring` compiles C |
| `compiler` | `rustc -vV` and `cargo -vV`, which name their commits | a channel such as `stable` moves |
| `place` | the whole environment of the command, and the path of `target/` | build scripts read `CC` or `CFLAGS` without saying so, and write paths down. mek clears the environment and sets the same for both jobs; `CARGO_HOME`, `HOME` and the checkout are in it. One that asks for `native` code or names a file of the repository means no set |
| `cpu` | the architecture, and the processor's flags from `/proc/cpuinfo`, which have to be equal; not its model | a build script can look at the machine, and Fly's hosts differ. How often that is a miss, the trial shows |
| `source` | where cargo has the registry's crates from: crates.io, or what mek's own configuration in the job's home puts in its place | cargo unpacks the crates in a directory named by it, and would compile them all again |

- **The repository's cargo configuration** can change what is compiled without cargo or the manifest seeing it: a changed file of a vendored
  source (`[source]`, `paths`) compiles nothing again, `include` reads files of any name, and a build script may read a file that `[env]` names. So only keys known to be harmless
  may be in it, without a path in their values (`apps/mek/src/cmd/job/harmless.rs`). Any other key means no set, neither saved nor taken, and the log names it. So does a link in place of `.cargo` or of a file that counts:
  git's id of a link doesn't tell what is read through it.
- **The image's digest isn't a line:** each deploy of mek builds the image anew under a tag of its own, so main would compile again after every deploy. What is in
  the image and matters here is in `image`, `system` and `compiler`.
- **Another `Cargo.lock`:** `lock` is a line of its own, so taking main's newest set for another lockfile would change who takes a set and not what is stored. It is a
  second step behind its own switch, and isn't built.
- **What the wrapper does:** clippy's driver comes with the compiler's commit. `cargo llvm-cov` is pinned in the image, and its `llvm-cov-target` is part of the
  paths in the set. The same `mek tool` command compiles in both jobs.

Restoring, beside the source and the fetch phase:

- Each part's SHA-256 (of the tar in it) is in the manifest, as is the job that made it, so parts of two sets never mix. Main first puts a manifest that says there is no set, then the parts, then the new manifest. The parts are unpacked as they arrive, by the job's user, into a
  directory of their own. Nothing of them is used until every hash, every length and every line agrees. Hashing before unpacking would need the whole set on the disk twice.
- mek reads each tar on its way to the program that unpacks it, and judges a header before it goes on (`crates/mek-machines/src/plain_tar.rs`): only plain files and
  directories, no path outside `target/`, no path twice in all the parts, no special mode bits, no header that two readers of tar could take for different things. It counts bytes
  and files as they come and stops at the limit. The directory is one only the job's user can open, and none of the repository's code has run by then.
- Once it is unpacked, anything that isn't a dependency's, such as a crate of the repository, refuses all of it. A name that the repository's own crate and one from a registry share is
  in no set. Then the directory becomes `target/` by one rename. Whatever fails, all that came is deleted.
- The download ends after 4 s plus a second for each 20 MB.

**The trial** runs for the first attempt of a pull request's own job, after it, one at a time, on a clean machine, and costs about that job's price again. Without a
set that fits it runs nothing. It compares the end and the exit code, each test's name and result, warnings and errors, and the repository's own crates
compiled. To measure it, name a repository, let main's run save and read "compiled dependencies tried" in mek's log: the times of both, the set's download, and how
many crates from elsewhere cargo still compiled, which is 0 when it took the whole set.

A trial that took no set logs which line of the manifest differed, so the log also tells what `cpu` costs.

Once sets count for checks, a comparison stays on: a proposal is the first job that takes each new set, and one job a day for each repository. A wrong set would show at its first use, and
what depends on the machine only now and then. For a job of a minute and a set a day that is about 2 machine minutes a day for each repository. That comes with the change that makes sets count.

Measured on GitHub's `ubuntu-24.04` (4 cores), 2027-01-01, three rounds: dependencies fetched anew into an empty cargo home and git checkouts made anew before
each. The command only compiled: `cargo llvm-cov nextest --no-report --workspace -E 'none()' --no-tests pass`, `cargo nextest run --workspace --cargo-profile ci` with the
same `-E`, and `cargo clippy --workspace --all-targets --profile ci`, without and with `--all-features`. The download isn't in it, and unpacking was one stream, not 8 parts.

| | Packed | Empty `target/` | Unpack | With the set | Crates from elsewhere compiled |
| --- | --- | --- | --- | --- | --- |
| erk, coverage | 34 MB | 18.9 to 19.6 s | 0.2 s | 10.4 s | 0 |
| erk, clippy (two feature sets) | 22 MB | 20.9 to 21.1 s | 0.2 s | 8.4 to 8.8 s | 0 |
| erk, test | 34 MB | 25.5 to 25.7 s | 0.2 s | 11.6 to 11.7 s | 0 |
| spectra's `desktop`, test | 441 MB | 146 to 149 s | 5.5 to 6.8 s | 40.5 to 41.3 s | 0 |

Not measured, and not proven: a machine of mek's. The jobs ran in tests alone, with the real cargo and a fake machine provider.

### The remote cache

A Bazel job's command has no network, so it reaches grotz (tinkworks/grotz) through `mek job`
(`apps/mek/src/cmd/job/proxy.rs`, #59): a unix socket at `~/.mek-cache.sock` that `mek job` serves from outside the
command's network namespace, forwarding each gRPC call over one HTTP/2 connection to `<GROTZ_APP>.flycast:8081`,
Fly's private network, where traffic within `iad` isn't billed and `.flycast` wakes grotz. `bazel()` adds
`--remote_cache=grpc://mek-cache --remote_proxy=unix:~/.mek-cache.sock --remote_upload_local_results=false` before
the targets. The proxy adds `x-grotz-key` and `x-grotz-client: <owner>/<repo>/mek` to every call, replacing any the
job sent, so the key is in the spec's fetch phase only and never in the command's arguments, environment or log. It
answers `UpdateActionResult` with `PERMISSION_DENIED`: a pull request reads what main's builds left and writes
nothing. Whose grotz it is comes from the repository's tenant (#268): the tenant's `grotz` setting is the name of its
Fly app, always in mek's own organization and always `grotz-*` (`mek_core::grotz::valid_app`, checked when the setting
is stored and again when it is read, so a setting can't point a key or a job at another app), and no two tenants hold
one name, now or after: a name is a tenant's once mek makes the app or the operator assigns it, and stays its own, also unset, until the app is gone ([settings.md](settings.md#whose-a-grotz-name-is); without a database, mek's memory holds who owns a name, and a restart forgets it). Its key is `HMAC-SHA256(MEK_GROTZ_ROOT, "grotz-key/v1/" + app)` in hex (`mek_machines::grotz`), derived for
each job's spec and stored nowhere. Each job's spec reads the repository's settings from the store, a query of its own; no Fly call. A tenant with no
grotz gets the fallback, the variables `GROTZ_APP` and `GROTZ_KEY` (both needed, no default), which keeps working until
every tenant has its own. A tenant that has a grotz never falls back: with no `MEK_GROTZ_ROOT`, a stored name that isn't
`grotz-*` (the read answers an error, not "no grotz") or a settings read that fails, its jobs build with no remote cache. Without any of them Bazel jobs build with no remote
cache. (Making the apps is #270.) Before the command, `mek job` makes one `GetCapabilities` call upstream (5 s at most): Bazel stops a
build whose remote cache won't answer it, so when grotz doesn't, the job drops the remote flags, says so in its
log and builds without the cache. grotz's app needs a flycast address and a plain HTTP/2 service on 8081 for
this route (`fly ips allocate-v6 --private` on grotz's side).

## Measured

On 2026-12-19, in a cloud dev container (x86_64), built with `docker build -f ci/machine/Dockerfile .`:

| What | Value |
| --- | --- |
| Image, unpacked | 3.54 GB: packages 1.18 GB, two toolchains 1.3 GB, mek 34 MB, nextest 37 MB |
| Image, gzip -1 (`docker save \| gzip -1 \| wc -c`) | 897 MB: a Fly host pulls this once, then keeps it |
| Cold build | about 3 minutes; a deploy that changes only mek rebuilds the last layers |
| The machine functions' tools (2026-12-19, layers built alone on `ubuntu:24.04` with `docker build`) | 70 MB unpacked: shellcheck 16 MB, shfmt 3.6 MB, actionlint 6 MB, zizmor 40 MB, cargo-llvm-cov 4.6 MB; yamllint 47 MB on a bare Ubuntu with its Python, less here where packages.txt has python3 |
| mek's list (ffmpeg, mold, nasm), 2026-12-20, the layer built alone on the base and packages.txt's layer for linux/amd64 on an arm64 Mac (`docker build --platform linux/amd64`, then each layer's size in `docker save`'s output) | 435 MB unpacked, 157 MB gzipped, nearly all of it what they depend on (their programs are 23 MB, `du -sm /opt/mek`); packages.txt's layer without them is 718 MB, 244 MB gzipped. The image had all three before, in that layer |
| A job: repo-rules at 03c924e, `cargo fetch --locked` then `cargo nextest run --offline` | 11.4 s in all: spec 4 ms, fetch and unpack 1.4 s, prepare and run 9.4 s; 49 of 50 tests passed |

The test that failed reads `git ls-files`: a tarball has no `.git`. A job that reads git gets one on any machine
([Git on every machine](#git-on-every-machine)).

## Shell script tests

`shellTest` runs a repository's scripts as many at once as the machine has processors (`mek tool shell-test`). The log
has each one's output with its time, the failed ones last with their exit code or signal, then the five slowest.

- **Lists are files of the repository's.** `excludeFile` and `firstFile` each name a file with a path a line, from the
  repository's root (`scripts/test-x.sh`; not `./`, `..` or an absolute path); `#` starts a comment, and what follows a
  `|` is for people (why, or where the script runs instead). They are files, and not lists in the pipeline, because a
  repository's own runner can read the same ones (simee's `scripts/script-tests-exceptions.txt` and
  `scripts/script-tests-slow.txt`): two copies would drift apart. A list that is missing, or has an entry of another form
  or for a script that is gone, fails the job, and no script runs. `exclude` still takes globs.
- **What didn't run is in the log:** the scripts `exclude` and `excludeFile` left out, and each entry of `firstFile` that
  is left out or that no glob of `paths` matches. They are named at its start; the total at its end, which a check shows,
  has how many were left out.
- **Long output is cut at its start,** at 64 KiB for a script that passed and 512 KiB for one that failed: mek keeps the
  first 8 MiB of a job's log, and the failures are its last lines.
- **`firstFile`** is for the slowest scripts: one that starts last sets the time of the whole job.
- **A missing tool fails.** When a comment above a script's first command says `# needs: jq python3` (apart by spaces or
  commas) and the machine lacks one, the script doesn't run, and the job fails and names the tool. A program of
  [mek's list](settings.md#packages) that the repository's `packages` setting doesn't name is missing too. A script that
  skips a part by itself without saying so still passes: declare what it needs.

## Git on every machine

`shellTest` runs scripts that read git (`git ls-files`, `git archive HEAD`, `git check-attr`). A tarball has no
`.git`, so until [#410](https://github.com/tinkworks/mek/issues/410) the function waited for a slot, whose checkout
has one: on simee (4 slots) a shell test held a slot for 379.80 s on pull request 4590 (2026-12-20), and when none
came in about 4 minutes the job was refused and the verdict went red for no fault of the change.

Now a job that reads git (`Spec::git`, set by `commands::needs_git`) takes a spare or a clean machine like any
non-build, and its machine fetches the commit with git instead of the tarball (`checkout::git_source`):
`git fetch --depth=1` of the merge commit by URL, with the job's token in git's environment, then a checkout.

So does a job whose files aren't its commit's tree otherwise ([The commit's own files](#the-commits-own-files)). A warm
slot has always used git.

- **Offline:** the shallow fetch brings the commit's blobs, so every object is in `.git` and `git status`, `diff`,
  `ls-files`, `archive HEAD` and `check-attr` answer with no network (the tests run `git` in a `unshare -rn`
  namespace on simee, and a unit test deletes the origin first). A partial clone (`--filter=blob:none`) would fetch
  blobs lazily at checkout, which a job with no network can't.
- **Credentials:** none in `.git`: no remote (the URL is an argument), no promisor, no configured header, no hooks
  (`init --template=`); a unit test looks for the token in every file under `.git`. The history is one commit.
- **A failure** to fetch is `Broken` with "preparing git for the job failed (mek's own step, not the repository's
  tests)", never a tarball without the `.git` the job needs, so a red `shellTest` is the repository's.
- **A slot** that runs a job that reads git keeps using its checkout's `.git`.

Measured on 2026-12-20 for simee at efcc966 (13,913 files, a 64 MB tarball), from a cloud VM in Oregon on a public
connection with no token. It is not a Fly region, so these show the relative cost; the job's own region is still to
measure after the deploy (`phases.source_ms` in the job's report):

| Source | Time | Bytes |
| --- | --- | --- |
| Tarball: download, then unpack | 4.8 s + 1.8 s | 63.8 MB |
| `git fetch --depth=1`, then checkout (**used**) | 3.7 s + 1.4 s | 64.5 MB in `.git` |
| `git fetch --depth=1 --filter=blob:none`, then checkout | 0.5 s + 9.5 s | 0.6 MB, then the blobs one request later |
| `git fetch --filter=blob:none` (all commits and trees), then checkout | 0.6 s + 6.8 s | 6.1 MB, then the blobs |

The shallow fetch with blobs costs about the tarball's time and, being one transfer, doesn't depend on more round
trips. The blobless options are slower in total, because the checkout's blobs come in a second request, and leave
a promisor that fails offline unless the checkout fetched everything. mek's own mirror ([#51](https://github.com/tinkworks/mek/issues/51))
wasn't measured: it isn't running outside Fly, and it would add a service every job depends on for no fewer bytes.

## The commit's own files

A pipeline's job runs on the files of its commit's tree: every file, with the bytes that are committed, and no others.
mek names the tree's id in the job (`Spec::tree`), and `mek job` works the id out again from the names, modes and contents
on the disk (`apps/mek/src/cmd/job/tree.rs`), before anything of the repository runs.

- **When:** after the source is there, and before the files become the job user's. A box run's own changes are written over
  them afterwards.
- **Nothing else is at work on them:** before the source is fetched, `mek job` ends the processes of the job user that an
  earlier job left, and waits until they are gone, 10 s at most.
- **A tarball that isn't the tree** is dropped, and the machine fetches the commit with git and compares again. Where mek
  couldn't ask for the tree's id, the machine uses git at once, which names it.
- **A slot's checkout** is compared with what git lists for the commit, and the list with the tree's id. A file that
  differs, or isn't the commit's, goes, and git writes the missing ones again. So that a warm job doesn't read every file
  again, the slot's repository keeps each one's id with its inode, size and change time (`mek-files`).
- **Files that still differ** fail the job with "Couldn't check: the files aren't the commit's" and the first paths. It
  isn't tried again by itself.
- **Not compared,** as `mek job` makes them: `.git` at the top of the source. `target/`, the caches, the toolchains and the
  job's home are beside the source, not in it. An empty directory is nothing, as to git.
- **What was made by other rules isn't reused:** `mek_runs::MACHINE_RULES` is in the key of each machine call and in the
  inputs of those that have them. Raise it when a machine gets its files in another way. A pass from a `mek job` that
  doesn't say it compared its files is no answer: a runner's owner updates its mek.

**Exact bytes** means that git converts nothing:

| The repository has | Its jobs get |
| --- | --- |
| `text`, `text=auto`, `eol=lf` | the committed bytes, as in a checkout on Linux |
| `eol=crlf` | the committed bytes, LF: a checkout has CRLF. A test that reads CRLF from such a file marks it `-text` and commits CRLF |
| `working-tree-encoding` | the committed bytes, UTF-8 |
| `ident` | `$Id$` as it is committed |
| files in Git LFS, or another `filter` | the pointer that is committed: the machines have no LFS |
| submodules | an empty directory each |
| symbolic links | links |
| file modes | executable or not |

A job's own `git` still reads the repository's attributes (`git check-attr`, `git archive`), and `git status` is clean.
On a Mac, whose file system takes `A` and `a` for one name, a commit that has both can't be checked.

`mek check` unpacks the merge by the same rules and compares it too.

## Spare machines

A clean machine lands on whichever Fly host has room. On a host that never pulled the machine image, the pull
takes about 20 s: 19.5 s and 19.9 s for simee's first two jobs (iad, 2026-12-19, from the machines' Fly logs).
On a host that has an earlier `machine-<sha>` image, a newer one pulls only the changed top layer: 0.81 to 1.41 s,
median about 1.0 s, over 8 updates of simee's slot machines the same day.

So mek keeps `MEK_MACHINE_SPARES` spare machines: slots with no volume, stopped between jobs, made at start and
moved to each new image then by running `/bin/true` on them (`FlyProvider::prewarm`), three at a time and each free for a
job as soon as it is ready; at most 32. A job with no free slot
takes a free spare (an update of its config, then a start, as a slot's), and only when every spare is busy gets
a new machine. Spares are all alike, so a job takes one that has stopped before one that still stops after its last
job, and waits only when no other is free: 15 s at most for all such spares together, then one more look at each with no
wait. A job whose run has ended stops waiting at once. A running spare that had no job of this mek's works for the mek
before it, as just after a deploy: a job doesn't wait for that one. In 1,337 starts of 135 `mek` checks of five
repositories (their `Time:` lines, 2026-12-27 to 2027-01-01) 13 jobs waited 15 s for a machine that still ran and then
took a clean one, all in checks that began within 4 minutes of a deploy's end. A spare's root filesystem is the image's
again at each start: nothing of one job is left for the
next. A stopped spare costs only its root filesystem.

## Machines nobody waits for

At its start mek stops the machines that no run waits for any more and closes their bookings at what they cost. Which
ones it may stop, and what protects the others: [design.md](design.md#the-sweep).


## Which calls are one job

A machine's booking and its job id are named by the call's dispatch key (`dispatch_key.rs` in `mek-github`), so a mek
that starts again takes the report of a machine an earlier start left running, and no other. Two calls that could give
different answers must never have one key. The key is a SHA-256 over every field of the call's `Spec` that changes what the
machine does and where it runs: the place (`fly` or a runner: `test()` and `test({ on: "mac" })` are one `Spec` on two dispatchers that share one board) and the machine's size, then function, the repository's tarball URL and commit, workspace, `prepare`, `argv`, `env`, `git`, the time
limit, the network, packages, the overlay, the downloads, the fetch cache's key, directories and `clean`, whether it
may save, the handoff's name and path, the round, and each part of a `together`. Each text is written with its length in front and each list with its
count, so where one field ends is part of what is hashed: `["ab", "c"]` and `["a", "bc"]` differ. What is left out is new
for each dispatch or is a secret: the booking's id, the source's token, signed URLs, the remote cache's upstream and
headers. The match on `Spec` names every field, so a new one doesn't build until it is put in the key or named there as
left out, with its reason. The pool a call asks for is a function of the function and its options, which the spec holds, and only chooses a warm slot. A key is a digest, so it and the booking id made from it show nothing of `env` in a log.

Before 2026-12-20 the key left out `env` for a pipeline's jobs (#490), so two calls of one function that differed only in it
shared a key: one lost an attempt, and after a restart one could take the other's machine and report.

**A deploy while jobs run.** The new version's keys can't equal the old ones (an old key is JSON, a new one is `v2:` and
hex), so it never takes a machine that the version before started for one of its calls: the old key couldn't tell which
of the calls that differ in `env` the machine ran. Before it dispatches a call it settles what the old key names
(`legacy_key`, until no machine of that version can run, one release later): a machine that runs is stopped and its
booking closed at what it cost; one the provider has lost is closed at the most it could cost; a booking that names no
machine is left to the sweep, as a machine may have started. A runner's job under the old key is told to stop. The
call then gets a machine of its own and loses the minutes the old one had run. If settling fails (the store or Fly
is down) the call goes on, and the sweep at mek's next start finds what is left. During the few seconds a rolling
deploy has two meks, the new one can stop a machine the old one still waits for: the old one's job then ends as failed and is run again.

**A rollback.** The mek before this one doesn't know the new keys. It starts its jobs again under the old keys, and the
machines the new version started keep running with bookings it never asks for. The sweep at its start leaves them, as
their run is open again; the sweep after that run has ended stops them and closes their bookings (design.md, "The
sweep"). Until then, or their time limit, both versions' machines cost. A rollback loses the minutes those machines had run, as a deploy does.
